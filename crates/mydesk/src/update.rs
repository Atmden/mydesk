//! Checking the site for a newer mydesk.exe and installing it.
//!
//! The site publishes `latest.json` (`deploy/deploy-site.sh`): version, SHA-256, size and
//! URL of the exe. When the published version is newer, the window offers to update:
//! the exe is downloaded to `%TEMP%\MyDesk-update`, checked against the size and hash,
//! the installed service (if any) is updated with `service install` from the new exe
//! (UAC prompt), the running exe is replaced (the busy file is renamed to `*.old` and
//! deleted on the next start), and MyDesk restarts with `gui --updated`.

// Elsewhere only the window side is compiled in; it never starts a check.
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde::Deserialize;

/// Description of the latest build, compiled in with
/// `MYDESK_UPDATE_URL=https://desk.example.com/download/latest.json cargo build ...`.
/// Without it the build never checks for updates.
pub const LATEST_URL: &str = match option_env!("MYDESK_UPDATE_URL") {
    Some(s) => s,
    None => "",
};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Updates are installed only into the Windows exe built with an update address.
pub const SUPPORTED: bool = cfg!(windows) && !LATEST_URL.is_empty();

const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// `latest.json`.
#[derive(Clone, Debug, Deserialize)]
pub struct Release {
    pub version: String,
    pub sha256: String,
    pub size: u64,
    pub url: String,
    #[serde(default)]
    pub date: String,
}

#[derive(Clone, Debug)]
pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading {
        version: String,
        done: u64,
        total: u64,
    },
    /// Replacing the files (waits for the UAC prompt when the service is installed).
    Installing {
        version: String,
    },
    /// Installed: restart from `exe`.
    Ready {
        exe: PathBuf,
    },
    /// `release` is set when installing it failed (not just checking).
    Failed {
        release: Option<Release>,
        error: String,
    },
}

impl State {
    fn busy(&self) -> bool {
        matches!(
            self,
            State::Checking
                | State::Downloading { .. }
                | State::Installing { .. }
                | State::Ready { .. }
        )
    }
}

/// Background check and installation; the window polls [`Updater::state`].
pub struct Updater {
    state: Arc<Mutex<State>>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    last_check: Option<Instant>,
    /// Version the user postponed with «Позже».
    dismissed: Option<String>,
}

impl Updater {
    pub fn new(repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::Idle)),
            repaint,
            last_check: None,
            dismissed: None,
        }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn set(&self, s: State) {
        set_state(&self.state, &self.repaint, s);
    }

    /// State worth a banner in the main window.
    pub fn banner(&self) -> Option<State> {
        let s = self.state();
        let show = match &s {
            State::Available(r) => self.dismissed.as_deref() != Some(r.version.as_str()),
            State::Failed { release, .. } => release.is_some(),
            State::Downloading { .. } | State::Installing { .. } => true,
            _ => false,
        };
        show.then_some(s)
    }

    /// Checks at start and then every few hours.
    pub fn tick(&mut self) {
        if !SUPPORTED
            || self.state().busy()
            || self.last_check.is_some_and(|t| t.elapsed() < CHECK_EVERY)
        {
            return;
        }
        self.check();
    }

    /// Asks the site for the latest version now.
    pub fn check(&mut self) {
        if self.state().busy() {
            return;
        }
        self.last_check = Some(Instant::now());
        self.dismissed = None;
        self.set(State::Checking);
        let state = self.state.clone();
        let repaint = self.repaint.clone();
        std::thread::spawn(move || {
            let s = match fetch_release() {
                Ok(r) if is_newer(&r.version, CURRENT_VERSION) => {
                    tracing::info!("update available: {}", r.version);
                    State::Available(r)
                }
                Ok(_) => State::UpToDate,
                Err(e) => {
                    tracing::warn!("update check failed: {e:#}");
                    State::Failed {
                        release: None,
                        error: format!("{e:#}"),
                    }
                }
            };
            set_state(&state, &repaint, s);
        });
    }

    /// Downloads and installs the available version.
    pub fn install(&mut self) {
        let release = match self.state() {
            State::Available(r) => r,
            State::Failed {
                release: Some(r), ..
            } => r,
            _ => return,
        };
        self.set(State::Downloading {
            version: release.version.clone(),
            done: 0,
            total: release.size,
        });
        let state = self.state.clone();
        let repaint = self.repaint.clone();
        std::thread::spawn(move || {
            let progress = |done| {
                set_state(
                    &state,
                    &repaint,
                    State::Downloading {
                        version: release.version.clone(),
                        done,
                        total: release.size,
                    },
                )
            };
            let result = download(&release, &progress).and_then(|exe| {
                set_state(
                    &state,
                    &repaint,
                    State::Installing {
                        version: release.version.clone(),
                    },
                );
                apply(&exe)
            });
            let s = match result {
                Ok(exe) => {
                    tracing::info!(
                        "updated to {}, restarting {}",
                        release.version,
                        exe.display()
                    );
                    State::Ready { exe }
                }
                Err(e) => {
                    tracing::warn!("update to {} failed: {e:#}", release.version);
                    State::Failed {
                        release: Some(release),
                        error: format!("{e:#}"),
                    }
                }
            };
            set_state(&state, &repaint, s);
        });
    }

    /// Hides the banner until the next check finds a version again.
    pub fn dismiss(&mut self) {
        let mut s = self.state.lock().unwrap();
        if let State::Available(r)
        | State::Failed {
            release: Some(r), ..
        } = &*s
        {
            self.dismissed = Some(r.version.clone());
            *s = State::Available(r.clone());
        }
    }

    /// The installed exe to restart from, once; the caller closes this window.
    pub fn take_ready(&mut self) -> Option<PathBuf> {
        let mut s = self.state.lock().unwrap();
        match std::mem::replace(&mut *s, State::Idle) {
            State::Ready { exe } => Some(exe),
            other => {
                *s = other;
                None
            }
        }
    }
}

fn set_state(state: &Mutex<State>, repaint: &Arc<dyn Fn() + Send + Sync>, s: State) {
    *state.lock().unwrap() = s;
    repaint();
}

/// Numeric parts of `1.2.3` (a `-beta`/`+build` suffix is ignored).
fn parse_version(v: &str) -> Option<Vec<u64>> {
    let core = v.trim().split(['-', '+']).next()?;
    core.split('.').map(|p| p.parse().ok()).collect()
}

/// Whether `candidate` is a later version than `current`.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let (Some(mut a), Some(mut b)) = (parse_version(candidate), parse_version(current)) else {
        return false;
    };
    let n = a.len().max(b.len());
    a.resize(n, 0);
    b.resize(n, 0);
    a > b
}

/// Resolves the exe URL of `latest.json` against the address of `latest.json`.
pub fn resolve_url(base: &str, url: &str) -> Result<String> {
    if url.starts_with("https://") {
        return Ok(url.to_string());
    }
    if url.contains("://") {
        bail!("обновление можно скачать только по https: {url}");
    }
    let Some(rest) = base.strip_prefix("https://") else {
        bail!("адрес обновлений должен начинаться с https://: {base}");
    };
    if let Some(path) = url.strip_prefix("//") {
        return Ok(format!("https://{path}"));
    }
    if url.starts_with('/') {
        let host = rest.split('/').next().unwrap_or(rest);
        return Ok(format!("https://{host}{url}"));
    }
    let dir = match base.rfind('/') {
        Some(i) if i >= "https://".len() => &base[..=i],
        _ => return Ok(format!("{base}/{url}")),
    };
    Ok(format!("{dir}{url}"))
}

/// Checks the fields of `latest.json` before anything is downloaded.
fn validate(r: &Release) -> Result<()> {
    let version_ok = !r.version.is_empty()
        && r.version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        && parse_version(&r.version).is_some();
    if !version_ok {
        bail!("неверная версия в описании обновления: {:?}", r.version);
    }
    if r.sha256.len() != 64 || !r.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("неверная контрольная сумма в описании обновления");
    }
    if r.size == 0 || r.size > 512 * 1024 * 1024 {
        bail!("неверный размер в описании обновления: {}", r.size);
    }
    Ok(())
}

fn parse_release(body: &[u8]) -> Result<Release> {
    use anyhow::Context;
    let r: Release = serde_json::from_slice(body).context("неверный формат описания обновления")?;
    validate(&r)?;
    Ok(r)
}

/// Where downloaded updates are kept until the next start.
fn download_dir() -> PathBuf {
    std::env::temp_dir().join("MyDesk-update")
}

/// Deletes leftovers of a previous update: the renamed old exe next to this one and the
/// downloaded files. Best effort, call at start.
pub fn cleanup() {
    if !SUPPORTED {
        return;
    }
    let _ = std::fs::remove_dir_all(download_dir());
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let (Some(dir), Some(name)) = (exe.parent(), exe.file_name()) else {
        return;
    };
    let prefix = format!("{}.", name.to_string_lossy());
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with(&prefix) && n.ends_with(".old") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

#[cfg(windows)]
fn fetch_release() -> Result<Release> {
    let mut body = Vec::new();
    mydesk_win::http::get(LATEST_URL, &mut |data| {
        body.extend_from_slice(data);
        if body.len() > 64 * 1024 {
            bail!("слишком большое описание обновления");
        }
        Ok(())
    })?;
    parse_release(&body)
}

#[cfg(not(windows))]
fn fetch_release() -> Result<Release> {
    bail!("обновление поддерживается только в Windows")
}

/// Downloads the exe of `r` and checks its size and SHA-256.
#[cfg(windows)]
fn download(r: &Release, progress: &dyn Fn(u64)) -> Result<PathBuf> {
    use std::io::Write;

    use anyhow::Context;
    use sha2::{Digest, Sha256};

    let url = resolve_url(LATEST_URL, &r.url)?;
    let dir = download_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("не удалось создать {}", dir.display()))?;
    let path = dir.join(format!("mydesk-{}.exe", r.version));
    let file = std::fs::File::create(&path)
        .with_context(|| format!("не удалось создать {}", path.display()))?;
    let mut out = std::io::BufWriter::new(file);
    let mut hash = Sha256::new();
    let mut done = 0u64;
    let mut shown = Instant::now();
    let result = mydesk_win::http::get(&url, &mut |data| {
        done += data.len() as u64;
        if done > r.size {
            bail!("файл обновления больше заявленного размера");
        }
        hash.update(data);
        out.write_all(data)
            .context("не удалось записать файл обновления")?;
        if shown.elapsed() > Duration::from_millis(100) {
            shown = Instant::now();
            progress(done);
        }
        Ok(())
    })
    .and_then(|()| out.flush().context("не удалось записать файл обновления"));
    drop(out);
    let checked = result.and_then(|()| {
        if done != r.size {
            bail!(
                "файл обновления скачан не полностью ({done} из {} байт)",
                r.size
            );
        }
        if hex::encode(hash.finalize()) != r.sha256.to_ascii_lowercase() {
            bail!("контрольная сумма скачанного файла не совпадает");
        }
        Ok(())
    });
    if let Err(e) = checked {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    progress(done);
    Ok(path)
}

#[cfg(not(windows))]
fn download(_r: &Release, _progress: &dyn Fn(u64)) -> Result<PathBuf> {
    bail!("обновление поддерживается только в Windows")
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Puts `source` in place of `target`, which may be running: Windows lets a running exe
/// be renamed, so it is moved aside to `<name>.<stamp>.old` (removed by [`cleanup`]).
fn replace_exe(target: &Path, source: &Path) -> Result<()> {
    use anyhow::Context;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mydesk.exe".into());
    let aside = target.with_file_name(format!("{name}.{stamp}.old"));
    std::fs::rename(target, &aside)
        .with_context(|| format!("не удалось заменить {}", target.display()))?;
    if let Err(e) = std::fs::copy(source, target) {
        let _ = std::fs::rename(&aside, target);
        return Err(e).with_context(|| format!("не удалось записать {}", target.display()));
    }
    Ok(())
}

/// Installs the downloaded exe; returns the exe to restart from.
#[cfg(windows)]
fn apply(new_exe: &Path) -> Result<PathBuf> {
    use mydesk_win::service;

    let current = std::env::current_exe()?;
    let mut restart = None;
    let service_installed = service::is_installed();
    if service_installed {
        // The installed copy of the new exe replaces Program Files and restarts the service.
        let code = mydesk_win::elevate::run_elevated_wait(new_exe, "service install --quiet")?;
        if code != 0 {
            bail!(
                "не удалось обновить службу (код {code}), подробности в {}",
                crate::config::data_dir()
                    .join("logs")
                    .join("install.log")
                    .display()
            );
        }
        restart = Some(service::installed_exe());
    }
    if !(service_installed && same_file(&current, &service::installed_exe())) {
        match replace_exe(&current, new_exe) {
            Ok(()) => restart = Some(current),
            // The service copy is updated: restart from there.
            Err(e) if restart.is_some() => tracing::warn!("{e:#}"),
            Err(e) => return Err(e),
        }
    }
    Ok(restart.expect("set by one of the branches"))
}

#[cfg(not(windows))]
fn apply(_new_exe: &Path) -> Result<PathBuf> {
    bail!("обновление поддерживается только в Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("0.1.1", "0.1.0"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(!is_newer("0.2.0-beta", "0.2.0"));
        assert!(!is_newer("garbage", "0.1.0"));
        assert!(!is_newer("", "0.1.0"));
    }

    #[test]
    fn resolves_urls() {
        let base = "https://desk.example.com/download/latest.json";
        assert_eq!(
            resolve_url(base, "/download/mydesk.exe").unwrap(),
            "https://desk.example.com/download/mydesk.exe"
        );
        assert_eq!(
            resolve_url(base, "mydesk.exe").unwrap(),
            "https://desk.example.com/download/mydesk.exe"
        );
        assert_eq!(
            resolve_url(base, "https://cdn.example.com/m.exe").unwrap(),
            "https://cdn.example.com/m.exe"
        );
        assert!(resolve_url(base, "http://evil.example.com/m.exe").is_err());
        assert!(resolve_url("http://h/latest.json", "/m.exe").is_err());
    }

    #[test]
    fn parses_latest_json() {
        // As written by deploy/deploy-site.sh.
        let body = br#"{"version":"0.1.0","sha256":"5caff5cce95769f8b843101361608660da2588ea7e7c640379f405a564f9ba9b","size":7698944,"date":"05.12.2026","url":"/download/mydesk.exe"}"#;
        let r = parse_release(body).unwrap();
        assert_eq!(r.version, "0.1.0");
        assert_eq!(r.size, 7698944);
        assert_eq!(r.url, "/download/mydesk.exe");
        let bad = br#"{"version":"../x","sha256":"00","size":1,"url":"/m.exe"}"#;
        assert!(parse_release(bad).is_err());
    }

    #[test]
    fn replaces_files() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("mydesk.exe");
        let source = dir.path().join("new.exe");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&source, b"new").unwrap();
        replace_exe(&target, &source).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        let old: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("mydesk.exe.") && n.ends_with(".old"))
            .collect();
        assert_eq!(old.len(), 1);
    }
}
