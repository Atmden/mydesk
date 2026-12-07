//! Host side of a session: screen streaming, input injection, clipboard and files.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use mydesk_proto::crypto::{SecureReceiver, SecureSender};
use mydesk_proto::messages::{
    DisplayInfo, KeyEvent, MouseButton, MouseEvent, SessionMsg, VideoFrame,
};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::codec::{TileEncoder, DEFAULT_QUALITY, MAX_QUALITY, MIN_QUALITY};
use crate::files::FileTransfers;
use crate::platform::{Frame, Platform};
use crate::util::{hostname, os_name};

/// Peer is considered gone after this long without any message (it pings every 5 s).
pub const PEER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_FRAMES_IN_FLIGHT: u64 = 2;
const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(33);
const MAX_CLIPBOARD: usize = 1024 * 1024;

enum VideoOut {
    Displays(Vec<DisplayInfo>, u32),
    Frame(VideoFrame),
    Error(String),
}

enum VideoCtl {
    Ack(u64),
    Select(u32),
}

enum InputCmd {
    Mouse(MouseEvent),
    Key(KeyEvent),
    CtrlAltDel,
}

/// Spawns a task reading messages from the peer into a channel (`recv` is not
/// cancel-safe, so it cannot sit directly in a `select!`).
pub(crate) fn spawn_reader(mut rx: SecureReceiver) -> mpsc::Receiver<SessionMsg> {
    let (tx, out) = mpsc::channel(64);
    tokio::spawn(async move {
        loop {
            match timeout(PEER_IDLE_TIMEOUT, rx.recv()).await {
                Ok(Ok(msg)) => {
                    if tx.send(msg).await.is_err() {
                        break;
                    }
                }
                Ok(Err(e)) => {
                    debug!("session read ended: {e:#}");
                    break;
                }
                Err(_) => {
                    debug!("peer idle timeout");
                    break;
                }
            }
        }
    });
    out
}

/// Runs an authenticated host session until either side closes it.
pub async fn run_host_loop(
    mut tx: SecureSender,
    rx: SecureReceiver,
    platform: Arc<dyn Platform>,
    cancel: CancellationToken,
) -> Result<()> {
    let mut incoming = spawn_reader(rx);
    let stop = Arc::new(AtomicBool::new(false));
    let current_display: Arc<Mutex<Option<DisplayInfo>>> = Arc::default();

    let (video_tx, mut video_rx) = mpsc::channel::<VideoOut>(2);
    let (vctl_tx, vctl_rx) = std_mpsc::channel::<VideoCtl>();
    {
        let (platform, stop, current) = (platform.clone(), stop.clone(), current_display.clone());
        std::thread::Builder::new()
            .name("mydesk-capture".into())
            .spawn(move || capture_thread(platform, vctl_rx, video_tx, current, stop))?;
    }

    let (input_tx, input_rx) = std_mpsc::channel::<InputCmd>();
    {
        let (platform, current) = (platform.clone(), current_display.clone());
        std::thread::Builder::new()
            .name("mydesk-input".into())
            .spawn(move || input_thread(platform, input_rx, current))?;
    }

    let (clip_out_tx, mut clip_out_rx) = mpsc::channel::<String>(4);
    let (clip_in_tx, clip_in_rx) = std_mpsc::channel::<String>();
    {
        let (platform, stop) = (platform.clone(), stop.clone());
        std::thread::Builder::new()
            .name("mydesk-clipboard".into())
            .spawn(move || clipboard_thread(platform, clip_in_rx, clip_out_tx, stop))?;
    }

    let mut files = FileTransfers::new(true);
    let result: Result<()> = async {
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = tx.send(&SessionMsg::Close { reason: "Сеанс завершён на удалённом компьютере".into() }).await;
                    return Ok(());
                }
                msg = incoming.recv() => {
                    let Some(msg) = msg else { return Ok(()) };
                    match msg {
                        SessionMsg::FrameAck { seq } => { let _ = vctl_tx.send(VideoCtl::Ack(seq)); }
                        SessionMsg::Mouse(e) => { let _ = input_tx.send(InputCmd::Mouse(e)); }
                        SessionMsg::Key(e) => { let _ = input_tx.send(InputCmd::Key(e)); }
                        SessionMsg::CtrlAltDel => { let _ = input_tx.send(InputCmd::CtrlAltDel); }
                        SessionMsg::SelectDisplay { index } => { let _ = vctl_tx.send(VideoCtl::Select(index)); }
                        SessionMsg::Clipboard { text } => {
                            if text.len() <= MAX_CLIPBOARD {
                                let _ = clip_in_tx.send(text);
                            }
                        }
                        SessionMsg::Ping { ts } => tx.send(&SessionMsg::Pong { ts }).await?,
                        SessionMsg::Close { reason } => {
                            debug!("controller closed session: {reason}");
                            return Ok(());
                        }
                        other => {
                            for reply in files.handle(&other) {
                                tx.send(&reply).await?;
                            }
                            files.take_events();
                        }
                    }
                }
                out = video_rx.recv() => match out {
                    Some(VideoOut::Displays(displays, current)) => {
                        tx.send(&SessionMsg::HostInfo {
                            hostname: hostname(),
                            os: os_name(),
                            displays,
                            current_display: current,
                        }).await?;
                    }
                    Some(VideoOut::Frame(frame)) => tx.send(&SessionMsg::VideoFrame(frame)).await?,
                    Some(VideoOut::Error(e)) => {
                        let _ = tx.send(&SessionMsg::Close { reason: format!("Ошибка захвата экрана: {e}") }).await;
                        bail!("capture failed: {e}");
                    }
                    None => bail!("capture thread stopped"),
                },
                Some(text) = clip_out_rx.recv() => tx.send(&SessionMsg::Clipboard { text }).await?,
                _ = std::future::ready(()), if files.has_pending() => {
                    if let Some(m) = files.next_message() {
                        tx.send(&m).await?;
                    }
                }
            }
        }
    }
    .await;

    stop.store(true, Ordering::Relaxed);
    files.abort_all();
    result
}

fn capture_thread(
    platform: Arc<dyn Platform>,
    ctl: std_mpsc::Receiver<VideoCtl>,
    out: mpsc::Sender<VideoOut>,
    current: Arc<Mutex<Option<DisplayInfo>>>,
    stop: Arc<AtomicBool>,
) {
    let run = || -> Result<()> {
        let mut cap = platform.create_capturer()?;
        let displays = cap.displays()?;
        if displays.is_empty() {
            bail!("нет мониторов");
        }
        let mut index = displays.iter().position(|d| d.primary).unwrap_or(0);
        cap.select(index)?;
        *current.lock().unwrap() = Some(displays[index].clone());
        if out
            .blocking_send(VideoOut::Displays(displays.clone(), index as u32))
            .is_err()
        {
            return Ok(());
        }

        let mut encoder = TileEncoder::new();
        let mut quality = DEFAULT_QUALITY;
        let mut last: Option<Frame> = None;
        let mut force = true;
        let (mut seq, mut acked) = (0u64, 0u64);
        let mut last_sent = Instant::now() - MIN_FRAME_INTERVAL;
        let mut window_start = Instant::now();
        let mut waited = Duration::ZERO;

        while !stop.load(Ordering::Relaxed) {
            while let Ok(c) = ctl.try_recv() {
                match c {
                    VideoCtl::Ack(s) => acked = acked.max(s),
                    VideoCtl::Select(i) if (i as usize) < displays.len() => {
                        index = i as usize;
                        cap.select(index)?;
                        *current.lock().unwrap() = Some(displays[index].clone());
                        encoder.reset();
                        last = None;
                        force = true;
                        let _ = out.blocking_send(VideoOut::Displays(displays.clone(), i));
                    }
                    VideoCtl::Select(_) => {}
                }
            }

            // Adapt JPEG quality to how long we wait for the controller.
            if window_start.elapsed() >= Duration::from_secs(2) {
                if waited > Duration::from_millis(500) {
                    quality = quality.saturating_sub(10).max(MIN_QUALITY);
                } else if waited < Duration::from_millis(100) {
                    quality = (quality + 5).min(MAX_QUALITY);
                }
                waited = Duration::ZERO;
                window_start = Instant::now();
            }

            if seq - acked >= MAX_FRAMES_IN_FLIGHT {
                std::thread::sleep(Duration::from_millis(5));
                waited += Duration::from_millis(5);
                continue;
            }
            let since = last_sent.elapsed();
            if since < MIN_FRAME_INTERVAL {
                std::thread::sleep(MIN_FRAME_INTERVAL - since);
            }

            match cap.capture(50)? {
                Some(f) => last = Some(f),
                None if !force => continue,
                None => {}
            }
            let Some(frame) = &last else { continue };
            let tiles = encoder.encode(frame, quality)?;
            force = false;
            if tiles.is_empty() {
                continue;
            }
            seq += 1;
            let vf = VideoFrame {
                seq,
                width: frame.width,
                height: frame.height,
                tiles,
            };
            if out.blocking_send(VideoOut::Frame(vf)).is_err() {
                return Ok(());
            }
            last_sent = Instant::now();
        }
        Ok(())
    };
    if let Err(e) = run() {
        warn!("capture: {e:#}");
        let _ = out.blocking_send(VideoOut::Error(format!("{e:#}")));
    }
}

fn input_thread(
    platform: Arc<dyn Platform>,
    rx: std_mpsc::Receiver<InputCmd>,
    current: Arc<Mutex<Option<DisplayInfo>>>,
) {
    let mut inj = match platform.create_injector() {
        Ok(i) => i,
        Err(e) => {
            warn!("input injector unavailable: {e:#}");
            return;
        }
    };
    let mut keys: HashSet<u16> = HashSet::new();
    let mut buttons: HashSet<MouseButton> = HashSet::new();
    for cmd in rx {
        let display = current.lock().unwrap().clone();
        let r = match cmd {
            InputCmd::Mouse(ev) => {
                if let MouseEvent::Button { button, down, .. } = ev {
                    if down {
                        buttons.insert(button);
                    } else {
                        buttons.remove(&button);
                    }
                }
                inj.mouse(&ev, display.as_ref())
            }
            InputCmd::Key(ev) => {
                if ev.down {
                    keys.insert(ev.vk);
                } else {
                    keys.remove(&ev.vk);
                }
                inj.key(&ev)
            }
            InputCmd::CtrlAltDel => inj.ctrl_alt_del(),
        };
        if let Err(e) = r {
            debug!("input injection: {e:#}");
        }
    }
    // Session ended: never leave keys or buttons stuck on the host.
    for vk in keys {
        let _ = inj.key(&KeyEvent { vk, down: false });
    }
    let display = current.lock().unwrap().clone();
    for button in buttons {
        let _ = inj.mouse(
            &MouseEvent::Button {
                button,
                down: false,
                x: -1,
                y: -1,
            },
            display.as_ref(),
        );
    }
}

fn clipboard_thread(
    platform: Arc<dyn Platform>,
    rx: std_mpsc::Receiver<String>,
    out: mpsc::Sender<String>,
    stop: Arc<AtomicBool>,
) {
    let mut cb = match platform.create_clipboard() {
        Ok(c) => c,
        Err(e) => {
            warn!("clipboard unavailable: {e:#}");
            return;
        }
    };
    let mut last = cb.get_text().unwrap_or_default();
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(300)) {
            Ok(text) => {
                if let Err(e) = cb.set_text(&text) {
                    debug!("clipboard set: {e:#}");
                }
                last = text;
                continue;
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => return,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
        }
        if let Some(text) = cb.get_text() {
            if text != last && !text.is_empty() && text.len() <= MAX_CLIPBOARD {
                last = text.clone();
                if out.blocking_send(text).is_err() {
                    return;
                }
            }
        }
    }
}
