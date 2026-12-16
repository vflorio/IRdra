//! IRdra firmware library: hardware drivers only.
//!
//! Everything that needs no chip lives in `irdra-core`; the modules here move bytes and events
//! between the peripherals and it.

#![no_std]

pub mod arbiter;
pub mod counters;
pub mod learn;
pub mod mdns;
pub mod mux;
pub mod net;
pub mod phy;
pub mod reset;
pub mod rx;
pub mod settings;
pub mod tx;
pub mod watchdog;

pub use mux::Mux;
