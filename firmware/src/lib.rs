//! IRdra firmware library: hardware drivers only.
//!
//! Everything that needs no chip lives in `irdra-core`; the modules here move bytes and events
//! between the peripherals and it.

#![no_std]

pub mod arbiter;
pub mod learn;
pub mod mux;
pub mod net;
pub mod phy;
pub mod rx;
pub mod tx;

pub use mux::Mux;
