//! Platform-independent MyDesk logic: rendezvous client, connection establishment,
//! authentication, host and controller sessions, screen codec and file transfers.
//!
//! OS specifics live behind the traits in [`platform`]; the Windows implementation is in
//! the `mydesk-win` crate and [`platform::mock`] is used by tests.

pub mod auth;
pub mod codec;
pub mod controller;
pub mod files;
pub mod host;
pub mod platform;
pub mod rendezvous;
pub mod runtime;
pub mod transport;
pub mod util;

pub use mydesk_proto as proto;
