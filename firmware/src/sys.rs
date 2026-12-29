//! The board itself: the watchdog that reboots it when it hangs, restarts and their cause, what
//! happened since boot, and the log.

pub mod counters;
pub mod journal;
pub mod reset;
pub mod watchdog;
