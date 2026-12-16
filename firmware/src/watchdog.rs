//! The watchdog: reboots the board when it hangs.
//!
//! Two layers. The tasks that the board cannot do without check in ([`check_in`]), and [`run`]
//! restarts the board if one is late: it catches a task that waits forever for an event that never
//! comes. `run` also feeds the hardware watchdog (RWDT), which resets the chip if nothing does: it
//! catches a loop that never yields, or interrupts left off.

use core::cell::RefCell;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::rtc_cntl::{Rwdt, RwdtStage};
use irdra_core::watch::Watch;
use log::error;

use crate::reset::{self, Cause};

/// The hardware watchdog resets the chip when not fed for this long.
const HARDWARE_TIMEOUT: esp_hal::time::Duration = esp_hal::time::Duration::from_secs(5);
const FEED_PERIOD: Duration = Duration::from_secs(1);

/// How often the main executor's task checks in, and how late it may be: printing a whole capture
/// on the console, or erasing a flash sector, holds it for most of a second.
const PULSE_PERIOD: Duration = Duration::from_secs(1);
const PULSE_ALLOWANCE: Duration = Duration::from_secs(5);

/// Who checks in.
#[derive(Clone, Copy, Debug)]
pub enum Task {
    /// The arbiter, whether it transmits or waits for jobs.
    Arbiter,
    /// The executor of every task but the arbiter and the receiver.
    Main,
    /// The network stack, each time it reads the link from the PHY.
    Network,
}

impl Task {
    const ALL: [Self; 3] = [Self::Arbiter, Self::Main, Self::Network];
}

static WATCH: Mutex<CriticalSectionRawMutex, RefCell<Watch<{ Task::ALL.len() }>>> =
    Mutex::new(RefCell::new(Watch::new()));

/// `task` is alive, and checks in again within `allowance`.
pub fn check_in(task: Task, allowance: Duration) {
    let now_us = Instant::now().as_micros();
    WATCH.lock(|watch| watch.borrow_mut().check_in(task as usize, now_us, allowance.as_micros()));
}

/// Starts the hardware watchdog; [`run`] must start feeding it within [`HARDWARE_TIMEOUT`].
pub fn start(rwdt: &mut Rwdt) {
    rwdt.set_timeout(RwdtStage::Stage0, HARDWARE_TIMEOUT);
    rwdt.enable();
    rwdt.feed();
}

/// Feeds the hardware watchdog as long as no task is late, forever. Spawn it on the arbiter's
/// executor, so that the tasks of the main one cannot hold it up.
pub async fn run(mut rwdt: Rwdt) -> ! {
    loop {
        let now_us = Instant::now().as_micros();
        let late = WATCH.lock(|watch| watch.borrow().late(now_us));
        if let Some(task) = late.and_then(|task| Task::ALL.get(task)) {
            error!("{task:?} task is stuck, restarting the board");
            reset::restart(Cause::StuckTask);
        }
        rwdt.feed();
        Timer::after(FEED_PERIOD).await;
    }
}

/// Shows that the main executor still runs its tasks. Spawn it there.
pub async fn pulse() -> ! {
    loop {
        check_in(Task::Main, PULSE_ALLOWANCE);
        Timer::after(PULSE_PERIOD).await;
    }
}
