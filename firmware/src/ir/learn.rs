//! The learner: groups the receiver's bursts into key presses, decodes each press, logs it, and
//! publishes it as JSON, in [`LEARNED`], for `POST /learn`, `GET /events` and the console's `learn`.

use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::semaphore::{GreedySemaphore, Semaphore, SemaphoreReleaser};
use embassy_time::{Duration, Instant, Timer};
use irdra_core::api::history::History;
use irdra_core::ir::capture::{Burst, Grouper, Press, RepeatKind, Report};
use log::{info, warn};

use crate::ir::rx::{BURSTS, FILLED, FREE, Filled};
use crate::ir::tx;
use crate::sys::counters::{CAPTURES, UNDECODED};

/// How often a reader waiting for a press looks for a new one.
const WAIT_STEP: Duration = Duration::from_millis(20);

/// Clients subscribed to `/events` at once: each holds an HTTP worker for as long as it stays.
const SUBSCRIBERS_MAX: usize = 2;

/// The last presses, rendered.
pub static LEARNED: Mutex<CriticalSectionRawMutex, History> = Mutex::new(History::new());

static SUBSCRIBERS: GreedySemaphore<CriticalSectionRawMutex> = GreedySemaphore::new(SUBSCRIBERS_MAX);

/// A place among the `/events` subscribers, given back when dropped.
pub type Subscription = SemaphoreReleaser<'static, GreedySemaphore<CriticalSectionRawMutex>>;

/// Takes a place among the `/events` subscribers, if one is free.
pub fn subscribe() -> Option<Subscription> {
    SUBSCRIBERS.try_acquire(1)
}

/// Takes the receiver's bursts and publishes every press, forever.
pub async fn run(grouper: &'static mut Grouper) -> ! {
    loop {
        let next = match grouper.deadline_us() {
            Some(deadline) => select(FILLED.receive(), Timer::at(Instant::from_micros(deadline))).await,
            None => Either::First(FILLED.receive().await),
        };
        let ended = match next {
            Either::First(filled) => push(grouper, filled),
            Either::Second(()) => grouper.poll(Instant::now().as_micros()).is_some(),
        };
        if let Some(press) = grouper.ended().filter(|_| ended) {
            publish(press).await;
        }
    }
}

/// Adds a burst to the press in progress and gives its buffer back; returns whether it ended the
/// previous press.
fn push(grouper: &mut Grouper, filled: Filled) -> bool {
    let index = usize::from(filled.index);
    let ended = BURSTS[index].lock(|burst| {
        let burst = burst.borrow();
        let burst = Burst { start_us: filled.start_us, durations: &burst, carrier_pulses: filled.carrier_pulses };
        grouper.push(&burst).is_some()
    });
    // The buffer came from FREE, which has room for every buffer.
    let _ = FREE.try_send(filled.index);
    ended
}

async fn publish(press: &Press) {
    let report = Report::new(press, tx::overlaps(press));
    log_report(&report);
    CAPTURES.add_one();
    if report.decoded.is_none() {
        UNDECODED.add_one();
    }
    if let Err(e) = LEARNED.lock().await.record(&report) {
        warn!("capture not published: {e:?}");
    }
}

fn log_report(report: &Report<'_>) {
    let press = report.press;
    let kind = match press.repeat_kind() {
        RepeatKind::None => "",
        RepeatKind::Same => " (same frame)",
        RepeatKind::Ditto => " (ditto)",
    };
    let flags = match (report.during_tx, press.irregular()) {
        (false, false) => "",
        (true, false) => ", during a transmission",
        (false, true) => ", irregular",
        (true, true) => ", during a transmission, irregular",
    };
    let durations = press.intro().durations().len();
    match (report.decoded, report.carrier_hz) {
        (Some(d), Some(hz)) => info!("capture: {}, {hz} Hz, {} repeats{kind}{flags}", d.code, press.repeats()),
        (Some(d), None) => info!("capture: {}, carrier not measured, {} repeats{kind}{flags}", d.code, press.repeats()),
        (None, Some(hz)) => info!("capture: not decoded, {durations} durations, {hz} Hz{flags}"),
        (None, None) => info!("capture: not decoded, {durations} durations, carrier not measured{flags}"),
    }
}

/// The number of the last press; a reader waits for the next one with [`wait_after`].
pub async fn latest() -> u32 {
    LEARNED.lock().await.last()
}

/// Waits for a press after `seq` until `deadline`; returns its number.
pub async fn wait_after(seq: u32, deadline: Instant) -> Option<u32> {
    loop {
        let next = LEARNED.lock().await.next_after(seq);
        if next.is_some() || Instant::now() >= deadline {
            return next;
        }
        Timer::after(WAIT_STEP).await;
    }
}
