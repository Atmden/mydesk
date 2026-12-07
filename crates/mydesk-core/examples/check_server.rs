//! Checks a deployed server end to end: registers a mock host and a controller, opens a
//! session through the relay and waits for the first video frame.
//!
//!     cargo run -p mydesk-core --example check_server -- desk.example.com[:21116]
//!
//! Registers two throwaway device IDs on the server.

use std::sync::Arc;
use std::time::{Duration, Instant};

use mydesk_core::auth::NoApprover;
use mydesk_core::controller;
use mydesk_core::platform::mock::MockPlatform;
use mydesk_core::rendezvous::{self, RendezvousConfig};
use mydesk_core::runtime::{HostRuntime, HostRuntimeConfig};
use mydesk_proto::crypto::DeviceKeys;
use tokio_util::sync::CancellationToken;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> anyhow::Result<()> {
    let server = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("usage: check_server <host[:port]>"))?;
    let cancel = CancellationToken::new();
    let wait = Duration::from_secs(15);

    let mut host = HostRuntime::start(
        HostRuntimeConfig {
            server: server.clone(),
            direct_port: 0,
            keys: Arc::new(DeviceKeys::generate()),
            platform: Arc::new(MockPlatform::new(320, 200)),
            passwords: Arc::new(vec!["check-password".to_string()]),
            approver: Arc::new(NoApprover),
        },
        cancel.clone(),
    )
    .await?;
    let host_id = host.rendezvous.wait_online(wait).await?;
    println!("host registered: {host_id}");

    let keys = Arc::new(DeviceKeys::generate());
    let (mut rv, _offers) = rendezvous::spawn(
        RendezvousConfig {
            server,
            keys: keys.clone(),
            controller_only: true,
            direct_port: None,
        },
        cancel.clone(),
    );
    println!("controller registered: {}", rv.wait_online(wait).await?);

    let started = Instant::now();
    let session =
        controller::connect(&rv, &keys, &host_id, "check", Some("check-password")).await?;
    println!("session via relay authenticated in {:?}", started.elapsed());
    let handle = session.spawn(Arc::new(|| {}));
    let deadline = Instant::now() + wait;
    while handle.frame.lock().unwrap().width == 0 {
        anyhow::ensure!(Instant::now() < deadline, "no video frame received");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!("first frame after {:?} — OK", started.elapsed());
    drop(handle);
    cancel.cancel();
    Ok(())
}
