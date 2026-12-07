//! File browsing and chunked file transfers, used symmetrically by host and controller.
//!
//! The sender streams 64 KiB chunks while less than [`WINDOW`] bytes are unacknowledged.
//! The receiver writes into `<name>.mydesk-part` and renames on completion.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context, Result};
use mydesk_proto::messages::{FileEntry, SessionMsg};

pub const CHUNK_SIZE: usize = 64 * 1024;
pub const WINDOW: u64 = 2 * 1024 * 1024;
const PART_SUFFIX: &str = ".mydesk-part";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    Running,
    Done,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferProgress {
    pub id: u32,
    pub name: String,
    /// `true` when this side sends the file.
    pub outgoing: bool,
    pub total: u64,
    pub done: u64,
    pub state: TransferState,
}

struct Outgoing {
    name: String,
    file: File,
    size: u64,
    sent: u64,
    acked: u64,
    end_sent: bool,
}

struct Incoming {
    name: String,
    file: File,
    tmp: PathBuf,
    dest: PathBuf,
    size: u64,
    received: u64,
}

pub struct FileTransfers {
    outgoing: BTreeMap<u32, Outgoing>,
    incoming: HashMap<u32, Incoming>,
    /// Host side: accept uploads into any directory the controller names.
    accept_unsolicited: bool,
    /// Controller side: downloads we asked for (id -> local directory).
    expected: HashMap<u32, PathBuf>,
    events: Vec<TransferProgress>,
    chunk: Vec<u8>,
}

impl FileTransfers {
    pub fn new(accept_unsolicited: bool) -> Self {
        Self {
            outgoing: BTreeMap::new(),
            incoming: HashMap::new(),
            accept_unsolicited,
            expected: HashMap::new(),
            events: Vec::new(),
            chunk: vec![0; CHUNK_SIZE],
        }
    }

    pub fn take_events(&mut self) -> Vec<TransferProgress> {
        std::mem::take(&mut self.events)
    }

    /// Controller: announces a download; the host will answer with `FileSendStart`.
    pub fn expect_download(&mut self, id: u32, local_dir: PathBuf, name: String) {
        self.expected.insert(id, local_dir);
        self.events.push(TransferProgress {
            id,
            name,
            outgoing: false,
            total: 0,
            done: 0,
            state: TransferState::Running,
        });
    }

    /// Starts sending `local` into `remote_dir` on the other side.
    pub fn start_send(&mut self, id: u32, local: &Path, remote_dir: &str) -> Result<SessionMsg> {
        let name = local
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid file name")?
            .to_string();
        let file = File::open(local).with_context(|| format!("open {}", local.display()))?;
        let meta = file.metadata()?;
        if meta.is_dir() {
            bail!("папки пока не поддерживаются");
        }
        let size = meta.len();
        self.outgoing.insert(
            id,
            Outgoing {
                name: name.clone(),
                file,
                size,
                sent: 0,
                acked: 0,
                end_sent: false,
            },
        );
        self.events.push(TransferProgress {
            id,
            name: name.clone(),
            outgoing: true,
            total: size,
            done: 0,
            state: TransferState::Running,
        });
        Ok(SessionMsg::FileSendStart {
            id,
            dir: remote_dir.to_string(),
            name,
            size,
        })
    }

    pub fn has_pending(&self) -> bool {
        self.outgoing
            .values()
            .any(|o| !o.end_sent && o.sent - o.acked < WINDOW)
    }

    /// Next chunk (or end marker) to send, if the window allows.
    pub fn next_message(&mut self) -> Option<SessionMsg> {
        let id = *self
            .outgoing
            .iter()
            .find(|(_, o)| !o.end_sent && o.sent - o.acked < WINDOW)?
            .0;
        let o = self.outgoing.get_mut(&id)?;
        if o.sent >= o.size {
            o.end_sent = true;
            return Some(SessionMsg::FileSendEnd { id });
        }
        let want = CHUNK_SIZE.min((o.size - o.sent) as usize);
        match o.file.read(&mut self.chunk[..want]) {
            Ok(0) => {
                let message = "файл изменился во время передачи".to_string();
                self.fail(id, &message);
                Some(SessionMsg::FileError { id, message })
            }
            Ok(n) => {
                let offset = o.sent;
                o.sent += n as u64;
                Some(SessionMsg::FileChunk {
                    id,
                    offset,
                    data: self.chunk[..n].to_vec(),
                })
            }
            Err(e) => {
                let message = format!("ошибка чтения: {e}");
                self.fail(id, &message);
                Some(SessionMsg::FileError { id, message })
            }
        }
    }

    /// Handles a file-related message; returns replies for the peer. Non-file messages
    /// are ignored.
    pub fn handle(&mut self, msg: &SessionMsg) -> Vec<SessionMsg> {
        match msg {
            SessionMsg::FileSendStart {
                id,
                dir,
                name,
                size,
            } => match self.open_incoming(*id, dir, name, *size) {
                Ok(()) => vec![SessionMsg::FileAck {
                    id: *id,
                    received: 0,
                }],
                Err(e) => {
                    let message = format!("{e:#}");
                    self.events.push(TransferProgress {
                        id: *id,
                        name: name.clone(),
                        outgoing: false,
                        total: *size,
                        done: 0,
                        state: TransferState::Failed(message.clone()),
                    });
                    vec![SessionMsg::FileError { id: *id, message }]
                }
            },
            SessionMsg::FileChunk { id, offset, data } => {
                let Some(inc) = self.incoming.get_mut(id) else {
                    return Vec::new();
                };
                let res = if *offset != inc.received {
                    Err(anyhow::anyhow!("неверное смещение блока"))
                } else if inc.received + data.len() as u64 > inc.size {
                    Err(anyhow::anyhow!("получено больше данных, чем объявлено"))
                } else {
                    inc.file.write_all(data).map_err(Into::into)
                };
                match res {
                    Ok(()) => {
                        inc.received += data.len() as u64;
                        let p = progress_in(*id, inc, TransferState::Running);
                        let received = inc.received;
                        self.events.push(p);
                        vec![SessionMsg::FileAck { id: *id, received }]
                    }
                    Err(e) => {
                        let message = format!("ошибка записи: {e:#}");
                        self.fail(*id, &message);
                        vec![SessionMsg::FileError { id: *id, message }]
                    }
                }
            }
            SessionMsg::FileSendEnd { id } => {
                let Some(inc) = self.incoming.remove(id) else {
                    return Vec::new();
                };
                match finish_incoming(&inc) {
                    Ok(()) => {
                        self.events
                            .push(progress_in(*id, &inc, TransferState::Done));
                        vec![SessionMsg::FileComplete { id: *id }]
                    }
                    Err(e) => {
                        let message = format!("{e:#}");
                        let _ = std::fs::remove_file(&inc.tmp);
                        self.events.push(progress_in(
                            *id,
                            &inc,
                            TransferState::Failed(message.clone()),
                        ));
                        vec![SessionMsg::FileError { id: *id, message }]
                    }
                }
            }
            SessionMsg::FileAck { id, received } => {
                if let Some(o) = self.outgoing.get_mut(id) {
                    o.acked = (*received).min(o.sent);
                    let p = progress_out(*id, o, TransferState::Running);
                    self.events.push(p);
                }
                Vec::new()
            }
            SessionMsg::FileComplete { id } => {
                if let Some(o) = self.outgoing.remove(id) {
                    let mut p = progress_out(*id, &o, TransferState::Done);
                    p.done = o.size;
                    self.events.push(p);
                }
                Vec::new()
            }
            SessionMsg::FileError { id, message } => {
                self.fail(*id, message);
                Vec::new()
            }
            SessionMsg::FileDownloadRequest { id, path } if self.accept_unsolicited => {
                match self.start_send(*id, Path::new(path), "") {
                    Ok(start) => vec![start],
                    Err(e) => vec![SessionMsg::FileError {
                        id: *id,
                        message: format!("{e:#}"),
                    }],
                }
            }
            SessionMsg::FileListRequest { req, path } if self.accept_unsolicited => {
                let (entries, error) = match list_dir(path) {
                    Ok(e) => (e, None),
                    Err(e) => (Vec::new(), Some(format!("{e:#}"))),
                };
                vec![SessionMsg::FileListResponse {
                    req: *req,
                    path: path.clone(),
                    entries,
                    error,
                }]
            }
            _ => Vec::new(),
        }
    }

    fn open_incoming(&mut self, id: u32, dir: &str, name: &str, size: u64) -> Result<()> {
        validate_file_name(name)?;
        let dir = match self.expected.remove(&id) {
            Some(d) => d,
            None if self.accept_unsolicited => PathBuf::from(dir),
            None => bail!("неожиданная передача файла"),
        };
        if !dir.is_dir() {
            bail!("папка {} не существует", dir.display());
        }
        let dest = dir.join(name);
        let tmp = dir.join(format!("{name}{PART_SUFFIX}"));
        let file = File::create(&tmp).with_context(|| format!("создание {}", tmp.display()))?;
        self.incoming.insert(
            id,
            Incoming {
                name: name.to_string(),
                file,
                tmp,
                dest,
                size,
                received: 0,
            },
        );
        self.events.push(TransferProgress {
            id,
            name: name.to_string(),
            outgoing: false,
            total: size,
            done: 0,
            state: TransferState::Running,
        });
        Ok(())
    }

    fn fail(&mut self, id: u32, message: &str) {
        if let Some(o) = self.outgoing.remove(&id) {
            self.events
                .push(progress_out(id, &o, TransferState::Failed(message.into())));
        }
        if let Some(inc) = self.incoming.remove(&id) {
            drop(inc.file);
            let _ = std::fs::remove_file(&inc.tmp);
            self.events.push(TransferProgress {
                id,
                name: inc.name,
                outgoing: false,
                total: inc.size,
                done: inc.received,
                state: TransferState::Failed(message.into()),
            });
        }
        if self.expected.remove(&id).is_some() {
            self.events.push(TransferProgress {
                id,
                name: String::new(),
                outgoing: false,
                total: 0,
                done: 0,
                state: TransferState::Failed(message.into()),
            });
        }
    }

    /// Aborts everything (session closed); removes partial files.
    pub fn abort_all(&mut self) {
        let ids: Vec<u32> = self
            .outgoing
            .keys()
            .chain(self.incoming.keys())
            .copied()
            .collect();
        for id in ids {
            self.fail(id, "сеанс завершён");
        }
    }
}

impl Drop for FileTransfers {
    fn drop(&mut self) {
        for inc in self.incoming.values() {
            let _ = std::fs::remove_file(&inc.tmp);
        }
    }
}

fn progress_in(id: u32, inc: &Incoming, state: TransferState) -> TransferProgress {
    TransferProgress {
        id,
        name: inc.name.clone(),
        outgoing: false,
        total: inc.size,
        done: inc.received,
        state,
    }
}

fn progress_out(id: u32, o: &Outgoing, state: TransferState) -> TransferProgress {
    TransferProgress {
        id,
        name: o.name.clone(),
        outgoing: true,
        total: o.size,
        done: o.acked,
        state,
    }
}

fn finish_incoming(inc: &Incoming) -> Result<()> {
    if inc.received != inc.size {
        bail!("получено {} из {} байт", inc.received, inc.size);
    }
    inc.file.sync_all().ok();
    if inc.dest.exists() {
        std::fs::remove_file(&inc.dest)
            .with_context(|| format!("не удалось заменить {}", inc.dest.display()))?;
    }
    std::fs::rename(&inc.tmp, &inc.dest)?;
    Ok(())
}

/// Accepts only a plain file name: no separators, drive letters or parent references.
pub fn validate_file_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 255
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':'])
        || name.chars().any(|c| c.is_control())
    {
        bail!("недопустимое имя файла: {name:?}");
    }
    Ok(())
}

/// Lists a directory; the empty path lists drive roots (Windows) or `/`.
pub fn list_dir(path: &str) -> Result<Vec<FileEntry>> {
    if path.is_empty() {
        return Ok(roots());
    }
    let mut entries = Vec::new();
    for e in std::fs::read_dir(path).with_context(|| format!("не удалось открыть {path}"))?
    {
        let Ok(e) = e else { continue };
        let Ok(meta) = e.metadata() else { continue };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        entries.push(FileEntry {
            name: e.file_name().to_string_lossy().into_owned(),
            is_dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            modified,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

fn roots() -> Vec<FileEntry> {
    let root = |name: String| FileEntry {
        name,
        is_dir: true,
        size: 0,
        modified: 0,
    };
    if cfg!(windows) {
        (b'A'..=b'Z')
            .map(|l| format!("{}:\\", l as char))
            .filter(|p| Path::new(p).exists())
            .map(root)
            .collect()
    } else {
        vec![root("/".into())]
    }
}

/// Joins a remote path component using the remote separator.
pub fn join_path(base: &str, name: &str, sep: char) -> String {
    if base.is_empty() {
        name.to_string()
    } else if base.ends_with(sep) {
        format!("{base}{name}")
    } else {
        format!("{base}{sep}{name}")
    }
}

/// Parent of a remote path; roots ("C:\", "/") return "" (the list of roots).
pub fn parent_path(path: &str, sep: char) -> String {
    let is_root = path == "/" || (path.len() == 3 && path.ends_with(":\\"));
    if path.is_empty() || is_root {
        return String::new();
    }
    let trimmed = path.trim_end_matches(sep);
    match trimmed.rfind(sep) {
        None => String::new(),
        Some(0) => sep.to_string(),
        Some(i) => {
            let head = &trimmed[..i];
            if head.len() == 2 && head.ends_with(':') {
                format!("{head}{sep}")
            } else {
                head.to_string()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(join_path("", "C:\\", '\\'), "C:\\");
        assert_eq!(join_path("C:\\", "Users", '\\'), "C:\\Users");
        assert_eq!(join_path("C:\\Users", "a", '\\'), "C:\\Users\\a");
        assert_eq!(parent_path("C:\\Users\\a", '\\'), "C:\\Users");
        assert_eq!(parent_path("C:\\Users", '\\'), "C:\\");
        assert_eq!(parent_path("C:\\", '\\'), "");
        assert_eq!(parent_path("/etc/ssh", '/'), "/etc");
        assert_eq!(parent_path("/etc", '/'), "/");
        assert_eq!(parent_path("/", '/'), "");
    }

    #[test]
    fn names() {
        assert!(validate_file_name("report.pdf").is_ok());
        for bad in ["", "..", "a/b", "a\\b", "C:x", "x\n"] {
            assert!(validate_file_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn transfer_between_two_engines() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("data.bin");
        let content: Vec<u8> = (0..(CHUNK_SIZE * 3 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(&src, &content).unwrap();

        let mut sender = FileTransfers::new(false);
        let mut receiver = FileTransfers::new(true);
        let start = sender
            .start_send(1, &src, dst_dir.path().to_str().unwrap())
            .unwrap();
        let mut to_receiver = vec![start];
        for _ in 0..1000 {
            let mut to_sender = Vec::new();
            for m in to_receiver.drain(..) {
                to_sender.extend(receiver.handle(&m));
            }
            for m in to_sender {
                sender.handle(&m);
            }
            while let Some(m) = sender.next_message() {
                to_receiver.push(m);
            }
            if to_receiver.is_empty() {
                break;
            }
        }
        assert_eq!(
            std::fs::read(dst_dir.path().join("data.bin")).unwrap(),
            content
        );
        assert!(!dst_dir.path().join("data.bin.mydesk-part").exists());
        let ev = sender.take_events();
        assert_eq!(ev.last().unwrap().state, TransferState::Done);
        // Traversal attempt is rejected.
        let r = receiver.handle(&SessionMsg::FileSendStart {
            id: 2,
            dir: dst_dir.path().to_str().unwrap().into(),
            name: "../evil".into(),
            size: 1,
        });
        assert!(matches!(r[0], SessionMsg::FileError { .. }));
    }
}
