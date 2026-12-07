//! Runs a host with a synthetic screen (no real capture or input), for trying the GUI:
//!
//!     cargo run -p mydesk-core --example demo_host -- <server[:port]> <password> [monitors]

use std::sync::Arc;
use std::time::Duration;

use mydesk_core::auth::NoApprover;
use mydesk_core::platform::mock::MockPlatform;
use mydesk_core::runtime::{HostRuntime, HostRuntimeConfig};
use mydesk_proto::crypto::DeviceKeys;
use tokio_util::sync::CancellationToken;

#[tokio::main(flavor = "multi_thread")]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = || anyhow::anyhow!("usage: demo_host <server[:port]> <password> [monitors]");
    let server = args.next().ok_or_else(usage)?;
    let password = args.next().ok_or_else(usage)?;
    let mut platform = MockPlatform::new(1280, 720);
    platform.displays = args.next().map(|n| n.parse()).transpose()?.unwrap_or(2);
    let mut host = HostRuntime::start(
        HostRuntimeConfig {
            server,
            direct_port: 0,
            keys: Arc::new(DeviceKeys::generate()),
            platform: Arc::new(platform),
            passwords: Arc::new(vec![password]),
            approver: Arc::new(NoApprover),
        },
        CancellationToken::new(),
    )
    .await?;
    let id = host.rendezvous.wait_online(Duration::from_secs(15)).await?;
    println!("{id}");
    std::future::pending::<()>().await;
    Ok(())
}
