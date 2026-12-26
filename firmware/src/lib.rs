//! IRdra firmware library: hardware drivers only.
//!
//! Everything that needs no chip lives in `irdra-core`; the modules here move bytes and events
//! between the peripherals and it.

#![no_std]

pub mod arbiter;
pub mod control;
pub mod counters;
#[cfg(feature = "mini")]
pub mod direct;
pub mod learn;
pub mod mdns;
#[cfg(not(feature = "mini"))]
pub mod mux;
pub mod net;
#[cfg(not(feature = "wifi"))]
pub mod phy;
pub mod reset;
pub mod rx;
pub mod settings;
pub mod tx;
pub mod watchdog;
#[cfg(feature = "wifi")]
pub mod wifi;

/// What routes the transmitter to a channel.
#[cfg(feature = "mini")]
pub type Outputs = direct::Direct;
#[cfg(not(feature = "mini"))]
pub type Outputs = mux::Mux<'static>;
