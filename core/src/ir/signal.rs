//! What the transmitter plays: frames of marks and spaces on a carrier.
//!
//! Every key, code or raw, becomes a [`Signal`] before transmission. A [`Frame`] holds the marks
//! and spaces in microseconds, starting and ending with a mark; the silence after its last mark is
//! kept apart as [`Frame::gap_us`], because it can exceed the 16 bits of a duration (and the RMT
//! never plays it: the transmitter waits it out on a timer).

use core::fmt;

/// Most durations in one frame: the RMT memory of the transmitter (4 blocks of 128 entries).
pub const FRAME_MAX: usize = 512;

/// Carrier duty cycle when the key does not say otherwise.
pub const DUTY_DEFAULT_PERCENT: u8 = 33;

/// Raw keys: accepted carrier range.
pub const CARRIER_MIN_HZ: u32 = 20_000;
pub const CARRIER_MAX_HZ: u32 = 100_000;
/// Raw keys: longest mark; anything longer is not a remote, and would heat the LEDs.
pub const MARK_MAX_US: u32 = 20_000;
/// Raw keys: longest space inside a frame, the 15-bit limit of an RMT entry at 1 µs.
pub const SPACE_MAX_US: u32 = 32_767;

pub type Durations = heapless::Vec<u16, FRAME_MAX>;

/// Most durations in a frame built by an encoder: the longest, Panasonic's, has 99.
const ENCODED_FRAME_MAX: usize = 128;

/// One frame: marks and spaces, then the silence before the next frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// Odd length: mark, space, …, mark. Every duration is non-zero.
    durations: Durations,
    gap_us: u32,
}

impl Frame {
    /// Marks and spaces in microseconds, starting and ending with a mark.
    pub fn durations(&self) -> &[u16] {
        &self.durations
    }

    /// Silence after the last mark, before the next frame may start.
    pub fn gap_us(&self) -> u32 {
        self.gap_us
    }

    /// From the first mark to the end of the gap.
    pub fn length_us(&self) -> u32 {
        self.marks_and_spaces_us() + self.gap_us
    }

    /// From the first mark to the end of the last one.
    pub fn marks_and_spaces_us(&self) -> u32 {
        self.durations.iter().map(|&d| u32::from(d)).sum()
    }

    /// The frame as the RMT plays it: (mark, space) pairs, one per RMT entry. The last pair's
    /// space is 0, which ends the transmission right after the last mark.
    pub fn pulse_pairs(&self) -> impl Iterator<Item = (u16, u16)> + '_ {
        self.durations.chunks(2).map(|pair| (pair[0], pair.get(1).copied().unwrap_or(0)))
    }
}

/// A key ready for the transmitter.
///
/// It takes about 2 KiB, so the firmware keeps the only one in a static and builds every key there,
/// in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signal {
    carrier_hz: u32,
    duty_percent: u8,
    intro: Frame,
    /// [`Frame::EMPTY`] if the key has nothing to repeat.
    repeat: Frame,
    min_repeats: u8,
}

impl Signal {
    /// Nothing to send: a place to build a key in.
    pub const EMPTY: Self = Self {
        carrier_hz: 0,
        duty_percent: DUTY_DEFAULT_PERCENT,
        intro: Frame::EMPTY,
        repeat: Frame::EMPTY,
        min_repeats: 0,
    };

    pub fn carrier_hz(&self) -> u32 {
        self.carrier_hz
    }

    pub fn duty_percent(&self) -> u8 {
        self.duty_percent
    }

    /// Sent once, when the key is pressed.
    pub fn intro(&self) -> &Frame {
        &self.intro
    }

    /// Sent while the key is held; `None` if the key has nothing to repeat.
    pub fn repeat(&self) -> Option<&Frame> {
        Some(&self.repeat).filter(|repeat| !repeat.durations.is_empty())
    }

    /// Repeats sent even on a short press.
    pub fn min_repeats(&self) -> u8 {
        self.min_repeats
    }

    /// The carrier's high and low times in cycles of a `source_hz` clock: see [`carrier_cycles`].
    pub fn carrier_cycles(&self, source_hz: u32) -> (u16, u16) {
        carrier_cycles(source_hz, self.carrier_hz, self.duty_percent)
    }

    /// Becomes a raw key without its frames: returns the intro and the repeat, both empty, to be
    /// filled with [`Frame::append`]. A key with nothing to repeat leaves the second empty.
    pub(crate) fn start_raw(&mut self, carrier_hz: u32, min_repeats: u8) -> (&mut Frame, &mut Frame) {
        self.set(carrier_hz, min_repeats);
        self.intro.copy_from(&[], 0);
        self.repeat.copy_from(&[], 0);
        (&mut self.intro, &mut self.repeat)
    }

    fn set(&mut self, carrier_hz: u32, min_repeats: u8) {
        self.carrier_hz = carrier_hz;
        self.duty_percent = DUTY_DEFAULT_PERCENT;
        self.min_repeats = min_repeats;
    }

    /// Repeat frames to send for a key held `hold_us`: at least `min_repeats`, and enough that
    /// the last frame starts before the hold is over. A key without a repeat frame sends none.
    pub fn repeats_for(&self, hold_us: u32) -> u32 {
        let Some(repeat) = self.repeat() else { return 0 };
        let held = hold_us.saturating_sub(self.intro.length_us());
        u32::from(self.min_repeats).max(held.div_ceil(repeat.length_us().max(1)))
    }

    /// Validates a raw key and turns it into a signal.
    pub fn from_raw(raw: &Raw<'_>) -> Result<Self, RawError> {
        let carrier_hz = (CARRIER_MIN_HZ..=CARRIER_MAX_HZ)
            .contains(&raw.carrier_hz)
            .then_some(raw.carrier_hz)
            .ok_or(RawError::Carrier(raw.carrier_hz))?;
        let mut signal = Self::EMPTY;
        let (intro, repeat) = signal.start_raw(carrier_hz, raw.min_repeats);
        raw_frame(Part::Intro, raw.intro, intro)?;
        raw.repeat.map(|durations| raw_frame(Part::Repeat, durations, repeat)).transpose()?;
        if raw.repeat.is_none() && raw.min_repeats > 0 {
            return Err(RawError::MinRepeatsWithoutRepeat);
        }
        Ok(signal)
    }
}

/// A carrier's high and low times in cycles of a `source_hz` clock: the period rounded to the
/// nearest cycle, split by the duty cycle, with at least one cycle on each side.
pub fn carrier_cycles(source_hz: u32, carrier_hz: u32, duty_percent: u8) -> (u16, u16) {
    let round_div = |a: u32, b: u32| (a + b / 2) / b;
    let period = round_div(source_hz, carrier_hz.max(1)).max(2);
    let high = round_div(period * u32::from(duty_percent), 100).clamp(1, period - 1);
    let cycles = |n: u32| u16::try_from(n).unwrap_or(u16::MAX);
    (cycles(high), cycles(period - high))
}

/// A raw key as the API receives it: durations in microseconds, alternating mark and space,
/// starting with a mark and ending with the space that follows the frame.
#[derive(Clone, Copy, Debug)]
pub struct Raw<'a> {
    pub carrier_hz: u32,
    pub intro: &'a [u32],
    pub repeat: Option<&'a [u32]>,
    pub min_repeats: u8,
}

/// Which frame of a raw key an error is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Intro,
    Repeat,
}

impl fmt::Display for Part {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Intro => "intro",
            Self::Repeat => "repeat",
        })
    }
}

/// Why a raw key was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawError {
    Carrier(u32),
    /// Not mark, space, …, mark, space: the length is odd, or there is no mark at all.
    NotMarkSpacePairs(Part),
    TooLong(Part),
    ZeroDuration {
        part: Part,
        index: usize,
    },
    MarkTooLong {
        part: Part,
        index: usize,
    },
    SpaceTooLong {
        part: Part,
        index: usize,
    },
    MinRepeatsWithoutRepeat,
}

impl fmt::Display for RawError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Carrier(hz) => write!(f, "carrier {hz} Hz out of range {CARRIER_MIN_HZ}..={CARRIER_MAX_HZ}"),
            Self::NotMarkSpacePairs(p) => write!(f, "{p}: expected mark, space pairs ending with the trailing gap"),
            Self::TooLong(p) => write!(f, "{p}: more than {FRAME_MAX} durations"),
            Self::ZeroDuration { part, index } => write!(f, "{part}[{index}]: duration is zero"),
            Self::MarkTooLong { part, index } => write!(f, "{part}[{index}]: mark longer than {MARK_MAX_US} us"),
            Self::SpaceTooLong { part, index } => write!(f, "{part}[{index}]: space longer than {SPACE_MAX_US} us"),
            Self::MinRepeatsWithoutRepeat => f.write_str("minRepeats needs a repeat frame"),
        }
    }
}

/// Validates one raw frame: the last duration is the gap, the others alternate mark and space.
fn raw_frame(part: Part, durations: &[u32], frame: &mut Frame) -> Result<(), RawError> {
    let mut check = RawCheck::new(part);
    for &us in durations {
        if let Some(duration) = check.push(us)? {
            frame.append(&[duration]);
        }
    }
    frame.set_gap(check.finish()?);
    Ok(())
}

impl Frame {
    /// No durations, no gap: a placeholder, not a valid frame.
    pub(crate) const EMPTY: Self = Self { durations: Durations::new(), gap_us: 0 };

    /// Becomes another frame, in place. At most [`FRAME_MAX`] durations: the rest would be left out.
    fn copy_from(&mut self, durations: &[u16], gap_us: u32) {
        self.durations.clear();
        self.durations.extend(durations.iter().copied().take(FRAME_MAX));
        self.gap_us = gap_us;
    }

    /// Adds durations at the end. At most [`FRAME_MAX`] in all: the rest would be left out.
    pub(crate) fn append(&mut self, durations: &[u16]) {
        let room = FRAME_MAX - self.durations.len();
        self.durations.extend(durations.iter().copied().take(room));
    }

    pub(crate) fn set_gap(&mut self, gap_us: u32) {
        self.gap_us = gap_us;
    }
}

/// Validates a raw frame as its durations come (a JSON array being parsed): every value but the last
/// is a mark or a space, and the last is the gap, so each value is held back until the next one
/// arrives.
pub(crate) struct RawCheck {
    part: Part,
    /// Marks and spaces so far.
    len: usize,
    pending: Option<u32>,
}

impl RawCheck {
    pub fn new(part: Part) -> Self {
        Self { part, len: 0, pending: None }
    }

    /// Takes the next value, and returns the one before it: the next duration of the frame.
    pub fn push(&mut self, us: u32) -> Result<Option<u16>, RawError> {
        let Some(previous) = self.pending.replace(us) else { return Ok(None) };
        let (part, index) = (self.part, self.len);
        // The gap is the last of at most FRAME_MAX durations.
        if index + 1 >= FRAME_MAX {
            return Err(RawError::TooLong(part));
        }
        let (limit, too_long) = if index % 2 == 0 {
            (MARK_MAX_US, RawError::MarkTooLong { part, index })
        } else {
            (SPACE_MAX_US, RawError::SpaceTooLong { part, index })
        };
        let duration = match previous {
            0 => Err(RawError::ZeroDuration { part, index }),
            // The limits are below u16::MAX: the conversion cannot fail once they hold.
            us if us <= limit => u16::try_from(us).map_err(|_| too_long),
            _ => Err(too_long),
        }?;
        self.len += 1;
        Ok(Some(duration))
    }

    /// Returns the last value, the gap.
    pub fn finish(self) -> Result<u32, RawError> {
        let Self { part, len, pending } = self;
        match pending.filter(|_| len % 2 == 1) {
            None => Err(RawError::NotMarkSpacePairs(part)),
            Some(0) => Err(RawError::ZeroDuration { part, index: len }),
            Some(gap_us) => Ok(gap_us),
        }
    }
}

/// An encoder bug: the frame does not fit the limits of a [`Frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    TooLong,
    DurationTooLong,
    /// The frame's marks and spaces outlast the period it must fit in.
    PeriodTooShort,
    NoMark,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLong => "frame too long",
            Self::DurationTooLong => "duration over 16 bits",
            Self::PeriodTooShort => "frame longer than its period",
            Self::NoMark => "frame without a mark",
        })
    }
}

/// A frame built by an encoder, much shorter than a raw one may be. The fields are a [`Frame`]'s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EncodedFrame {
    durations: heapless::Vec<u16, ENCODED_FRAME_MAX>,
    gap_us: u32,
}

/// What an encoder builds: small enough for the stack, then copied into a [`Signal`].
#[derive(Clone, Debug)]
pub(crate) struct Encoded {
    pub carrier_hz: u32,
    pub intro: EncodedFrame,
    /// `None` for the protocols that repeat the whole frame: the intro again.
    pub repeat: Option<EncodedFrame>,
    pub min_repeats: u8,
}

impl Encoded {
    pub fn copy_into(&self, signal: &mut Signal) {
        signal.set(self.carrier_hz, self.min_repeats);
        let repeat = self.repeat.as_ref().unwrap_or(&self.intro);
        signal.intro.copy_from(&self.intro.durations, self.intro.gap_us);
        signal.repeat.copy_from(&repeat.durations, repeat.gap_us);
    }
}

/// Bit order of a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Order {
    Lsb,
    Msb,
}

/// How a bit is sent, in protocol units as in IRP: positive for a mark, negative for a space.
/// `<1,-1|1,-3>` is `BitSpec { zero: [1, -1], one: [1, -3] }`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BitSpec {
    pub zero: [i8; 2],
    pub one: [i8; 2],
}

/// Builds a frame from durations in protocol units.
///
/// Adjacent durations of the same kind merge (biphase codes give a space followed by a space),
/// a space before the first mark is dropped, and a trailing space becomes part of the gap.
/// The first error is kept and returned by `finish_*`, so encoders read as plain IRP.
pub(crate) struct FrameBuilder {
    unit_us: u32,
    durations: heapless::Vec<u16, ENCODED_FRAME_MAX>,
    /// Time from the first mark to the end of the last duration pushed.
    elapsed_us: u32,
    /// Where an IRP extent (`^108m`) is measured from.
    period_start_us: u32,
    error: Option<FrameError>,
}

impl FrameBuilder {
    pub fn new(unit_us: u32) -> Self {
        Self { unit_us, durations: heapless::Vec::new(), elapsed_us: 0, period_start_us: 0, error: None }
    }

    /// Pushes durations in units: positive for a mark, negative for a space.
    pub fn units(&mut self, units: &[i8]) -> &mut Self {
        for &u in units {
            self.push(u > 0, u32::from(u.unsigned_abs()) * self.unit_us);
        }
        self
    }

    /// Pushes the low `count` bits of `value`.
    pub fn bits(&mut self, spec: BitSpec, value: u32, count: u8, order: Order) -> &mut Self {
        for i in 0..count {
            let shift = match order {
                Order::Lsb => i,
                Order::Msb => count - 1 - i,
            };
            let units = if (value >> shift) & 1 == 1 { spec.one } else { spec.zero };
            self.units(&units);
        }
        self
    }

    /// Starts the period of an IRP extent here, for extents inside a repeated group (JVC).
    pub fn start_period(&mut self) -> &mut Self {
        self.period_start_us = self.elapsed_us;
        self
    }

    /// Ends the frame with a fixed silence after it, in units (`-173` in IRP).
    pub fn finish_gap(&mut self, units: u32) -> Result<EncodedFrame, FrameError> {
        let gap_us = units * self.unit_us;
        self.finish(|_, trailing_space| Ok(trailing_space + gap_us))
    }

    /// Ends the frame so that it lasts `period_us` from the start of its period (`^108m` in IRP).
    pub fn finish_period(&mut self, period_us: u32) -> Result<EncodedFrame, FrameError> {
        let start = self.period_start_us;
        self.finish(|end_of_last_mark, _| {
            period_us.checked_sub(end_of_last_mark - start).filter(|&gap| gap > 0).ok_or(FrameError::PeriodTooShort)
        })
    }

    fn push(&mut self, mark: bool, us: u32) {
        let last_is_mark = self.durations.len() % 2 == 1;
        if us == 0 || (!mark && self.durations.is_empty()) {
            return;
        }
        let result = if mark == last_is_mark {
            // Same kind as the last one: lengthen it.
            self.durations.last_mut().map_or(Err(FrameError::NoMark), |last| {
                u16::try_from(u32::from(*last) + us).map(|d| *last = d).map_err(|_| FrameError::DurationTooLong)
            })
        } else {
            u16::try_from(us)
                .map_err(|_| FrameError::DurationTooLong)
                .and_then(|d| self.durations.push(d).map_err(|_| FrameError::TooLong))
        };
        self.elapsed_us += us;
        if let Err(e) = result {
            self.error.get_or_insert(e);
        }
    }

    /// Drops a trailing space and computes the gap with `gap(end of the last mark, trailing space)`.
    fn finish(&mut self, gap: impl FnOnce(u32, u32) -> Result<u32, FrameError>) -> Result<EncodedFrame, FrameError> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let trailing_space =
            if self.durations.len().is_multiple_of(2) { self.durations.pop().map_or(0, u32::from) } else { 0 };
        if self.durations.is_empty() {
            return Err(FrameError::NoMark);
        }
        let gap_us = gap(self.elapsed_us - trailing_space, trailing_space)?;
        Ok(EncodedFrame { durations: core::mem::take(&mut self.durations), gap_us })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PULSE_DISTANCE: BitSpec = BitSpec { zero: [1, -1], one: [1, -3] };
    const BIPHASE: BitSpec = BitSpec { zero: [1, -1], one: [-1, 1] };

    fn frame(durations: &[u16], gap_us: u32) -> Frame {
        Frame { durations: Durations::from_slice(durations).unwrap(), gap_us }
    }

    fn encoded(durations: &[u16], gap_us: u32) -> EncodedFrame {
        EncodedFrame { durations: heapless::Vec::from_slice(durations).unwrap(), gap_us }
    }

    #[test]
    fn a_signal_keeps_nothing_of_the_one_before() {
        let mut signal = Signal::EMPTY;
        assert_eq!((signal.repeat(), signal.repeats_for(1_000_000)), (None, 0));
        let ditto = Encoded {
            carrier_hz: 38_400,
            intro: encoded(&[900, 450, 56], 4000),
            repeat: Some(encoded(&[900], 9600)),
            min_repeats: 2,
        };
        ditto.copy_into(&mut signal);
        assert_eq!((signal.intro(), signal.repeat()), (&frame(&[900, 450, 56], 4000), Some(&frame(&[900], 9600))));
        assert_eq!((signal.carrier_hz(), signal.min_repeats()), (38_400, 2));
        Encoded { repeat: None, ..ditto }.copy_into(&mut signal);
        assert_eq!(signal.repeat(), Some(signal.intro()));
        let (intro, _) = signal.start_raw(36_000, 0);
        intro.append(&[560]);
        intro.set_gap(1);
        assert_eq!(signal, Signal::from_raw(&Raw { carrier_hz: 36_000, ..raw(&[560, 1], None, 0) }).unwrap());
        assert_eq!(signal.repeat(), None);
    }

    #[test]
    fn builds_pulse_distance_bits() {
        let f =
            FrameBuilder::new(100).units(&[8, -4]).bits(PULSE_DISTANCE, 0b01, 2, Order::Lsb).units(&[1]).finish_gap(10);
        assert_eq!(f, Ok(encoded(&[800, 400, 100, 300, 100, 100, 100], 1000)));
    }

    #[test]
    fn merges_adjacent_durations_of_the_same_kind() {
        // msb 1, 0: space mark, mark space -> the marks merge, the trailing space joins the gap.
        let f = FrameBuilder::new(100).units(&[1]).bits(BIPHASE, 0b10, 2, Order::Msb).finish_period(1000);
        assert_eq!(f, Ok(encoded(&[100, 100, 200], 600)));
    }

    #[test]
    fn period_counts_from_the_first_mark_or_from_start_period() {
        let f = FrameBuilder::new(100).units(&[2, -1, 1]).finish_period(1000).unwrap();
        assert_eq!(f, encoded(&[200, 100, 100], 600));
        let f = FrameBuilder::new(100).units(&[2, -1]).start_period().units(&[1]).finish_period(1000).unwrap();
        assert_eq!(f, encoded(&[200, 100, 100], 900));
    }

    #[test]
    fn refuses_frames_that_break_the_limits() {
        assert_eq!(FrameBuilder::new(100).units(&[5, -5, 5]).finish_period(900), Err(FrameError::PeriodTooShort));
        assert_eq!(FrameBuilder::new(100).units(&[-5]).finish_gap(1), Err(FrameError::NoMark));
        assert_eq!(FrameBuilder::new(1000).units(&[60, 10]).finish_gap(1), Err(FrameError::DurationTooLong));
        let mut long = FrameBuilder::new(1);
        for _ in 0..=ENCODED_FRAME_MAX / 2 {
            long.units(&[1, -1]);
        }
        assert_eq!(long.finish_gap(1), Err(FrameError::TooLong));
    }

    fn raw<'a>(intro: &'a [u32], repeat: Option<&'a [u32]>, min_repeats: u8) -> Raw<'a> {
        Raw { carrier_hz: 38_000, intro, repeat, min_repeats }
    }

    #[test]
    fn accepts_a_raw_key() {
        let s = Signal::from_raw(&raw(&[9000, 4500, 560, 40_000], Some(&[9000, 2250, 560, 96_000]), 1)).unwrap();
        assert_eq!((s.carrier_hz(), s.duty_percent(), s.min_repeats()), (38_000, DUTY_DEFAULT_PERCENT, 1));
        assert_eq!(s.intro(), &frame(&[9000, 4500, 560], 40_000));
        assert_eq!(s.repeat(), Some(&frame(&[9000, 2250, 560], 96_000)));
        assert_eq!(Signal::from_raw(&raw(&[560, 70_000], None, 0)).unwrap().repeat(), None);
    }

    #[test]
    fn frames_become_rmt_pairs_ending_with_a_zero_space() {
        let f = frame(&[9000, 4500, 560, 560, 560], 40_000);
        assert_eq!(f.pulse_pairs().collect::<Vec<_>>(), [(9000, 4500), (560, 560), (560, 0)]);
        assert_eq!((f.marks_and_spaces_us(), f.length_us()), (15_180, 55_180));
        // The longest frame fills the RMT memory of the transmitter exactly: 256 entries.
        let longest = frame(&[560; FRAME_MAX - 1], 1);
        assert_eq!(longest.pulse_pairs().count(), FRAME_MAX / 2);
        assert_eq!(longest.pulse_pairs().last(), Some((560, 0)));
    }

    #[test]
    fn carrier_cycles_of_the_rmt_clock() {
        let carrier = |hz| Signal::from_raw(&Raw { carrier_hz: hz, ..raw(&[560, 560], None, 0) }).unwrap();
        // 80 MHz: 38 kHz is 2105 cycles (38 005 Hz), a third of them high.
        assert_eq!(carrier(38_000).carrier_cycles(80_000_000), (695, 1410));
        assert_eq!(carrier(38_400).carrier_cycles(80_000_000), (687, 1396));
        assert_eq!(carrier(56_000).carrier_cycles(80_000_000), (472, 957));
        assert_eq!(carrier(20_000).carrier_cycles(80_000_000), (1320, 2680));
        // A clock too slow for the carrier still gives one cycle each side.
        assert_eq!(carrier(100_000).carrier_cycles(100_000), (1, 1));
    }

    #[test]
    fn refuses_invalid_raw_keys() {
        use Part::*;
        let refused = |r: Raw<'_>| Signal::from_raw(&r).unwrap_err();
        let ok: &[u32] = &[560, 560];
        assert_eq!(refused(Raw { carrier_hz: 19_999, ..raw(ok, None, 0) }), RawError::Carrier(19_999));
        assert_eq!(refused(Raw { carrier_hz: 100_001, ..raw(ok, None, 0) }), RawError::Carrier(100_001));
        assert_eq!(refused(raw(&[], None, 0)), RawError::NotMarkSpacePairs(Intro));
        assert_eq!(refused(raw(&[560, 560, 560], None, 0)), RawError::NotMarkSpacePairs(Intro));
        assert_eq!(refused(raw(ok, Some(&[560]), 0)), RawError::NotMarkSpacePairs(Repeat));
        assert_eq!(refused(raw(&[560, 0, 560, 560], None, 0)), RawError::ZeroDuration { part: Intro, index: 1 });
        assert_eq!(refused(raw(ok, Some(&[560, 0]), 0)), RawError::ZeroDuration { part: Repeat, index: 1 });
        assert_eq!(refused(raw(&[20_001, 560], None, 0)), RawError::MarkTooLong { part: Intro, index: 0 });
        assert_eq!(refused(raw(&[560, 32_768, 560, 560], None, 0)), RawError::SpaceTooLong { part: Intro, index: 1 });
        assert_eq!(refused(raw(&[560; FRAME_MAX + 2], None, 0)), RawError::TooLong(Intro));
        assert_eq!(refused(raw(ok, None, 1)), RawError::MinRepeatsWithoutRepeat);
        // At the limits.
        assert!(Signal::from_raw(&raw(&[20_000, 32_767, 560, 1], None, 0)).is_ok());
        assert!(Signal::from_raw(&raw(&[560; FRAME_MAX], None, 0)).is_ok());
    }
}
