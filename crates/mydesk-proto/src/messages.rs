use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

/// Sent by the rendezvous server.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ServerMsg {
    /// First message on every connection: a nonce the client must sign.
    Hello {
        nonce: [u8; 32],
        protocol: u32,
    },
    Registered {
        id: String,
    },
    Error {
        message: String,
    },
    HeartbeatAck,
    /// A session was arranged; delivered to both the controller and the host.
    Offer(SessionOffer),
    ConnectFailed {
        target_id: String,
        message: String,
    },
}

/// Sent by a client to the rendezvous server.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ClientMsg {
    Register {
        protocol: u32,
        /// Ed25519 public key; the device ID is bound to it.
        signing_key: [u8; 32],
        /// X25519 static key used in the Noise handshake.
        noise_key: [u8; 32],
        /// Ed25519 signature of `register_payload(nonce, noise_key)`.
        signature: Vec<u8>,
        /// Addresses where the host accepts direct connections.
        local_addrs: Vec<SocketAddr>,
        /// Controller-only clients can open sessions but are not reachable by ID.
        controller_only: bool,
    },
    Heartbeat,
    Connect {
        target_id: String,
    },
}

/// Bytes signed during registration.
pub fn register_payload(nonce: &[u8; 32], noise_key: &[u8; 32]) -> Vec<u8> {
    let mut v = b"mydesk-register-v1".to_vec();
    v.extend_from_slice(nonce);
    v.extend_from_slice(noise_key);
    v
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Host,
    Controller,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SessionOffer {
    pub token: [u8; 16],
    pub role: Role,
    pub peer_id: String,
    pub peer_noise_key: [u8; 32],
    pub peer_addrs: Vec<SocketAddr>,
    /// `None` means "same host as the rendezvous server".
    pub relay_host: Option<String>,
    pub relay_port: u16,
}

/// First frame on a relay or direct connection.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PairHello {
    pub token: [u8; 16],
}

/// `DisplayInfo::name` of the pseudo-display covering all monitors of the host.
pub const ALL_MONITORS: &str = "*all*";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileEncoding {
    /// Baseline JPEG.
    Jpeg,
    /// LZ4-compressed BGRA pixels (size-prefixed block).
    Lz4Bgra,
    /// Single BGRA colour (4 bytes).
    Solid,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub encoding: TileEncoding,
    pub data: Vec<u8>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct VideoFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub tiles: Vec<Tile>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Coordinates are pixels relative to the top-left corner of the current display.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseEvent {
    Move {
        x: i32,
        y: i32,
    },
    Button {
        button: MouseButton,
        down: bool,
        x: i32,
        y: i32,
    },
    /// Wheel deltas in Windows units (120 per notch).
    Wheel {
        dx: i32,
        dy: i32,
    },
}

/// Windows virtual-key code; the host maps it to a scan code.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub vk: u16,
    pub down: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub modified: u64,
}

/// Messages inside the encrypted session channel.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum SessionMsg {
    // --- authentication (host speaks first) ---
    AuthChallenge {
        host_name: String,
        password_slots: u8,
        interactive: bool,
    },
    /// Empty `spake` asks the host user to accept the connection interactively.
    AuthRequest {
        controller_id: String,
        controller_name: String,
        spake: Vec<Vec<u8>>,
    },
    AuthSpake {
        spake: Vec<Vec<u8>>,
    },
    AuthConfirm {
        macs: Vec<[u8; 32]>,
    },
    AuthResult {
        ok: bool,
        mac: Option<[u8; 32]>,
        message: String,
    },

    // --- session ---
    HostInfo {
        hostname: String,
        os: String,
        displays: Vec<DisplayInfo>,
        current_display: u32,
    },
    VideoFrame(VideoFrame),
    FrameAck {
        seq: u64,
    },
    Mouse(MouseEvent),
    Key(KeyEvent),
    CtrlAltDel,
    SelectDisplay {
        index: u32,
    },
    Clipboard {
        text: String,
    },

    // --- files ---
    FileListRequest {
        req: u32,
        path: String,
    },
    FileListResponse {
        req: u32,
        path: String,
        entries: Vec<FileEntry>,
        error: Option<String>,
    },
    FileSendStart {
        id: u32,
        dir: String,
        name: String,
        size: u64,
    },
    FileChunk {
        id: u32,
        offset: u64,
        data: Vec<u8>,
    },
    FileSendEnd {
        id: u32,
    },
    FileAck {
        id: u32,
        received: u64,
    },
    FileComplete {
        id: u32,
    },
    FileError {
        id: u32,
        message: String,
    },
    FileDownloadRequest {
        id: u32,
        path: String,
    },

    Ping {
        ts: u64,
    },
    Pong {
        ts: u64,
    },
    Close {
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let msgs = vec![
            SessionMsg::Mouse(MouseEvent::Button {
                button: MouseButton::Right,
                down: true,
                x: 10,
                y: -3,
            }),
            SessionMsg::VideoFrame(VideoFrame {
                seq: 7,
                width: 1920,
                height: 1080,
                tiles: vec![Tile {
                    x: 0,
                    y: 64,
                    width: 64,
                    height: 64,
                    encoding: TileEncoding::Lz4Bgra,
                    data: vec![1, 2, 3],
                }],
            }),
            SessionMsg::Clipboard {
                text: "привет".into(),
            },
        ];
        for m in msgs {
            let bytes = postcard::to_stdvec(&m).unwrap();
            let back: SessionMsg = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(m, back);
        }
        let offer = ServerMsg::Offer(SessionOffer {
            token: [9; 16],
            role: Role::Host,
            peer_id: "123456789".into(),
            peer_noise_key: [1; 32],
            peer_addrs: vec!["192.168.1.2:21118".parse().unwrap()],
            relay_host: None,
            relay_port: 21117,
        });
        let bytes = postcard::to_stdvec(&offer).unwrap();
        assert_eq!(offer, postcard::from_bytes::<ServerMsg>(&bytes).unwrap());
    }
}
