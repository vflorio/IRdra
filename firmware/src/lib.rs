//! IRdra firmware library: the drivers, and the tasks that move bytes and events between the
//! peripherals, the network and `irdra-core`, where everything that needs no chip lives.
//!
//! - [`ir`]: the transmitter and its outputs, the receivers, the learner, and the arbiter that
//!   feeds the transmitter the scheduler's keys;
//! - [`net`]: the network driver, the PHY or the Wi-Fi radio, mDNS, and the settings in flash;
//! - [`api`]: the HTTP server, the control connection and the serial console;
//! - [`sys`]: the watchdog, restarts and their cause, and the counters for `/status`.

#![no_std]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]
#![deny(clippy::large_stack_frames)]

pub mod api;
pub mod ir;
pub mod net;
pub mod sys;

/// The crate's version and the commit: see `build.rs`.
pub const VERSION: &str = env!("IRDRA_VERSION");
