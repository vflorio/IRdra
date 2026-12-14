//! The learner: groups the receiver's bursts into key presses, decodes each press, logs it, and
//! publishes it as JSON for `POST /learn` and the console's `learn`.
//!
//! A press is rendered once, into [`LEARNED`]; readers copy it out in pieces and check its
//! sequence number, so a reader never holds the buffer while it writes to a socket.

use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Duration, Instant, Timer};
use irdra_core::api::{CAPTURE_JSON_MAX, capture_json};
use irdra_core::capture::{Burst, Grouper, Press, RepeatKind, Report};
use log::{info, warn};

use crate::rx::{BURSTS, FILLED, FREE, Filled};
use crate::tx;

/// How often a reader waiting for a press looks for a new one.
const WAIT_STEP: Duration = Duration::from_millis(20);

/// The last press, rendered.
pub struct Learned {
    /// Incremented for every press rendered; 0 before the first.
    seq: u32,
    len: usize,
    json: [u8; CAPTURE_JSON_MAX],
}

impl Learned {
    const fn new() -> Self {
        Self { seq: 0, len: 0, json: [0; CAPTURE_JSON_MAX] }
    }

    /// The press's JSON, if it is still the press `seq`.
    pub fn json(&self, seq: u32) -> Option<&[u8]> {
        (self.seq == seq).then_some(&self.json[..self.len])
    }
}

pub static LEARNED: Mutex<CriticalSectionRawMutex, Learned> = Mutex::new(Learned::new());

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
    let (from, until) = tx::last_transmission();
    let report = Report::new(press, press.overlaps(from, until));
    log_report(&report);
    LEARNED.lock().await.render(&report);
}

impl Learned {
    fn render(&mut self, report: &Report<'_>) {
        match capture_json(report, &mut self.json) {
            Ok(len) => {
                self.len = len;
                self.seq = self.seq.wrapping_add(1).max(1);
            }
            Err(e) => warn!("capture not published: {e:?}"),
        }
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

/// The sequence number of the last press; a reader waits for the next one with [`wait_after`].
pub async fn latest() -> u32 {
    LEARNED.lock().await.seq
}

/// Waits for a press after `seq` until `deadline`; returns the new press's sequence number.
pub async fn wait_after(seq: u32, deadline: Instant) -> Option<u32> {
    loop {
        let latest = latest().await;
        if latest != seq {
            return Some(latest);
        }
        if Instant::now() >= deadline {
            return None;
        }
        Timer::after(WAIT_STEP).await;
    }
}
