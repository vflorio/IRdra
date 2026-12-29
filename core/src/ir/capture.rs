//! Capturing: what the receiver sees, grouped into key presses.
//!
//! The firmware hands every burst the receiver records to a [`Grouper`]; the grouper splits it
//! into frames, and gathers the frames of one key press into a [`Press`]: the first frame (the
//! intro), the first repeat frame, how many repeats followed, the gaps between them, and the
//! carrier pulse count. A press ends after [`PRESS_SILENCE_US`] without any frame.
//!
//! Everything here is pure: time comes in as microsecond timestamps, so the whole policy is tested
//! on the host.

use crate::ir::decode::{Decoded, Received, decode};
use crate::ir::signal::{CARRIER_MAX_HZ, CARRIER_MIN_HZ, Durations};

/// Silence that ends a key press.
pub const PRESS_SILENCE_US: u64 = 250_000;

/// Shortest space taken as a gap between frames rather than a space inside one.
///
/// The longest space inside a frame of the protocols the board knows is NEC's lead-in space,
/// 4.5 ms; the shortest gap is RCA's, 16 units of 460 µs = 7.4 ms. The receiver's idle threshold
/// can be longer than this (a single burst then holds several frames, split here) but not shorter.
pub const FRAME_GAP_MIN_US: u16 = 6_000;

/// Gap after a frame when nothing followed it: long enough for any known protocol.
pub const GAP_DEFAULT_US: u32 = 50_000;

/// How much longer the board's receiver makes each mark, to correct the carrier estimate with.
/// Zero until measured on the bench: the decoders measure it on every frame they read.
pub const MARK_EXCESS_US: u32 = 0;

/// Durations of a frame and of the same frame seen again differ by at most this fraction (1/5),
/// or by [`SAME_SLACK_US`], whichever is larger.
const SAME_DIVISOR: u32 = 5;
const SAME_SLACK_US: u32 = 120;

/// One burst recorded by the receiver: marks and spaces in microseconds, starting with a mark.
#[derive(Clone, Copy, Debug)]
pub struct Burst<'a> {
    /// When its first mark started.
    pub start_us: u64,
    /// Alternating mark and space. A trailing space, or anything after a zero duration, is ignored.
    pub durations: &'a [u16],
    /// Carrier cycles counted during the burst; 0 if not measured.
    pub carrier_pulses: u32,
}

/// How a held key repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatKind {
    /// Only one frame was seen.
    None,
    /// The intro is sent again (Sony, RC5, RC6, NEC2…).
    Same,
    /// A different frame follows the intro, usually a short one: the NEC "ditto".
    Ditto,
}

/// A captured frame: its durations, and the silence after it if another frame followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedFrame {
    durations: Durations,
    gap_us: Option<u32>,
}

impl CapturedFrame {
    /// Marks and spaces, starting and ending with a mark.
    pub fn durations(&self) -> &[u16] {
        &self.durations
    }

    /// The measured silence after the frame, up to the next one.
    pub fn gap_us(&self) -> Option<u32> {
        self.gap_us
    }

    fn length_us(&self) -> u32 {
        sum(&self.durations)
    }
}

/// One key press: the intro, the first repeat frame, and what was counted along the way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Press {
    start_us: u64,
    /// End of the last mark of the last frame.
    end_us: u64,
    intro: CapturedFrame,
    repeat: Option<CapturedFrame>,
    repeats: u16,
    irregular: bool,
    carrier_pulses: u64,
    /// Total and count of the marks of the bursts the pulses were counted in.
    mark_us: u64,
    marks: u32,
}

impl Press {
    /// When the first mark started.
    pub fn start_us(&self) -> u64 {
        self.start_us
    }

    /// When the last mark ended.
    pub fn end_us(&self) -> u64 {
        self.end_us
    }

    pub fn intro(&self) -> &CapturedFrame {
        &self.intro
    }

    /// The first frame after the intro, if any.
    pub fn repeat(&self) -> Option<&CapturedFrame> {
        self.repeat.as_ref()
    }

    /// Frames after the intro.
    pub fn repeats(&self) -> u16 {
        self.repeats
    }

    /// Some frame after the first repeat was not like it, so the press is more than an intro and
    /// a repeated frame: a raw replay of it would not be faithful.
    pub fn irregular(&self) -> bool {
        self.irregular
    }

    pub fn repeat_kind(&self) -> RepeatKind {
        match &self.repeat {
            None => RepeatKind::None,
            Some(repeat) if same_frame(&self.intro.durations, &repeat.durations) => RepeatKind::Same,
            Some(_) => RepeatKind::Ditto,
        }
    }

    /// Silence after the intro: measured, or [`GAP_DEFAULT_US`] if nothing followed it.
    pub fn intro_gap_us(&self) -> u32 {
        self.intro.gap_us.unwrap_or(GAP_DEFAULT_US)
    }

    /// Silence after each repeat frame: measured between two repeats if the press had them,
    /// otherwise the one that keeps the period of the intro, start to start (NEC sends its dittos
    /// at the period of its frames); `None` without a repeat frame.
    pub fn repeat_gap_us(&self) -> Option<u32> {
        let repeat = self.repeat.as_ref()?;
        let period = self.intro.length_us() + self.intro_gap_us();
        Some(
            repeat.gap_us.unwrap_or_else(|| period.saturating_sub(repeat.length_us()).max(u32::from(FRAME_GAP_MIN_US))),
        )
    }

    /// The carrier, from the pulses counted over the marks: `None` without pulses or out of range.
    ///
    /// The receiver lengthens each mark by `excess_us` (a decoder measures it); without the
    /// correction, the carrier comes out low by about the excess over the mean mark.
    pub fn carrier_hz(&self, excess_us: u32) -> Option<u32> {
        let mark_us = self.mark_us.checked_sub(u64::from(self.marks) * u64::from(excess_us))?;
        let hz = (self.carrier_pulses * 1_000_000 + mark_us / 2).checked_div(mark_us)?;
        u32::try_from(hz).ok().filter(|hz| (CARRIER_MIN_HZ..=CARRIER_MAX_HZ).contains(hz))
    }

    /// Whether the press overlaps the time from `from_us` to `until_us` (a transmission of the
    /// board, which its own receivers may have seen).
    pub fn overlaps(&self, from_us: u64, until_us: u64) -> bool {
        self.start_us < until_us && from_us < self.end_us
    }

    /// What a decoder needs of the press.
    pub fn received(&self, carrier_hz: Option<u32>) -> Received<'_> {
        Received { carrier_hz, intro: &self.intro.durations, repeat: self.repeat.as_ref().map(|r| &r.durations[..]) }
    }

    fn new(start_us: u64, durations: Durations) -> Self {
        let end_us = start_us + u64::from(sum(&durations));
        let intro = CapturedFrame { durations, gap_us: None };
        Self {
            start_us,
            end_us,
            intro,
            repeat: None,
            repeats: 0,
            irregular: false,
            carrier_pulses: 0,
            mark_us: 0,
            marks: 0,
        }
    }

    /// Adds a frame that starts after the end of the last one.
    fn push(&mut self, start_us: u64, durations: Durations) {
        let gap_us = u32::try_from(start_us - self.end_us).unwrap_or(u32::MAX);
        self.end_us = start_us + u64::from(sum(&durations));
        self.repeats = self.repeats.saturating_add(1);
        match &mut self.repeat {
            None => {
                self.intro.gap_us = Some(gap_us);
                self.repeat = Some(CapturedFrame { durations, gap_us: None });
            }
            Some(repeat) => {
                // The gap measured is the one after the previous frame: if it was the repeat frame,
                // it is the repeat gap.
                if self.repeats == 2 {
                    repeat.gap_us = Some(gap_us);
                }
                self.irregular |= !same_frame(&repeat.durations, &durations);
            }
        }
    }

    fn count_carrier(&mut self, burst: &[u16], pulses: u32) {
        self.carrier_pulses += u64::from(pulses);
        let marks = burst.iter().step_by(2);
        self.marks += u32::try_from(marks.len()).unwrap_or(u32::MAX);
        self.mark_us += marks.map(|&d| u64::from(d)).sum::<u64>();
    }
}

/// What the learner reports of a press: the press, its carrier and the code it decodes to.
#[derive(Clone, Copy, Debug)]
pub struct Report<'a> {
    pub press: &'a Press,
    pub carrier_hz: Option<u32>,
    pub decoded: Option<Decoded>,
    /// The press overlapped a transmission of the board.
    pub during_tx: bool,
}

impl<'a> Report<'a> {
    pub fn new(press: &'a Press, during_tx: bool) -> Self {
        let carrier_hz = press.carrier_hz(MARK_EXCESS_US);
        Self { press, carrier_hz, decoded: decode(&press.received(carrier_hz)), during_tx }
    }
}

/// Gathers frames into key presses.
///
/// A press is about 2 KiB, so the grouper keeps the one it ended and lends it out, rather than
/// returning it by value: on the board, the grouper lives in a static and no press is ever copied
/// onto a stack.
#[derive(Clone, Debug, Default)]
pub struct Grouper {
    press: Option<Press>,
    ended: Option<Press>,
}

impl Grouper {
    pub const fn new() -> Self {
        Self { press: None, ended: None }
    }

    /// Adds a burst; returns the press it ended, if it came after [`PRESS_SILENCE_US`] of silence.
    ///
    /// Frames of fewer than two marks are taken as noise and dropped, and so are bursts that start
    /// before the end of the previous one (the clock of the caller went backwards).
    pub fn push(&mut self, burst: &Burst<'_>) -> Option<&Press> {
        let durations = marks_and_spaces(burst.durations);
        let ended = self.end_if_silent(burst.start_us);
        let mut kept = false;
        for (offset, frame) in frames(durations) {
            let start_us = burst.start_us + u64::from(offset);
            let Ok(frame) = Durations::from_slice(frame) else {
                // Longer than the transmitter can play: keep the press, but say it is incomplete.
                self.press.as_mut().into_iter().for_each(|p| p.irregular = true);
                continue;
            };
            match &mut self.press {
                Some(press) if start_us >= press.end_us => press.push(start_us, frame),
                Some(_) => continue,
                None => self.press = Some(Press::new(start_us, frame)),
            }
            kept = true;
        }
        if kept {
            self.press.as_mut().into_iter().for_each(|p| p.count_carrier(durations, burst.carrier_pulses));
        }
        if ended { self.ended.as_ref() } else { None }
    }

    /// Returns the press in progress if it has been silent for [`PRESS_SILENCE_US`] at `now_us`.
    pub fn poll(&mut self, now_us: u64) -> Option<&Press> {
        if self.end_if_silent(now_us) { self.ended.as_ref() } else { None }
    }

    /// Moves the press in progress to `ended` if it has been silent long enough.
    fn end_if_silent(&mut self, now_us: u64) -> bool {
        let silent = self.press.as_ref().is_some_and(|press| now_us.saturating_sub(press.end_us) >= PRESS_SILENCE_US);
        if silent {
            self.ended = self.press.take();
        }
        silent
    }

    /// The last press that ended, as [`Grouper::push`] or [`Grouper::poll`] returned it.
    pub fn ended(&self) -> Option<&Press> {
        self.ended.as_ref()
    }

    /// When to call [`Grouper::poll`] next: `None` while no press is in progress.
    pub fn deadline_us(&self) -> Option<u64> {
        self.press.as_ref().map(|press| press.end_us + PRESS_SILENCE_US)
    }
}

/// The durations up to the first zero, without a trailing space.
fn marks_and_spaces(durations: &[u16]) -> &[u16] {
    let end = durations.iter().position(|&d| d == 0).unwrap_or(durations.len());
    let end = if end % 2 == 0 { end.saturating_sub(1) } else { end };
    &durations[..end]
}

/// Splits mark-and-space durations at every space of at least [`FRAME_GAP_MIN_US`], dropping the
/// pieces of fewer than two marks; yields each frame with its start offset in the burst.
fn frames(durations: &[u16]) -> impl Iterator<Item = (u32, &[u16])> {
    let gap = |i: usize, d: &u16| i % 2 == 1 && *d >= FRAME_GAP_MIN_US;
    let mut offset = 0u32;
    let mut rest = durations;
    core::iter::from_fn(move || {
        while !rest.is_empty() {
            let len = rest.iter().enumerate().position(|(i, d)| gap(i, d)).unwrap_or(rest.len());
            let (frame, tail) = rest.split_at(len);
            let start = offset;
            let (gap_us, tail) = tail.split_first().map_or((0, tail), |(&g, t)| (u32::from(g), t));
            offset += sum(frame) + gap_us;
            rest = tail;
            if frame.len() >= 3 {
                return Some((start, frame));
            }
        }
        None
    })
}

/// Whether two frames are the same frame seen twice, within the receiver's jitter.
fn same_frame(a: &[u16], b: &[u16]) -> bool {
    let close = |(&a, &b): (&u16, &u16)| {
        let (a, b) = (u32::from(a), u32::from(b));
        a.abs_diff(b) <= SAME_SLACK_US.max(a.max(b) / SAME_DIVISOR)
    };
    a.len() == b.len() && a.iter().zip(b).all(close)
}

fn sum(durations: &[u16]) -> u32 {
    durations.iter().map(|&d| u32::from(d)).sum()
}

/// Keys of the board remembered by [`Transmissions`].
const TRANSMISSIONS: usize = 16;

/// When the board last transmitted, which its own receivers may have seen.
///
/// A press is only published once 250 ms of silence have ended it, and by then the board may have
/// sent several keys on other channels: so the last [`TRANSMISSIONS`] are kept, not just one.
#[derive(Debug)]
pub struct Transmissions {
    /// First and last mark of each key, in microseconds since boot.
    spans: [(u64, u64); TRANSMISSIONS],
    last: usize,
}

impl Default for Transmissions {
    fn default() -> Self {
        Self::new()
    }
}

impl Transmissions {
    pub const fn new() -> Self {
        Self { spans: [(0, 0); TRANSMISSIONS], last: 0 }
    }

    /// Adds a key whose first frame lasts from `start_us` to `end_us`.
    pub fn add(&mut self, start_us: u64, end_us: u64) {
        self.last = (self.last + 1) % TRANSMISSIONS;
        self.spans[self.last] = (start_us, end_us);
    }

    /// Moves the end of the last key to that of one more of its frames.
    pub fn extend(&mut self, end_us: u64) {
        self.spans[self.last].1 = end_us;
    }

    /// Whether `press` overlaps any of the keys.
    pub fn overlap(&self, press: &Press) -> bool {
        self.spans.iter().any(|&(from, until)| press.overlaps(from, until))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::code::Code;
    use crate::ir::decode::decode;
    use crate::ir::encode::{Toggle, encode};
    use crate::ir::signal::Signal;

    /// Plays a signal as a receiver would see it: the intro and `repeats` repeat frames from
    /// `start_us`, each mark `excess_us` longer and each space as much shorter, one burst per
    /// frame, with the carrier pulses of the real (unstretched) marks.
    fn played(
        signal: &Signal,
        repeats: usize,
        start_us: u64,
        excess_us: u16,
    ) -> heapless::Vec<(u64, Durations, u32), 64> {
        let frames = core::iter::once(signal.intro()).chain(core::iter::repeat_n(signal.repeat().unwrap(), repeats));
        let mut at = start_us;
        let mut out = heapless::Vec::new();
        for frame in frames {
            let real_marks: u32 = frame.durations().iter().step_by(2).map(|&d| u32::from(d)).sum();
            let pulses = u32::try_from(u64::from(real_marks) * u64::from(signal.carrier_hz()) / 1_000_000).unwrap();
            let seen = frame
                .durations()
                .iter()
                .enumerate()
                .map(|(i, &d)| if i % 2 == 0 { d + excess_us } else { d - excess_us })
                .collect();
            out.push((at, seen, pulses)).unwrap();
            at += u64::from(frame.length_us());
        }
        out
    }

    fn group(bursts: &[(u64, Durations, u32)]) -> (Grouper, heapless::Vec<Press, 4>) {
        let mut grouper = Grouper::new();
        let mut presses = heapless::Vec::new();
        for (start_us, durations, carrier_pulses) in bursts {
            let burst = Burst { start_us: *start_us, durations, carrier_pulses: *carrier_pulses };
            if let Some(press) = grouper.push(&burst).cloned() {
                presses.push(press).unwrap();
            }
        }
        (grouper, presses)
    }

    fn finished(bursts: &[(u64, Durations, u32)]) -> Press {
        let (mut grouper, presses) = group(bursts);
        assert!(presses.is_empty());
        let deadline = grouper.deadline_us().unwrap();
        assert_eq!(grouper.poll(deadline - 1), None);
        let press = grouper.poll(deadline).cloned().unwrap();
        assert_eq!(grouper.ended(), Some(&press));
        assert_eq!(grouper.deadline_us(), None);
        press
    }

    fn signal(code: &str) -> Signal {
        encode(&code.parse::<Code>().unwrap(), Toggle::default()).unwrap()
    }

    #[test]
    fn nec_held_key_is_an_intro_and_dittos() {
        let nec = signal("nec1:4:8");
        let press = finished(&played(&nec, 5, 1_000, 80));
        assert_eq!(press.repeat_kind(), RepeatKind::Ditto);
        assert_eq!(press.repeats(), 5);
        assert!(!press.irregular());
        assert_eq!(press.intro().durations().len(), 67);
        let ditto = nec.repeat().unwrap().durations();
        assert_eq!(press.repeat().unwrap().durations(), [ditto[0] + 80, ditto[1] - 80, ditto[2] + 80]);
        // Gaps as played, plus the excess the receiver took off the last mark.
        assert_eq!(press.intro_gap_us(), nec.intro().gap_us() - 80);
        assert_eq!(press.repeat_gap_us(), Some(nec.repeat().unwrap().gap_us() - 80));
        let carrier = press.carrier_hz(80).unwrap();
        assert!(carrier.abs_diff(nec.carrier_hz()) < 100, "{carrier}");
        let decoded = decode(&press.received(Some(carrier))).unwrap();
        assert_eq!(decoded.code, "nec1:4:8".parse().unwrap());
    }

    #[test]
    fn full_frame_repeats_and_short_presses() {
        let sony = finished(&played(&signal("sony12:1:51"), 2, 0, 60));
        assert_eq!(sony.repeat_kind(), RepeatKind::Same);
        assert_eq!(sony.repeats(), 2);

        let short = finished(&played(&signal("rc5:5:35"), 0, 0, 60));
        assert_eq!(short.repeat_kind(), RepeatKind::None);
        assert_eq!(short.repeat(), None);
        assert_eq!(short.intro_gap_us(), GAP_DEFAULT_US);
        assert_eq!(short.repeat_gap_us(), None);
        assert_eq!(decode(&short.received(None)).unwrap().code, "rc5:5:35".parse().unwrap());
    }

    #[test]
    fn one_repeat_keeps_the_intro_period() {
        let nec = signal("nec1:4:8");
        let press = finished(&played(&nec, 1, 0, 0));
        assert_eq!(press.repeat().unwrap().gap_us(), None);
        // NEC sends its dittos at the period of its frames: the gap guessed is the real one.
        assert_eq!(press.repeat_gap_us(), Some(nec.repeat().unwrap().gap_us()));
    }

    #[test]
    fn silence_separates_presses() {
        let rc5 = signal("rc5:5:35");
        let mut bursts = played(&rc5, 1, 0, 0);
        let second = u64::from(rc5.intro().length_us()) * 2 + PRESS_SILENCE_US + 10_000;
        bursts.extend(played(&rc5, 0, second, 0));
        let (mut grouper, presses) = group(&bursts);
        assert_eq!(presses.len(), 1);
        assert_eq!(presses[0].repeats(), 1);
        let last = grouper.poll(u64::MAX).cloned().unwrap();
        assert_eq!(last.start_us(), second);
        assert_eq!(last.repeats(), 0);
    }

    #[test]
    fn a_long_burst_is_split_into_frames() {
        // RCA's gap (7.4 ms) is shorter than the receiver's idle threshold: its frames come in one
        // burst, with the gaps inside.
        let rca = signal("rca:3:4");
        let bursts = played(&rca, 3, 500, 0);
        let mut joined = Durations::new();
        let mut pulses = 0;
        for (i, (_, durations, p)) in bursts.iter().enumerate() {
            joined.extend_from_slice(durations).unwrap();
            if i + 1 < bursts.len() {
                let gap = if i == 0 { rca.intro().gap_us() } else { rca.repeat().unwrap().gap_us() };
                joined.push(u16::try_from(gap).unwrap()).unwrap();
            }
            pulses += p;
        }
        let one = finished(&[(500, joined, pulses)]);
        let apart = finished(&bursts);
        assert_eq!(one, apart);
        assert_eq!(one.repeats(), 3);
        assert_eq!(one.intro_gap_us(), rca.intro().gap_us());
        assert!(one.carrier_hz(0).unwrap().abs_diff(rca.carrier_hz()) < 100);
    }

    #[test]
    fn noise_and_trailing_spaces_are_dropped() {
        let glitch = Durations::from_slice(&[40]).unwrap();
        let (grouper, _) = group(&[(0, glitch.clone(), 1), (100, Durations::from_slice(&[40, 300]).unwrap(), 2)]);
        assert_eq!(grouper.deadline_us(), None);

        let rc5 = signal("rc5:5:35");
        let mut with_idle = played(&rc5, 0, 0, 0);
        with_idle[0].1.extend_from_slice(&[15_000, 0, 7]).unwrap();
        assert_eq!(finished(&with_idle).intro().durations(), rc5.intro().durations());
    }

    #[test]
    fn a_changing_repeat_is_irregular() {
        let mut bursts = played(&signal("nec1:4:8"), 2, 0, 0);
        let last = bursts.last_mut().unwrap();
        last.1[0] /= 2;
        let press = finished(&bursts);
        assert_eq!(press.repeats(), 2);
        assert!(press.irregular());
    }

    #[test]
    fn carrier_needs_pulses_in_range() {
        let mut bursts = played(&signal("nec1:4:8"), 0, 0, 0);
        bursts[0].2 = 0;
        assert_eq!(finished(&bursts).carrier_hz(0), None);
        bursts[0].2 = 1;
        assert_eq!(finished(&bursts).carrier_hz(0), None);
    }

    #[test]
    fn overlap_with_a_transmission() {
        let press = finished(&played(&signal("rc5:5:35"), 0, 10_000, 0));
        let end = press.end_us();
        assert!(press.overlaps(0, 10_001));
        assert!(press.overlaps(end - 1, end + 5));
        assert!(!press.overlaps(0, 10_000));
        assert!(!press.overlaps(end, end + 5));
    }

    #[test]
    fn a_transmission_is_remembered_after_others() {
        let press = finished(&played(&signal("rc5:5:35"), 0, 10_000, 0));
        let end = press.end_us();
        let mut sent = Transmissions::new();
        assert!(!sent.overlap(&press));
        sent.add(9_000, 9_500);
        assert!(!sent.overlap(&press));
        sent.extend(end);
        for n in 1..TRANSMISSIONS as u64 {
            sent.add(end + n * 1_000, end + n * 1_000 + 500);
        }
        assert!(sent.overlap(&press));
        sent.add(end + 100_000, end + 100_500);
        assert!(!sent.overlap(&press));
    }

    #[test]
    fn frame_likeness() {
        assert!(same_frame(&[564, 1_690, 564], &[650, 1_600, 480]));
        assert!(same_frame(&[9_000, 4_500], &[9_500, 4_000]));
        assert!(!same_frame(&[564, 564], &[564, 1_690]));
        assert!(!same_frame(&[564, 564, 564], &[564, 564]));
    }
}
