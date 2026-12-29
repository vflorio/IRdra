//! The board itself: the watchdog that reboots it when it hangs, restarts and their cause, and what
//! happened since boot.

pub mod counters;
pub mod reset;
pub mod watchdog;
