//! The last key presses, rendered as JSON, for the readers of `/learn`, `/events` and the console.
//!
//! A press is rendered once and numbered from 1. A reader asks for the press after the last one it
//! has seen, then copies its JSON out in pieces, so it never holds the history while it writes to
//! a socket. Keeping more than one press lets a reader finish with one while the next arrives.

use crate::api::http::HttpError;
use crate::api::{CAPTURE_JSON_MAX, capture_json};
use crate::ir::capture::Report;
use crate::ir::loopback::Seen;

/// Presses held. Two presses are at least 250 ms apart, so a reader can fall behind by more than
/// that before it loses one.
pub const HELD: usize = 2;

pub struct History {
    /// The number of the last press; 0 before the first. A `u32` outlasts any board.
    last: u32,
    slots: [Slot; HELD],
}

struct Slot {
    /// The press rendered here; 0 if none.
    seq: u32,
    seen: Option<Seen>,
    len: usize,
    json: [u8; CAPTURE_JSON_MAX],
}

impl Slot {
    const EMPTY: Self = Self { seq: 0, seen: None, len: 0, json: [0; CAPTURE_JSON_MAX] };
}

impl History {
    pub const fn new() -> Self {
        Self { last: 0, slots: [Slot::EMPTY; HELD] }
    }

    /// Renders a press in place of the oldest one and returns its number.
    pub fn record(&mut self, report: &Report<'_>) -> Result<u32, HttpError> {
        let seq = self.last + 1;
        let slot = &mut self.slots[seq as usize % HELD];
        slot.seq = 0; // whatever happens, the old press is overwritten
        slot.len = capture_json(report, &mut slot.json)?;
        slot.seen = Some(Seen::from(report));
        slot.seq = seq;
        self.last = seq;
        Ok(seq)
    }

    /// The number of the last press; 0 before the first.
    pub fn last(&self) -> u32 {
        self.last
    }

    /// The first press after `seq` still held; its number skips those already overwritten.
    pub fn next_after(&self, seq: u32) -> Option<u32> {
        self.slots.iter().map(|slot| slot.seq).filter(|&held| held > seq).min()
    }

    /// The JSON of press `seq`, if it is still held.
    pub fn json(&self, seq: u32) -> Option<&[u8]> {
        self.slot(seq).map(|slot| &slot.json[..slot.len])
    }

    /// What the loopback check needs of press `seq`, if it is still held.
    pub fn seen(&self, seq: u32) -> Option<Seen> {
        self.slot(seq)?.seen
    }

    fn slot(&self, seq: u32) -> Option<&Slot> {
        self.slots.iter().find(|slot| seq != 0 && slot.seq == seq)
    }
}

impl Default for History {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::capture::{Burst, Grouper};
    use crate::{Code, Toggle, encode};

    /// Records a short press of `code`.
    fn press(history: &mut History, code: &str) -> u32 {
        let signal = encode(&code.parse::<Code>().unwrap(), Toggle::default()).unwrap();
        let mut grouper = Grouper::new();
        let burst = Burst { start_us: 0, durations: signal.intro().durations(), carrier_pulses: 0 };
        assert!(grouper.push(&burst).is_none());
        history.record(&Report::new(grouper.poll(u64::MAX).unwrap(), false)).unwrap()
    }

    fn code(history: &History, seq: u32) -> Option<&str> {
        let json = core::str::from_utf8(history.json(seq)?).unwrap();
        json.strip_prefix(r#"{"code":""#)?.split('"').next()
    }

    #[test]
    fn starts_empty() {
        let history = History::new();
        assert_eq!((history.last(), history.next_after(0), history.json(0)), (0, None, None));
    }

    #[test]
    fn a_reader_gets_every_press_in_order() {
        let mut history = History::new();
        assert_eq!(press(&mut history, "nec1:4:1"), 1);
        assert_eq!(press(&mut history, "nec1:4:2"), 2);
        assert_eq!((history.next_after(0), history.next_after(1), history.next_after(2)), (Some(1), Some(2), None));
        assert_eq!((code(&history, 1), code(&history, 2)), (Some("nec1:4:1"), Some("nec1:4:2")));
        assert_eq!(history.seen(1).and_then(|seen| seen.code), "nec1:4:1".parse().ok());
        assert_eq!(history.seen(3), None);
    }

    #[test]
    fn a_late_reader_skips_the_presses_overwritten() {
        let mut history = History::new();
        for function in 1..=5 {
            press(&mut history, &format!("nec1:4:{function}"));
        }
        assert_eq!(history.last(), 5);
        assert_eq!((history.next_after(1), history.next_after(4)), (Some(4), Some(5)));
        assert_eq!((code(&history, 3), code(&history, 4)), (None, Some("nec1:4:4")));
    }
}
