//! IRdra core: everything that needs no hardware, tested on the host with `cargo test`.
//!
//! The firmware is a thin adapter around this crate: it reads bytes and events from the
//! peripherals, hands them to the pure functions here, and performs whatever they decide.
//! Fallible steps return `Result` with a domain error, so each pipeline reads as a chain of `?`
//! and the error that stops it says exactly what the caller should report.

#![cfg_attr(not(test), no_std)]

pub mod api;
pub mod board;
pub mod capture;
pub mod channel;
pub mod code;
pub mod console;
pub mod control;
pub mod decode;
pub mod encode;
pub mod history;
pub mod http;
pub mod key;
pub mod ledger;
pub mod list;
pub mod loopback;
pub mod mdns;
pub mod net;
pub mod queue;
pub mod sched;
pub mod send;
pub mod settings;
pub mod signal;
pub mod status;
mod text;
pub mod watch;
pub mod wifi;

pub use channel::{Channel, InvalidChannel};
pub use code::{Code, CodeError, Protocol};
pub use decode::{Decoded, Received, decode};
pub use encode::{Toggle, encode, encode_into};
pub use signal::{Frame, Raw, RawError, Signal};
