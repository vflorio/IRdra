//! Restarting the board, and knowing after the restart why it happened.
//!
//! The chip only says that the software reset it, so [`restart`] leaves the cause in RTC memory,
//! which keeps its content through any reset but a power-on.

use esp_hal::delay::Delay;
use esp_hal::rtc_cntl::SocResetReason;
use irdra_core::api::status::ResetReason;
use portable_atomic::{AtomicU32, Ordering};

/// Why the firmware restarts the board.
#[derive(Clone, Copy, Debug)]
#[repr(u32)]
pub enum Cause {
    Reboot = 1,
    Panic = 2,
    StuckTask = 3,
}

/// The cause of the restart under way, as a [`Cause`]; 0 if there is none. Only loaded and stored:
/// RTC memory has no atomic read-modify-write.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static CAUSE: AtomicU32 = AtomicU32::new(0);

/// Restarts the board, once the console has printed what is left in the UART's FIFO. SIG goes low
/// with the reset, held by R0.
pub fn restart(cause: Cause) -> ! {
    CAUSE.store(cause as u32, Ordering::Relaxed);
    Delay::new().delay_millis(50);
    esp_hal::system::software_reset()
}

/// Why the board started. Call it once, at boot: it forgets the cause, so that a later reset of
/// another kind is not mistaken for it.
pub fn reason() -> ResetReason {
    let cause = CAUSE.load(Ordering::Relaxed);
    CAUSE.store(0, Ordering::Relaxed);
    match esp_hal::system::reset_reason() {
        Some(SocResetReason::ChipPowerOn) => ResetReason::PowerOn,
        Some(SocResetReason::CoreSw | SocResetReason::Cpu0Sw) => match cause {
            c if c == Cause::Reboot as u32 => ResetReason::Reboot,
            c if c == Cause::Panic as u32 => ResetReason::Panic,
            c if c == Cause::StuckTask as u32 => ResetReason::StuckTask,
            _ => ResetReason::Other,
        },
        Some(SocResetReason::SysRtcWdt | SocResetReason::CoreRtcWdt | SocResetReason::Cpu0RtcWdt) => {
            ResetReason::Watchdog
        }
        Some(SocResetReason::SysBrownOut) => ResetReason::BrownOut,
        _ => ResetReason::Other,
    }
}

/// Called by esp-backtrace once a panic has been printed.
#[unsafe(no_mangle)]
extern "Rust" fn custom_halt() -> ! {
    restart(Cause::Panic)
}
