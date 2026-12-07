//! Full path through an in-process server: registration, session offer, relay or direct
//! connection, Noise + SPAKE2, video, input, clipboard and files.

use std::sync::Arc;
use std::time::Duration;

use mydesk_core::auth::{Approver, BoxFuture, NoApprover, PasswordSource};
use mydesk_core::controller::{self, ControllerCommand, ControllerEvent, ControllerHandle};
use mydesk_core::files::TransferState;
use mydesk_core::platform::mock::{Injected, MockPlatform};
use mydesk_core::rendezvous::{self, RendezvousConfig, RendezvousHandle};
use mydesk_core::runtime::{HostRuntime, HostRuntimeConfig};
use mydesk_proto::crypto::DeviceKeys;
use mydesk_proto::messages::{KeyEvent, MouseEvent};
use mydesk_server::{Server, ServerConfig};
use tokio_util::sync::CancellationToken;

const WAIT: Duration = Duration::from_secs(15);

struct Env {
    _db: tempfile::TempDir,
    server: String,
    cancel: CancellationToken,
}

async fn start_server() -> Env {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info")
        .with_test_writer()
        .try_init();
    let db = tempfile::tempdir().unwrap();
    let server = Server::bind(ServerConfig {
        rendezvous_addr: "127.0.0.1:0".parse().unwrap(),
        relay_addr: "127.0.0.1:0".parse().unwrap(),
        relay_public_host: None,
        db_path: db.path().join("ids.redb"),
        max_relay_sessions: 10,
        limits: Default::default(),
    })
    .await
    .unwrap();
    let addr = format!("127.0.0.1:{}", server.rendezvous_addr().port());
    tokio::spawn(server.run());
    Env {
        _db: db,
        server: addr,
        cancel: CancellationToken::new(),
    }
}

async fn start_host(
    env: &Env,
    platform: &MockPlatform,
    direct_port: u16,
    approver: Arc<dyn Approver>,
) -> (HostRuntime, String) {
    let mut rt = HostRuntime::start(
        HostRuntimeConfig {
            server: env.server.clone(),
            direct_port,
            keys: Arc::new(DeviceKeys::generate()),
            platform: Arc::new(platform.clone()),
            passwords: Arc::new(vec!["one-time".to_string(), "secret-pass".to_string()]),
            approver,
        },
        env.cancel.clone(),
    )
    .await
    .unwrap();
    let id = rt.rendezvous.wait_online(WAIT).await.unwrap();
    (rt, id)
}

async fn start_controller(env: &Env) -> (RendezvousHandle, Arc<DeviceKeys>) {
    let keys = Arc::new(DeviceKeys::generate());
    let (mut rv, _offers) = rendezvous::spawn(
        RendezvousConfig {
            server: env.server.clone(),
            keys: keys.clone(),
            controller_only: true,
            direct_port: None,
        },
        env.cancel.clone(),
    );
    rv.wait_online(WAIT).await.unwrap();
    (rv, keys)
}

async fn wait_event(
    h: &mut ControllerHandle,
    mut pred: impl FnMut(&ControllerEvent) -> bool,
) -> ControllerEvent {
    tokio::time::timeout(WAIT, async {
        loop {
            let ev = h.events.recv().await.expect("session ended");
            if pred(&ev) {
                return ev;
            }
        }
    })
    .await
    .expect("timed out waiting for event")
}

async fn wait_until(mut f: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("condition not reached");
}

fn transfer_done(ev: &ControllerEvent, id: u32) -> bool {
    match ev {
        ControllerEvent::Transfer(p) if p.id == id => {
            assert!(
                !matches!(p.state, TransferState::Failed(_)),
                "transfer failed: {p:?}"
            );
            p.state == TransferState::Done
        }
        _ => false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_session_with_password() {
    let env = start_server().await;
    let platform = MockPlatform::new(200, 150);
    let (host_rt, host_id) = start_host(&env, &platform, 0, Arc::new(NoApprover)).await;
    let (rv, keys) = start_controller(&env).await;

    let session = controller::connect(&rv, &keys, &host_id, "tester", Some("secret-pass"))
        .await
        .unwrap();
    assert_eq!(session.peer_id, host_id);
    assert_eq!(session.info.displays.len(), 1);
    let mut h = session.spawn(Arc::new(|| {}));

    // Video: the whole mock screen arrives.
    let frame = h.frame.clone();
    wait_until(|| {
        let f = frame.lock().unwrap();
        f.width == 200 && f.height == 150
    })
    .await;
    wait_until(|| host_rt.active_sessions() == 1).await;

    // Input.
    h.send(ControllerCommand::Mouse(MouseEvent::Move { x: 10, y: 20 }));
    h.send(ControllerCommand::Key(KeyEvent {
        vk: 0x41,
        down: true,
    }));
    h.send(ControllerCommand::Key(KeyEvent {
        vk: 0x41,
        down: false,
    }));
    h.send(ControllerCommand::CtrlAltDel);
    let injected = platform.injected.clone();
    wait_until(|| injected.lock().unwrap().len() >= 4).await;
    assert_eq!(
        injected.lock().unwrap()[..4],
        [
            Injected::Mouse(MouseEvent::Move { x: 10, y: 20 }),
            Injected::Key(KeyEvent {
                vk: 0x41,
                down: true
            }),
            Injected::Key(KeyEvent {
                vk: 0x41,
                down: false
            }),
            Injected::CtrlAltDel,
        ]
    );

    // Clipboard both ways.
    h.send(ControllerCommand::Clipboard("от контроллера".into()));
    let clip = platform.clipboard.clone();
    wait_until(|| *clip.lock().unwrap() == "от контроллера").await;
    *platform.clipboard.lock().unwrap() = "от хоста".into();
    wait_event(
        &mut h,
        |e| matches!(e, ControllerEvent::Clipboard(t) if t == "от хоста"),
    )
    .await;

    // Files: upload, list, download.
    let local = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let content: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
    std::fs::write(local.path().join("up.bin"), &content).unwrap();
    let id = h.next_id();
    h.send(ControllerCommand::Upload {
        id,
        local: local.path().join("up.bin"),
        remote_dir: remote.path().to_str().unwrap().into(),
    });
    wait_event(&mut h, |e| transfer_done(e, id)).await;
    assert_eq!(
        std::fs::read(remote.path().join("up.bin")).unwrap(),
        content
    );

    let req = h.next_id();
    h.send(ControllerCommand::ListRemote {
        req,
        path: remote.path().to_str().unwrap().into(),
    });
    let ev = wait_event(
        &mut h,
        |e| matches!(e, ControllerEvent::RemoteList { req: r, .. } if *r == req),
    )
    .await;
    let ControllerEvent::RemoteList { entries, error, .. } = ev else {
        unreachable!()
    };
    assert!(error.is_none());
    assert!(entries
        .iter()
        .any(|e| e.name == "up.bin" && e.size == content.len() as u64));

    std::fs::write(remote.path().join("down.txt"), b"hello").unwrap();
    let id = h.next_id();
    h.send(ControllerCommand::Download {
        id,
        remote: remote.path().join("down.txt").to_str().unwrap().into(),
        local_dir: local.path().to_path_buf(),
    });
    wait_event(&mut h, |e| transfer_done(e, id)).await;
    assert_eq!(
        std::fs::read(local.path().join("down.txt")).unwrap(),
        b"hello"
    );

    // Closing from the controller ends the host session.
    h.send(ControllerCommand::Close);
    wait_event(&mut h, |e| matches!(e, ControllerEvent::Closed(_))).await;
    wait_until(|| host_rt.active_sessions() == 0).await;
    env.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_password_is_rejected() {
    let env = start_server().await;
    let platform = MockPlatform::new(64, 64);
    let (_rt, host_id) = start_host(&env, &platform, 0, Arc::new(NoApprover)).await;
    let (rv, keys) = start_controller(&env).await;

    let err = controller::connect(&rv, &keys, &host_id, "tester", Some("guess"))
        .await
        .err()
        .expect("must fail");
    assert!(format!("{err:#}").contains("Неверный пароль"), "{err:#}");

    // No password and nobody to approve.
    let err = controller::connect(&rv, &keys, &host_id, "tester", None)
        .await
        .err()
        .expect("must fail");
    assert!(format!("{err:#}").contains("пароль"), "{err:#}");

    // Unknown ID.
    let err = controller::connect(&rv, &keys, "999999999", "tester", Some("x"))
        .await
        .err()
        .expect("must fail");
    assert!(format!("{err:#}").contains("не в сети"), "{err:#}");
    env.cancel.cancel();
}

struct AcceptAll;

impl Approver for AcceptAll {
    fn available(&self) -> bool {
        true
    }

    fn approve(&self, _peer_id: String, peer_name: String) -> BoxFuture<bool> {
        Box::pin(async move { peer_name == "tester" })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interactive_approval_with_direct_listener() {
    let env = start_server().await;
    let platform = MockPlatform::new(64, 64);
    let port = std::net::TcpListener::bind("0.0.0.0:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (_rt, host_id) = start_host(&env, &platform, port, Arc::new(AcceptAll)).await;
    let (rv, keys) = start_controller(&env).await;

    let session = controller::connect(&rv, &keys, &host_id, "tester", None)
        .await
        .unwrap();
    let h = session.spawn(Arc::new(|| {}));
    let frame = h.frame.clone();
    wait_until(|| frame.lock().unwrap().width == 64).await;

    let err = controller::connect(&rv, &keys, &host_id, "intruder", None)
        .await
        .err()
        .expect("must be rejected");
    assert!(format!("{err:#}").contains("отклонено"), "{err:#}");
    env.cancel.cancel();
}

/// Host passwords plus a whitelist of controller IDs.
struct Whitelist(Vec<String>);

impl PasswordSource for Whitelist {
    fn passwords(&self) -> Vec<String> {
        vec!["secret-pass".to_string()]
    }

    fn trusted(&self, peer_id: &str) -> bool {
        self.0.iter().any(|id| id == peer_id)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whitelisted_controller_needs_no_password() {
    let env = start_server().await;
    let platform = MockPlatform::new(64, 64);
    let (trusted_rv, trusted_keys) = start_controller(&env).await;
    let (other_rv, other_keys) = start_controller(&env).await;
    let trusted_id = trusted_rv.my_id().unwrap();
    let mut host_rt = HostRuntime::start(
        HostRuntimeConfig {
            server: env.server.clone(),
            direct_port: 0,
            keys: Arc::new(DeviceKeys::generate()),
            platform: Arc::new(platform.clone()),
            passwords: Arc::new(Whitelist(vec![trusted_id])),
            approver: Arc::new(NoApprover),
        },
        env.cancel.clone(),
    )
    .await
    .unwrap();
    let host_id = host_rt.rendezvous.wait_online(WAIT).await.unwrap();

    // Whitelisted: neither a password nor a confirmation is needed.
    let session = controller::connect(&trusted_rv, &trusted_keys, &host_id, "tester", None)
        .await
        .unwrap();
    let h = session.spawn(Arc::new(|| {}));
    let frame = h.frame.clone();
    wait_until(|| frame.lock().unwrap().width == 64).await;

    // The password still works for a whitelisted ID.
    controller::connect(
        &trusted_rv,
        &trusted_keys,
        &host_id,
        "tester",
        Some("secret-pass"),
    )
    .await
    .unwrap();

    // Others still need the password.
    let err = controller::connect(&other_rv, &other_keys, &host_id, "intruder", None)
        .await
        .err()
        .expect("must fail");
    assert!(format!("{err:#}").contains("пароль"), "{err:#}");
    env.cancel.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_copy_with_same_key_does_not_flap() {
    use mydesk_core::rendezvous::ServerStatus;

    let env = start_server().await;
    let keys = Arc::new(DeviceKeys::generate());
    let host = |keys: Arc<DeviceKeys>| {
        rendezvous::spawn(
            RendezvousConfig {
                server: env.server.clone(),
                keys,
                controller_only: false,
                direct_port: None,
            },
            env.cancel.clone(),
        )
    };
    let (mut first, _o1) = host(keys.clone());
    first.wait_online(WAIT).await.unwrap();
    let (mut second, _o2) = host(keys.clone());
    second.wait_online(WAIT).await.unwrap();
    wait_until(|| matches!(first.status(), ServerStatus::Offline { .. })).await;
    // The displaced copy waits instead of taking the ID back right away.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(matches!(first.status(), ServerStatus::Offline { .. }));
    assert!(matches!(second.status(), ServerStatus::Online { .. }));
    env.cancel.cancel();
}
