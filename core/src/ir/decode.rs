//! Decoders: received frames → [`Code`], one per encoder.
//!
//! Each decoder first measures, on the frame itself, the protocol's unit and the receiver's mark
//! excess (marks come out longer and spaces shorter by about the same time). It starts from the
//! lead-in and the single-unit durations, then refines on every duration of up to four units.
//! The unit must be within ±25 % of the nominal one: measuring it takes out the clock error of the
//! remote. Lead-ins are then checked within ±25 % of their length (0.4 units at least), and every
//! other duration is rounded to a whole number of units, refused if it is more than 0.45 units off.
//! Biphase protocols (RC5, RC6) are decoded on the half-bit grid.
//!
//! Every step returns an `Option`, so a decoder reads as the frame's layout with `?` after each
//! field, and the first mismatch makes it give up. [`decode`] tries them all in turn.

use crate::ir::code::{Code, Protocol};
use crate::ir::encode::Toggle;
use crate::ir::signal::Order;

/// What the receiver saw of one key press: marks and spaces in microseconds, starting and ending
/// with a mark, without the silence after them.
#[derive(Clone, Copy, Debug)]
pub struct Received<'a> {
    /// The measured carrier, if known: it tells `rca` from `rca38`.
    pub carrier_hz: Option<u32>,
    /// The first frame.
    pub intro: &'a [u16],
    /// The first repeat frame, if the key was held: it tells `nec1` from `nec2`, `necx1` from `necx2`.
    pub repeat: Option<&'a [u16]>,
}

/// A decoded key press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub code: Code,
    /// The toggle bit, for protocols that have one.
    pub toggle: Option<Toggle>,
}

/// Tries every decoder on the frames; `None` if no protocol matches.
pub fn decode(received: &Received<'_>) -> Option<Decoded> {
    [nec, rc5, rc6, sony, panasonic, jvc, rca].into_iter().find_map(|decoder| decoder(received))
}

fn plain(code: Code) -> Decoded {
    Decoded { code, toggle: None }
}

/// Largest mark excess accepted from a receiver.
const EXCESS_MAX_US: u32 = 200;

/// The unit of a frame and the receiver's mark excess, measured on the frame.
///
/// A receiver lengthens every mark and shortens every space by about the same time (the TSOP
/// envelope lags more on the falling edge), so durations are modelled as `n * unit ± excess`:
/// the mean single-unit mark is `unit + excess`, the mean shortest space `k * unit - excess`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Grid {
    unit_us: u32,
    excess_us: i32,
}

/// What a decoder knows of its protocol's timing before reading a frame.
#[derive(Clone, Copy, Debug)]
struct Timing {
    unit_us: u32,
    /// The lead-in mark and space in units; 0 where it is not known in advance.
    lead: [u32; 2],
    /// The shortest space after the lead-in, in units.
    shortest_space: u32,
}

/// Sums for solving unit and excess on durations of known lengths in units: with `a`, `b` the sums
/// of the marks and spaces, `nm`, `ns` their units and `cm`, `cs` their counts,
/// `a = u nm + e cm` and `b = u ns - e cs`.
#[derive(Default)]
struct Samples {
    a: u64,
    b: u64,
    nm: u64,
    ns: u64,
    cm: u64,
    cs: u64,
}

impl Samples {
    fn add(&mut self, d: u16, mark: bool, n: u32) {
        let (sum, units, count) =
            if mark { (&mut self.a, &mut self.nm, &mut self.cm) } else { (&mut self.b, &mut self.ns, &mut self.cs) };
        *sum += u64::from(d);
        *units += u64::from(n);
        *count += 1;
    }

    /// Unit and excess; the excess is taken as zero when there are only marks or only spaces.
    fn solve(&self) -> Option<(u32, i32)> {
        let Self { a, b, nm, ns, cm, cs } = *self;
        let (unit, excess) = if cm > 0 && cs > 0 {
            let unit = (b * cm + a * cs) / (ns * cm + nm * cs);
            (unit, (i64::try_from(a).ok()? - i64::try_from(unit * nm).ok()?) / i64::try_from(cm).ok()?)
        } else {
            ((a + b).checked_div(nm + ns)?, 0)
        };
        Some((u32::try_from(unit).ok()?, i32::try_from(excess).ok()?))
    }
}

impl Grid {
    /// First pass on the lead-in, whose units are known, and on the durations short enough to be
    /// the protocol's shortest: marks below 1.5 nominal units, spaces below `shortest + 0.5`.
    /// Then further passes on every duration of one to four units, as the last estimate counts
    /// them: the long ones pin the unit down much better than the single-unit ones alone.
    fn measure(durations: &[u16], timing: Timing) -> Option<Self> {
        let Timing { unit_us: nominal, lead, shortest_space: k } = timing;
        let mut first = Samples::default();
        for (i, &d) in durations.iter().enumerate() {
            let mark = i % 2 == 0;
            let n = match lead.get(i) {
                Some(&n) if n > 0 => n,
                _ if mark && 2 * u32::from(d) < 3 * nominal => 1,
                _ if !mark && i >= 2 && 2 * u32::from(d) < (2 * k + 1) * nominal => k,
                _ => continue,
            };
            first.add(d, mark, n);
        }
        let (unit_us, excess_us) = first.solve()?;
        let mut grid = Self::checked(unit_us, excess_us, nominal)?;
        // A few rounds: a first estimate off by chance can round a duration to the wrong count of
        // units, which the next round, on a better estimate, counts right.
        for _ in 0..4 {
            let mut all = Samples::default();
            for (i, &d) in durations.iter().enumerate() {
                let mark = i % 2 == 0;
                if let Some(n) = grid.units(d, mark).filter(|&n| n <= 4) {
                    all.add(d, mark, n);
                }
            }
            let (unit_us, excess_us) = all.solve()?;
            let next = Self::checked(unit_us, excess_us, nominal)?;
            if next == grid {
                break;
            }
            grid = next;
        }
        Some(grid)
    }

    fn checked(unit_us: u32, excess_us: i32, nominal_us: u32) -> Option<Self> {
        let plausible = 4 * unit_us >= 3 * nominal_us && 4 * unit_us <= 5 * nominal_us;
        // A receiver's excess is a fraction of the unit, at most about 160 us (TSOP38238 datasheet).
        let excess = excess_us.unsigned_abs();
        (plausible && excess <= EXCESS_MAX_US && 5 * excess < 2 * unit_us).then_some(Self { unit_us, excess_us })
    }

    /// `d` with the receiver's excess taken off.
    fn corrected(self, d: u16, mark: bool) -> u32 {
        let excess = if mark { self.excess_us } else { -self.excess_us };
        u32::try_from(i32::from(d) - excess).unwrap_or(0)
    }

    /// Whether `d` is `n` units, within ±25 % or 0.4 units, whichever is wider: for lead-ins.
    fn is(self, d: u16, mark: bool, n: u32) -> bool {
        let tolerance = (n * self.unit_us / 4).max(2 * self.unit_us / 5);
        self.corrected(d, mark).abs_diff(n * self.unit_us) <= tolerance
    }

    /// `d` rounded to whole units, if it is within 0.45 units of one.
    fn units(self, d: u16, mark: bool) -> Option<u32> {
        let d = self.corrected(d, mark);
        let n = (2 * d + self.unit_us) / (2 * self.unit_us);
        (n > 0 && 20 * d.abs_diff(n * self.unit_us) <= 9 * self.unit_us).then_some(n)
    }
}

/// Reads a frame from the front: lead-ins, bits, and the end.
struct Reader<'a> {
    grid: Grid,
    rest: &'a [u16],
    /// Whether the next duration is a mark: frames start with one and alternate.
    mark: bool,
}

impl<'a> Reader<'a> {
    fn new(durations: &'a [u16], timing: Timing) -> Option<Self> {
        Some(Self::on_grid(Grid::measure(durations, timing)?, durations))
    }

    /// With a grid measured on another frame of the same key press.
    fn on_grid(grid: Grid, durations: &'a [u16]) -> Self {
        Self { grid, rest: durations, mark: true }
    }

    /// The next duration, and whether it is a mark.
    fn next(&mut self) -> Option<(u16, bool)> {
        let (&d, rest) = self.rest.split_first()?;
        self.rest = rest;
        self.mark = !self.mark;
        Some((d, !self.mark))
    }

    /// Whether the next duration is a mark of `n` units within ±25 %, without taking it.
    fn starts_with(&self, n: u32) -> bool {
        self.rest.first().is_some_and(|&d| self.mark && self.grid.is(d, true, n))
    }

    /// A lead-in mark and space of these lengths, within ±25 % (0.4 units at least).
    fn lead(&mut self, mark: u32, space: u32) -> Option<()> {
        let ((m, true), (s, false)) = (self.next()?, self.next()?) else { return None };
        (self.grid.is(m, true, mark) && self.grid.is(s, false, space)).then_some(())
    }

    /// The next duration, in whole units.
    fn units(&mut self) -> Option<u32> {
        self.next().and_then(|(d, mark)| self.grid.units(d, mark))
    }

    /// The next duration, which must be `n` units.
    fn exactly(&mut self, n: u32) -> Option<()> {
        (self.units()? == n).then_some(())
    }

    /// Pulse-distance bits: a one-unit mark, then a space of `zero` or `one` units.
    fn pulse_distance(&mut self, zero: u32, one: u32, count: u8, order: Order) -> Option<u32> {
        let mut bits = [false; 64];
        for bit in &mut bits[..usize::from(count)] {
            self.exactly(1)?;
            let space = self.units()?;
            *bit = match space {
                s if s == zero => false,
                s if s == one => true,
                _ => return None,
            };
        }
        Some(value(&bits[..usize::from(count)], order))
    }

    /// Expands the rest of the frame into half-bit levels (`true` for a mark), the frame's trailing
    /// space, which is part of the gap, padded back. The rest must start with a mark.
    fn levels<const N: usize>(&mut self) -> Option<[bool; N]> {
        let mut levels = [false; N];
        let mut at = 0;
        while let Some((d, mark)) = self.next() {
            // Biphase durations are one to three half-bits (a double toggle next to a single one).
            let end = at + usize::try_from(self.grid.units(d, mark)?).ok().filter(|&n| n <= 3)?;
            levels.get_mut(at..end)?.fill(mark);
            at = end;
        }
        Some(levels)
    }

    /// Nothing left: the frame had exactly the expected fields.
    fn end(&self) -> Option<()> {
        self.rest.is_empty().then_some(())
    }
}

fn value(bits: &[bool], order: Order) -> u32 {
    let fold = |acc: u32, (i, &b): (usize, &bool)| match order {
        Order::Lsb => acc | (u32::from(b) << i),
        Order::Msb => (acc << 1) | u32::from(b),
    };
    bits.iter().enumerate().fold(0, fold)
}

/// Reads biphase bits from half-bit levels: each bit is two halves, `one` for a one and its
/// opposite for a zero.
fn biphase(halves: &[bool], one: [bool; 2]) -> Option<u32> {
    let mut bits = [false; 16];
    for (bit, &pair) in bits.iter_mut().zip(halves.as_chunks::<2>().0) {
        *bit = match pair {
            p if p == one => true,
            p if p == [!one[0], !one[1]] => false,
            _ => return None,
        };
    }
    Some(value(&bits[..halves.len() / 2], Order::Msb))
}

// The lead-in mark of NEC (16) and NECx (8) is what tells them apart: not known in advance.
const NEC: Timing = Timing { unit_us: 564, lead: [0, 8], shortest_space: 1 };
const RC5: Timing = Timing { unit_us: 889, lead: [0, 0], shortest_space: 1 };
const RC6: Timing = Timing { unit_us: 444, lead: [6, 2], shortest_space: 1 };
const SONY: Timing = Timing { unit_us: 600, lead: [4, 1], shortest_space: 1 };
const PANASONIC: Timing = Timing { unit_us: 432, lead: [8, 4], shortest_space: 1 };
const JVC: Timing = Timing { unit_us: 525, lead: [16, 8], shortest_space: 1 };
const RCA: Timing = Timing { unit_us: 460, lead: [8, 8], shortest_space: 2 };

/// `16,-8` or `8,-8`, 32 bits, a stop mark: the NEC frame. Returns the lead-in mark, the fields
/// and the grid measured on the frame.
fn nec_frame(durations: &[u16]) -> Option<(u32, [u32; 3], Grid)> {
    let mut r = Reader::new(durations, NEC)?;
    let lead = [16, 8].into_iter().find(|&mark| r.starts_with(mark))?;
    r.lead(lead, 8)?;
    let bits = r.pulse_distance(1, 3, 32, Order::Lsb)?;
    r.exactly(1)?;
    r.end()?;
    let [d, s, f, not_f] = bits.to_le_bytes().map(u32::from);
    (f ^ not_f == 0xff).then_some((lead, [d, s, f], r.grid))
}

/// `nec1`, `nec2`, `necx1`, `necx2`: the lead-in tells NEC from NECx, the repeat frame tells the
/// ditto variants from the full-frame ones. Without a repeat: `nec1` and `necx2`, the common ones.
fn nec(received: &Received<'_>) -> Option<Decoded> {
    let (lead, [d, s, f], grid) = nec_frame(received.intro)?;
    let full_frame = received.repeat.and_then(nec_frame).is_some_and(|(l, fields, _)| (l, fields) == (lead, [d, s, f]));
    let protocol = match (lead, full_frame) {
        (16, true) => Protocol::Nec2,
        (16, false) => Protocol::Nec1,
        (_, true) => Protocol::Necx2,
        _ if received.repeat.and_then(|frame| necx1_ditto(Reader::on_grid(grid, frame), d)).is_some() => {
            Protocol::Necx1
        }
        _ => Protocol::Necx2,
    };
    Code::new(protocol, d, Some(s), f).ok().map(plain)
}

/// The NECx1 ditto, `8,-8,D:1,1`, carrying the low bit of the device. Too short to measure the
/// unit on: it is read on the grid of the intro.
fn necx1_ditto(mut r: Reader<'_>, d: u32) -> Option<()> {
    r.lead(8, 8)?;
    (r.pulse_distance(1, 3, 1, Order::Lsb)? == d & 1).then_some(())?;
    r.exactly(1)?;
    r.end()
}

/// `rc5 {36k,msb,889}<1,-1|-1,1>(1,~F:1:6,T:1,D:5,F:6,^114m)`: 27 half-bits from the first mark.
fn rc5(received: &Received<'_>) -> Option<Decoded> {
    let levels: [bool; 27] = Reader::new(received.intro, RC5)?.levels()?;
    let one = [false, true];
    let (start, bits) = levels.split_first()?;
    let [field, toggle] = [biphase(&bits[..2], one)?, biphase(&bits[2..4], one)?];
    let (d, f) = (biphase(&bits[4..14], one)?, biphase(&bits[14..], one)?);
    let f = f | (u32::from(field == 0) << 6);
    let code = Code::new(Protocol::Rc5, d, None, f).ok().filter(|_| *start)?;
    Some(Decoded { code, toggle: Some(Toggle::new(toggle == 1)) })
}

/// `rc6 {36k,444,msb}<-1,1|1,-1>(6,-2,1:1,0:3,<-2,2|2,-2>(T:1),D:8,F:8,^107m)`: after the lead-in,
/// 44 half-bits: start bit, mode, the double-length toggle, device, function.
fn rc6(received: &Received<'_>) -> Option<Decoded> {
    let mut r = Reader::new(received.intro, RC6)?;
    r.lead(6, 2)?;
    let levels: [bool; 44] = r.levels()?;
    let one = [true, false];
    let header = (biphase(&levels[..2], one)?, biphase(&levels[2..8], one)?);
    let toggle = match levels[8..12] {
        [true, true, false, false] => true,
        [false, false, true, true] => false,
        _ => return None,
    };
    let (d, f) = (biphase(&levels[12..28], one)?, biphase(&levels[28..], one)?);
    let code = Code::new(Protocol::Rc6, d, None, f).ok().filter(|_| header == (1, 0))?;
    Some(Decoded { code, toggle: Some(Toggle::new(toggle)) })
}

/// `sony12`, `sony15`, `sony20`, told apart by their bit count:
/// `{40k,600}<1,-1|2,-1>(4,-1,F:7,D:5|8,[S:8],^45m)`. The last bit's space is part of the gap.
fn sony(received: &Received<'_>) -> Option<Decoded> {
    let mut r = Reader::new(received.intro, SONY)?;
    r.lead(4, 1)?;
    let (mut bits, mut count) = (0u32, 0u8);
    while count < 20 {
        let mark = r.units()?;
        bits |= match mark {
            1 => 0,
            2 => 1 << count,
            _ => return None,
        };
        count += 1;
        if r.end().is_some() {
            break;
        }
        r.exactly(1)?;
    }
    r.end()?;
    let f = bits & 0x7f;
    let (protocol, d, s) = match count {
        12 => (Protocol::Sony12, bits >> 7, None),
        15 => (Protocol::Sony15, bits >> 7, None),
        20 => (Protocol::Sony20, (bits >> 7) & 0x1f, Some(bits >> 12)),
        _ => return None,
    };
    Code::new(protocol, d, s, f).ok().map(plain)
}

/// `panasonic {37k,432}<1,-1|1,-3>(8,-4,2:8,32:8,D:8,S:8,F:8,(D^S^F):8,1,-173)`.
fn panasonic(received: &Received<'_>) -> Option<Decoded> {
    let mut r = Reader::new(received.intro, PANASONIC)?;
    r.lead(8, 4)?;
    let mut bytes = [0; 6];
    for byte in &mut bytes {
        *byte = r.pulse_distance(1, 3, 8, Order::Lsb)?;
    }
    r.exactly(1)?;
    r.end()?;
    let [oem1, oem2, d, s, f, check] = bytes;
    let code = Code::new(Protocol::Panasonic, d, Some(s), f).ok();
    code.filter(|_| (oem1, oem2) == (2, 32) && check == d ^ s ^ f).map(plain)
}

/// `jvc {38k,525}<1,-1|1,-3>(16,-8,(D:8,F:8,1,^59.08m)+)`: the intro carries the lead-in.
fn jvc(received: &Received<'_>) -> Option<Decoded> {
    let mut r = Reader::new(received.intro, JVC)?;
    r.lead(16, 8)?;
    let (d, f) = (r.pulse_distance(1, 3, 8, Order::Lsb)?, r.pulse_distance(1, 3, 8, Order::Lsb)?);
    r.exactly(1)?;
    r.end()?;
    Code::new(Protocol::Jvc, d, None, f).ok().map(plain)
}

/// `rca {58k,460,msb}<1,-2|1,-4>(8,-8,D:4,F:8,~D:4,~F:8,1,-16)`; below 45 kHz it is `rca38`
/// (38.7 kHz), and without a carrier measurement `rca`. The threshold is below the middle because
/// a carrier measured over the receiver's marks only errs low (see `capture::Press::carrier_hz`):
/// 58 kHz still reads above 45 kHz with 150 µs of uncorrected mark excess.
fn rca(received: &Received<'_>) -> Option<Decoded> {
    let mut r = Reader::new(received.intro, RCA)?;
    r.lead(8, 8)?;
    let (d, f) = (r.pulse_distance(2, 4, 4, Order::Msb)?, r.pulse_distance(2, 4, 8, Order::Msb)?);
    let (not_d, not_f) = (r.pulse_distance(2, 4, 4, Order::Msb)?, r.pulse_distance(2, 4, 8, Order::Msb)?);
    r.exactly(1)?;
    r.end()?;
    let protocol = match received.carrier_hz {
        Some(hz) if hz < 45_000 => Protocol::Rca38,
        _ => Protocol::Rca,
    };
    let code = Code::new(protocol, d, None, f).ok();
    code.filter(|_| d ^ not_d == 0xf && f ^ not_f == 0xff).map(plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::encode::encode;
    use crate::ir::signal::{Frame, Signal};

    fn code(text: &str) -> Code {
        text.parse().unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    fn signal(code: &Code, toggle: Toggle) -> Signal {
        encode(code, toggle).unwrap_or_else(|e| panic!("{code}: {e}"))
    }

    fn received(s: &Signal) -> Received<'_> {
        Received {
            carrier_hz: Some(s.carrier_hz()),
            intro: s.intro().durations(),
            repeat: s.repeat().map(Frame::durations),
        }
    }

    fn expected(code: Code, toggle: Toggle) -> Option<Decoded> {
        Some(Decoded { code, toggle: code.protocol().has_toggle().then_some(toggle) })
    }

    /// Field values spread over every protocol's ranges, edges included.
    fn codes() -> Vec<Code> {
        let values = [0, 1, 2, 5, 15, 31, 64, 85, 127, 128, 170, 254, 255];
        let mut codes = Vec::new();
        for p in Protocol::ALL {
            for (i, &d) in values.iter().enumerate() {
                for &f in &values {
                    let sub = match p {
                        Protocol::Sony20 | Protocol::Panasonic => Some(values[(i + 3) % values.len()]),
                        // Also a subdevice other than the default, which the decoder must keep.
                        Protocol::Nec1 | Protocol::Nec2 | Protocol::Necx1 | Protocol::Necx2 if f == 1 => Some(7),
                        _ => None,
                    };
                    codes.extend(Code::new(p, d, sub, f));
                }
            }
        }
        codes
    }

    #[test]
    fn decodes_what_it_encodes() {
        for c in codes() {
            for toggle in [Toggle::new(false), Toggle::new(true)] {
                assert_eq!(decode(&received(&signal(&c, toggle))), expected(c, toggle), "{c}");
            }
        }
    }

    #[test]
    fn the_repeat_frame_tells_the_nec_variants_apart() {
        for text in ["nec1:4:8", "nec2:4:8", "necx1:7:104", "necx1:6:104", "necx2:7:104"] {
            let s = signal(&code(text), Toggle::default());
            assert_eq!(decode(&received(&s)).map(|d| d.code), Some(code(text)), "{text}");
        }
        // A short press shows no repeat: the common variant is assumed.
        for (text, assumed) in [("nec2:4:8", "nec1:4:8"), ("necx1:7:104", "necx2:7:104")] {
            let s = signal(&code(text), Toggle::default());
            let short = Received { repeat: None, ..received(&s) };
            assert_eq!(decode(&short).map(|d| d.code), Some(code(assumed)), "{text}");
        }
    }

    #[test]
    fn the_carrier_tells_rca_from_rca38() {
        let s = signal(&code("rca:15:45"), Toggle::default());
        for (carrier_hz, text) in [(Some(46_000), "rca:15:45"), (Some(38_900), "rca38:15:45"), (None, "rca:15:45")] {
            assert_eq!(decode(&Received { carrier_hz, ..received(&s) }).map(|d| d.code), Some(code(text)));
        }
    }

    /// Deterministic pseudo-random numbers for the jitter tests (xorshift32).
    struct Rng(u32);

    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0
        }

        /// Uniform in -limit..=limit.
        fn within(&mut self, limit: i64) -> i64 {
            i64::from(self.next() % (2 * limit as u32 + 1)) - limit
        }
    }

    fn nominal_unit_us(p: Protocol) -> i64 {
        match p {
            Protocol::Nec1 | Protocol::Nec2 | Protocol::Necx1 | Protocol::Necx2 => 564,
            Protocol::Rc5 => 889,
            Protocol::Rc6 => 444,
            Protocol::Sony12 | Protocol::Sony15 | Protocol::Sony20 => 600,
            Protocol::Panasonic => 432,
            Protocol::Jvc => 525,
            Protocol::Rca | Protocol::Rca38 => 460,
        }
    }

    /// Scales a frame by `skew_permille` (a remote's clock error), then moves every duration by
    /// up to `jitter_percent` of the protocol's unit (timing noise), and marks by `stretch_us` more
    /// at the expense of the following space (the receiver's envelope).
    fn distort(
        frame: &[u16],
        unit_us: i64,
        skew_permille: i64,
        jitter_percent: i64,
        stretch_us: i64,
        rng: &mut Rng,
    ) -> Vec<u16> {
        let jitter = unit_us * jitter_percent / 100;
        let shape = |(i, &d): (usize, &u16)| {
            let d = i64::from(d) * skew_permille / 1000 + rng.within(jitter);
            let d = if i % 2 == 0 { d + stretch_us } else { d - stretch_us };
            u16::try_from(d).unwrap()
        };
        frame.iter().enumerate().map(shape).collect()
    }

    #[test]
    fn decodes_through_clock_error_and_timing_noise() {
        let mut rng = Rng(0x2545_f491);
        // (clock skew in permille, jitter in % of a unit, mark stretch in us)
        let cases = [
            (900, 10, 0),
            (950, 20, 0),
            (1000, 20, 0),
            (1050, 20, 0),
            (1100, 10, 0),
            (1000, 5, 120),
            (950, 10, 80),
            (1050, 10, -80),
        ];
        for c in codes() {
            let unit = nominal_unit_us(c.protocol());
            for (skew, jitter, stretch) in cases {
                for toggle in [Toggle::new(false), Toggle::new(true)] {
                    let s = signal(&c, toggle);
                    let intro = distort(s.intro().durations(), unit, skew, jitter, stretch, &mut rng);
                    let repeat = s.repeat().map(|f| distort(f.durations(), unit, skew, jitter, stretch, &mut rng));
                    let r = Received { carrier_hz: Some(s.carrier_hz()), intro: &intro, repeat: repeat.as_deref() };
                    assert_eq!(decode(&r), expected(c, toggle), "{c} skew {skew} stretch {stretch}");
                }
            }
        }
    }

    #[test]
    fn refuses_what_no_protocol_explains() {
        let frame = |text: &str| signal(&code(text), Toggle::default());
        let refused = |intro: &[u16]| decode(&Received { carrier_hz: None, intro, repeat: None });
        assert_eq!(refused(&[]), None);
        assert_eq!(refused(&[9000]), None);
        assert_eq!(refused(&[500, 500, 500, 2000, 500]), None);
        // A NEC frame whose function check byte is wrong.
        let mut nec = frame("nec1:4:8").intro().durations().to_vec();
        let last_bit_space = nec.len() - 2;
        nec[last_bit_space] = if nec[last_bit_space] == 564 { 1692 } else { 564 };
        assert_eq!(refused(&nec), None);
        // A Panasonic frame whose check byte is wrong: flip the first device bit.
        let mut pana = frame("panasonic:128.0:73").intro().durations().to_vec();
        pana[2 + 2 * 16 + 1] = if pana[2 + 2 * 16 + 1] == 432 { 1296 } else { 432 };
        assert_eq!(refused(&pana), None);
        // Frames cut short, or with a mark too many.
        for text in ["nec1:4:8", "rc5:5:35", "rc6:0:32", "sony12:1:51", "jvc:3:23", "rca:15:45"] {
            let full = frame(text).intro().durations().to_vec();
            assert_eq!(refused(&full[..full.len() - 2]), None, "{text} cut");
            let mut longer = full.clone();
            longer.extend([full[full.len() - 2], full[full.len() - 1]]);
            assert_eq!(refused(&longer), None, "{text} longer");
        }
    }

    #[test]
    fn grid_rounding() {
        let g = Grid { unit_us: 500, excess_us: 0 };
        let units = [500, 675, 1000, 1170, 1250, 1300, 100].map(|d| g.units(d, true));
        assert_eq!(units, [Some(1), Some(1), Some(2), Some(2), None, Some(3), None]);
        assert!(g.is(8000, true, 16) && g.is(10_000, true, 16) && !g.is(10_100, true, 16) && !g.is(4000, true, 16));
    }

    #[test]
    fn grid_takes_off_the_mark_excess() {
        // NEC with marks 120 us long and spaces 120 us short.
        let g = Grid::measure(&[9144, 4392, 684, 444, 684, 1572, 684], NEC).unwrap();
        assert_eq!((g.unit_us, g.excess_us), (564, 120));
        assert_eq!([g.units(684, true), g.units(444, false), g.units(1572, false)], [Some(1), Some(1), Some(3)]);
        // The second pass also measures on the three-unit space.
        assert_eq!(
            Grid::measure(&[9000, 4500, 600, 1700, 620], NEC).map(|g| (g.unit_us, g.excess_us)),
            Some((577, 33))
        );
        assert!(Grid::measure(&[9000, 4500, 9000], NEC).is_none());
    }
}
