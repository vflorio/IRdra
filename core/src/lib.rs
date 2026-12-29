//! IRdra core: everything that needs no hardware, tested on the host with `cargo test`.
//!
//! The firmware is a thin adapter around this crate: it reads bytes and events from the
//! peripherals, hands them to the pure functions here, and performs whatever they decide.
//! Fallible steps return `Result` with a domain error, so each pipeline reads as a chain of `?`
//! and the error that stops it says exactly what the caller should report.
//!
//! - [`ir`]: signals, codes, and the protocols between them, both ways.
//! - [`jobs`]: the keys the channels are asked to send, and which one goes out next.
//! - [`net`]: the board on its network: identity, Wi-Fi, mDNS, and the settings kept in flash.
//! - [`api`]: how hosts and people talk to the board: HTTP, the serial console, the reports.

#![cfg_attr(not(test), no_std)]

pub mod api;
pub mod board;
pub mod channel;
pub mod ir;
pub mod jobs;
pub mod net;
mod text;
pub mod watch;

pub use channel::{Channel, InvalidChannel};
pub use ir::code::{Code, CodeError, Protocol};
pub use ir::decode::{Decoded, Received, decode};
pub use ir::encode::{Toggle, encode, encode_into};
pub use ir::signal::{Frame, Raw, RawError, Signal};
