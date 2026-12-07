use std::fs::OpenOptions;
use std::path::Path;
use std::sync::Mutex;

use tracing_subscriber::EnvFilter;

const MAX_LOG: u64 = 10 * 1024 * 1024;

fn filter() -> EnvFilter {
    EnvFilter::try_from_env("MYDESK_LOG").unwrap_or_else(|_| EnvFilter::new("info"))
}

/// Logs to `dir/<name>.log` (truncated when it grows past 10 MiB); falls back to stderr.
pub fn init_file(dir: &Path, name: &str) {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join(format!("{name}.log"));
    let truncate = std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG);
    let file = OpenOptions::new()
        .create(true)
        .append(!truncate)
        .write(true)
        .truncate(truncate)
        .open(&path);
    match file {
        Ok(f) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter())
                .with_ansi(false)
                .with_writer(Mutex::new(f))
                .try_init();
        }
        Err(_) => init_stderr(),
    }
}

pub fn init_stderr() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter())
        .try_init();
}
