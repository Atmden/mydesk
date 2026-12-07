//! MyDesk wire protocol.
//!
//! * [`messages`] — all message types (rendezvous, relay, session).
//! * [`framing`] — length-prefixed plaintext frames used before the secure channel exists.
//! * [`crypto`] — device keys, Noise handshake, encrypted channel and SPAKE2 password auth.

pub mod crypto;
pub mod framing;
pub mod messages;

/// Bumped on incompatible protocol changes.
pub const PROTOCOL_VERSION: u32 = 1;
/// Rendezvous (ID registration and signalling) port.
pub const DEFAULT_RENDEZVOUS_PORT: u16 = 21116;
/// Relay port.
pub const DEFAULT_RELAY_PORT: u16 = 21117;
/// Port a host listens on for direct LAN connections.
pub const DEFAULT_DIRECT_PORT: u16 = 21118;
/// Byte sent by the relay (or a host on a direct connection) once both sides are paired.
/// Server error sent to a host whose ID was registered again from another connection
/// (two running copies sharing one device key).
pub const DISPLACED_MESSAGE: &str = "Это устройство подключилось к серверу из другого места";

pub const PAIRED_ACK: u8 = 0x01;
