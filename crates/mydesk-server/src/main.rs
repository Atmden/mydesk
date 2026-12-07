use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use mydesk_server::{RelayLimits, Server, ServerConfig};

/// MyDesk rendezvous + relay server.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Rendezvous (ID registration / signalling) listen address.
    #[arg(long, env = "MYDESK_RENDEZVOUS", default_value = "0.0.0.0:21116")]
    rendezvous: SocketAddr,
    /// Relay listen address.
    #[arg(long, env = "MYDESK_RELAY", default_value = "0.0.0.0:21117")]
    relay: SocketAddr,
    /// Public host name of the relay, if clients must reach it under a different name
    /// than the rendezvous server.
    #[arg(long, env = "MYDESK_RELAY_HOST")]
    relay_host: Option<String>,
    /// Path to the ID database.
    #[arg(long, env = "MYDESK_DB", default_value = "mydesk.redb")]
    db: PathBuf,
    /// Maximum number of concurrent relayed sessions.
    #[arg(long, env = "MYDESK_MAX_SESSIONS", default_value_t = 1000)]
    max_sessions: usize,
    /// Relayed sessions are closed after this many minutes (0: no limit).
    #[arg(long, env = "MYDESK_RELAY_MAX_MINUTES", default_value_t = 0)]
    relay_max_minutes: u64,
    /// Speed of a relayed session in each direction, kbit/s (0: no limit).
    #[arg(long, env = "MYDESK_RELAY_RATE_KBIT", default_value_t = 0)]
    relay_rate_kbit: u64,
    /// Concurrent relayed sessions per ID (0: no limit).
    #[arg(long, env = "MYDESK_RELAY_PER_ID", default_value_t = 0)]
    relay_per_id: usize,
    /// File with IDs exempt from the relay limits, one per line; re-read every minute.
    #[arg(long, env = "MYDESK_UNLIMITED_FILE")]
    unlimited_file: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();
    let limits = RelayLimits {
        max_duration: (args.relay_max_minutes > 0)
            .then(|| Duration::from_secs(args.relay_max_minutes * 60)),
        rate: (args.relay_rate_kbit > 0).then(|| args.relay_rate_kbit * 1000 / 8),
        per_id: (args.relay_per_id > 0).then_some(args.relay_per_id),
        unlimited_file: args.unlimited_file.filter(|p| !p.as_os_str().is_empty()),
    };
    tracing::info!(?limits, "relay limits");
    let server = Server::bind(ServerConfig {
        rendezvous_addr: args.rendezvous,
        relay_addr: args.relay,
        relay_public_host: args.relay_host,
        db_path: args.db,
        max_relay_sessions: args.max_sessions,
        limits,
    })
    .await?;
    tracing::info!(
        rendezvous = %server.rendezvous_addr(),
        relay = %server.relay_addr(),
        "mydesk-server started"
    );
    tokio::select! {
        r = server.run() => r,
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("shutting down");
            Ok(())
        }
    }
}
