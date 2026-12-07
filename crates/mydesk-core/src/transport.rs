//! Getting a raw TCP stream to the peer: direct LAN connection or the relay.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Result};
use mydesk_proto::framing::{read_msg, write_msg};
use mydesk_proto::messages::{PairHello, SessionOffer};
use mydesk_proto::PAIRED_ACK;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
const DIRECT_ACK_TIMEOUT: Duration = Duration::from_secs(2);
const RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the other side to show up at the relay.
const PAIR_TIMEOUT: Duration = Duration::from_secs(30);

/// Host side: session tokens waiting for a direct connection.
#[derive(Default)]
pub struct DirectRegistry {
    waiting: Mutex<HashMap<[u8; 16], oneshot::Sender<TcpStream>>>,
}

impl DirectRegistry {
    fn register(&self, token: [u8; 16]) -> oneshot::Receiver<TcpStream> {
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().unwrap().insert(token, tx);
        rx
    }

    fn unregister(&self, token: &[u8; 16]) {
        self.waiting.lock().unwrap().remove(token);
    }
}

/// Accepts direct connections and hands them to the waiting host session.
pub async fn run_direct_listener(
    listener: TcpListener,
    registry: Arc<DirectRegistry>,
    cancel: CancellationToken,
) {
    loop {
        let (mut stream, addr) = tokio::select! {
            _ = cancel.cancelled() => return,
            r = listener.accept() => match r {
                Ok(v) => v,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let registry = registry.clone();
        tokio::spawn(async move {
            let Ok(Ok(hello)) =
                timeout(DIRECT_ACK_TIMEOUT, read_msg::<_, PairHello>(&mut stream)).await
            else {
                return;
            };
            let waiter = registry.waiting.lock().unwrap().remove(&hello.token);
            if let Some(tx) = waiter {
                let _ = stream.set_nodelay(true);
                if stream.write_all(&[PAIRED_ACK]).await.is_ok() {
                    debug!(%addr, "direct connection accepted");
                    let _ = tx.send(stream);
                }
            }
        });
    }
}

async fn pair(mut stream: TcpStream, token: [u8; 16], ack_timeout: Duration) -> Result<TcpStream> {
    stream.set_nodelay(true)?;
    write_msg(&mut stream, &PairHello { token }).await?;
    let mut ack = [0u8; 1];
    timeout(ack_timeout, stream.read_exact(&mut ack))
        .await
        .map_err(|_| anyhow!("партнёр не подключился"))??;
    ensure!(ack[0] == PAIRED_ACK, "unexpected pairing reply");
    Ok(stream)
}

pub async fn connect_relay(host: &str, port: u16, token: [u8; 16]) -> Result<TcpStream> {
    let stream = timeout(RELAY_CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| anyhow!("таймаут подключения к relay {host}:{port}"))??;
    pair(stream, token, PAIR_TIMEOUT).await
}

async fn connect_direct(addr: SocketAddr, token: [u8; 16]) -> Result<TcpStream> {
    let stream = timeout(DIRECT_CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| anyhow!("timeout"))??;
    pair(stream, token, DIRECT_ACK_TIMEOUT).await
}

fn relay_host<'a>(offer: &'a SessionOffer, server_host: &'a str) -> &'a str {
    offer.relay_host.as_deref().unwrap_or(server_host)
}

/// Controller: try the host's LAN addresses first, then the relay.
pub async fn establish_controller(offer: &SessionOffer, server_host: &str) -> Result<TcpStream> {
    for addr in &offer.peer_addrs {
        match connect_direct(*addr, offer.token).await {
            Ok(s) => {
                info!(%addr, "direct connection established");
                return Ok(s);
            }
            Err(e) => debug!(%addr, "direct connection failed: {e:#}"),
        }
    }
    let host = relay_host(offer, server_host);
    let s = connect_relay(host, offer.relay_port, offer.token).await?;
    info!("connected via relay {host}:{}", offer.relay_port);
    Ok(s)
}

/// Host: wait for a direct connection while also joining the relay; first one wins.
pub async fn establish_host(
    offer: &SessionOffer,
    server_host: &str,
    direct: Option<&DirectRegistry>,
) -> Result<TcpStream> {
    let host = relay_host(offer, server_host).to_string();
    let direct_rx = direct.map(|d| d.register(offer.token));
    let has_direct = direct_rx.is_some();
    let relay = async {
        match connect_relay(&host, offer.relay_port, offer.token).await {
            Ok(s) => Ok(s),
            Err(e) if has_direct => {
                debug!("relay failed, still waiting for direct: {e:#}");
                std::future::pending().await
            }
            Err(e) => Err(e),
        }
    };
    let direct_wait = async {
        match direct_rx {
            Some(rx) => rx.await.map_err(|_| anyhow!("direct wait cancelled")),
            None => std::future::pending().await,
        }
    };
    let result = timeout(PAIR_TIMEOUT + Duration::from_secs(5), async {
        tokio::select! {
            s = direct_wait => s,
            s = relay => s,
        }
    })
    .await;
    if let Some(d) = direct {
        d.unregister(&offer.token);
    }
    match result {
        Ok(r) => r,
        Err(_) => bail!("партнёр не подключился"),
    }
}
