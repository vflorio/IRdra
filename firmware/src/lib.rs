//! IRdra firmware library: hardware drivers only.
//!
//! Everything that needs no chip lives in `irdra-core`; the modules here move bytes and events
//! between the peripherals and it.

#![no_std]

pub mod arbiter;
pub mod counters;
#[cfg(feature = "mini")]
pub mod direct;
pub mod learn;
pub mod mdns;
#[cfg(not(feature = "mini"))]
pub mod mux;
pub mod net;
#[cfg(feature = "mini")]
pub mod offline;
#[cfg(not(feature = "mini"))]
pub mod phy;
pub mod reset;
pub mod rx;
pub mod settings;
pub mod tx;
pub mod watchdog;

/// What routes the transmitter to a channel.
#[cfg(feature = "mini")]
pub type Outputs = direct::Direct;
#[cfg(not(feature = "mini"))]
pub type Outputs = mux::Mux<'static>;
