//! Encoders: [`Code`] → [`Signal`], one per protocol.
//!
//! Each encoder is written after the protocol's IRP (the notation of IrpTransmogrifier and the
//! JP1 databases), given in its doc comment: `{carrier,unit,order}<zero|one>(frame)`, durations in
//! units, positive for a mark and negative for a space, `^108m` a frame period of 108 ms counted
//! from its first mark, `-173` a fixed silence after it. A frame followed by `*` or `+` is repeated
//! whole while the key is held: it is both the intro and the repeat of the signal.

use crate::ir::code::{Code, Protocol};
use crate::ir::signal::{BitSpec, Encoded, EncodedFrame, FrameBuilder, FrameError, Order, Signal};

/// The toggle bit of RC5 and RC6: the caller flips it at every new key, and keeps it across the
/// repeats of a held key, so that the receiver can tell a held key from two presses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Toggle(bool);

impl Toggle {
    pub const fn new(set: bool) -> Self {
        Self(set)
    }

    pub fn is_set(self) -> bool {
        self.0
    }

    /// The toggle for the next key.
    #[must_use]
    pub fn flipped(self) -> Self {
        Self(!self.0)
    }

    fn bit(self) -> u32 {
        u32::from(self.0)
    }
}

/// Encodes a code; `toggle` only matters for protocols where [`Protocol::has_toggle`].
///
/// A [`Code`] is always within its protocol's ranges, so an error here is an encoder bug, not a
/// bad request: it is returned rather than panicking, so the board keeps running.
pub fn encode(code: &Code, toggle: Toggle) -> Result<Signal, FrameError> {
    let mut signal = Signal::EMPTY;
    encode_into(code, toggle, &mut signal)?;
    Ok(signal)
}

/// As [`encode`], into an existing signal, which is not small: the one left there if it fails is
/// the one before.
// Not inlined, so that the frames being built leave the stack with it.
#[inline(never)]
pub fn encode_into(code: &Code, toggle: Toggle, signal: &mut Signal) -> Result<(), FrameError> {
    encoded(code, toggle)?.copy_into(signal);
    Ok(())
}

fn encoded(code: &Code, toggle: Toggle) -> Result<Encoded, FrameError> {
    let (d, f) = (u32::from(code.device()), u32::from(code.function()));
    let s = u32::from(code.subdevice().unwrap_or(0));
    match code.protocol() {
        Protocol::Nec1 => nec(16, d, s, f, Ditto::Nec1),
        Protocol::Nec2 => nec(16, d, s, f, Ditto::None),
        Protocol::Necx1 => nec(8, d, s, f, Ditto::Necx1),
        Protocol::Necx2 => nec(8, d, s, f, Ditto::None),
        Protocol::Rc5 => rc5(d, f, toggle),
        Protocol::Rc6 => rc6(d, f, toggle),
        Protocol::Sony12 => sony(&[(f, 7), (d, 5)]),
        Protocol::Sony15 => sony(&[(f, 7), (d, 8)]),
        Protocol::Sony20 => sony(&[(f, 7), (d, 5), (s, 8)]),
        Protocol::Panasonic => panasonic(d, s, f),
        Protocol::Jvc => jvc(d, f),
        Protocol::Rca => rca(58_000, d, f),
        Protocol::Rca38 => rca(38_700, d, f),
    }
}

/// `<1,-1|1,-3>`: NEC, Kaseikyo, JVC.
const PULSE_DISTANCE: BitSpec = BitSpec { zero: [1, -1], one: [1, -3] };

/// A frame repeated whole while the key is held.
fn full_frame(carrier_hz: u32, intro: EncodedFrame, min_repeats: u8) -> Encoded {
    Encoded { carrier_hz, intro, repeat: None, min_repeats }
}

/// What a NEC frame is followed by while the key is held.
#[derive(Clone, Copy)]
enum Ditto {
    /// `(16,-4,1,^108m)*`
    Nec1,
    /// `(8,-8,D:1,1,^108m)*`
    Necx1,
    /// The full frame again.
    None,
}

/// The NEC family, `lead_in` 16 for NEC and 8 for NECx:
///
/// ```text
/// nec1   {38.4k,564}<1,-1|1,-3>(16,-8,D:8,S:8,F:8,~F:8,1,^108m,(16,-4,1,^108m)*)   [S=255-D]
/// nec2   {38.4k,564}<1,-1|1,-3>(16,-8,D:8,S:8,F:8,~F:8,1,^108m)*                   [S=255-D]
/// necx1  {38.4k,564}<1,-1|1,-3>(8,-8,D:8,S:8,F:8,~F:8,1,^108m,(8,-8,D:1,1,^108m)*) [S=D]
/// necx2  {38.4k,564}<1,-1|1,-3>(8,-8,D:8,S:8,F:8,~F:8,1,^108m)*                    [S=D]
/// ```
fn nec(lead_in: i8, d: u32, s: u32, f: u32, ditto: Ditto) -> Result<Encoded, FrameError> {
    const CARRIER_HZ: u32 = 38_400;
    const UNIT_US: u32 = 564;
    const PERIOD_US: u32 = 108_000;
    let frame = FrameBuilder::new(UNIT_US)
        .units(&[lead_in, -8])
        .bits(PULSE_DISTANCE, d, 8, Order::Lsb)
        .bits(PULSE_DISTANCE, s, 8, Order::Lsb)
        .bits(PULSE_DISTANCE, f, 8, Order::Lsb)
        .bits(PULSE_DISTANCE, !f, 8, Order::Lsb)
        .units(&[1])
        .finish_period(PERIOD_US)?;
    let repeat = match ditto {
        Ditto::Nec1 => FrameBuilder::new(UNIT_US).units(&[16, -4, 1]).finish_period(PERIOD_US)?,
        Ditto::Necx1 => FrameBuilder::new(UNIT_US)
            .units(&[8, -8])
            .bits(PULSE_DISTANCE, d, 1, Order::Lsb)
            .units(&[1])
            .finish_period(PERIOD_US)?,
        Ditto::None => return Ok(full_frame(CARRIER_HZ, frame, 0)),
    };
    Ok(Encoded { carrier_hz: CARRIER_HZ, intro: frame, repeat: Some(repeat), min_repeats: 0 })
}

/// Philips RC5, biphase, the start bit's leading space left out:
///
/// ```text
/// rc5  {36k,msb,889}<1,-1|-1,1>((1,~F:1:6,T:1,D:5,F:6,^114m)*,T=1-T)  [D:0..31,F:0..127]
/// ```
fn rc5(d: u32, f: u32, toggle: Toggle) -> Result<Encoded, FrameError> {
    const BIPHASE: BitSpec = BitSpec { zero: [1, -1], one: [-1, 1] };
    let frame = FrameBuilder::new(889)
        .units(&[1])
        .bits(BIPHASE, !f >> 6, 1, Order::Msb)
        .bits(BIPHASE, toggle.bit(), 1, Order::Msb)
        .bits(BIPHASE, d, 5, Order::Msb)
        .bits(BIPHASE, f, 6, Order::Msb)
        .finish_period(114_000)?;
    Ok(full_frame(36_000, frame, 0))
}

/// Philips RC6 mode 0, biphase, the toggle bit twice as long:
///
/// ```text
/// rc6  {36k,444,msb}<-1,1|1,-1>((6,-2,1:1,0:3,<-2,2|2,-2>(T:1),D:8,F:8,^107m)*,T=1-T)
/// ```
fn rc6(d: u32, f: u32, toggle: Toggle) -> Result<Encoded, FrameError> {
    const BIPHASE: BitSpec = BitSpec { zero: [-1, 1], one: [1, -1] };
    const TRAILER: BitSpec = BitSpec { zero: [-2, 2], one: [2, -2] };
    let frame = FrameBuilder::new(444)
        .units(&[6, -2])
        .bits(BIPHASE, 1, 1, Order::Msb)
        .bits(BIPHASE, 0, 3, Order::Msb)
        .bits(TRAILER, toggle.bit(), 1, Order::Msb)
        .bits(BIPHASE, d, 8, Order::Msb)
        .bits(BIPHASE, f, 8, Order::Msb)
        .finish_period(107_000)?;
    Ok(full_frame(36_000, frame, 0))
}

/// Sony SIRC, pulse width, three frames at least (`min_repeats = 2`): receivers ignore a single one.
///
/// ```text
/// sony12  {40k,600}<1,-1|2,-1>(4,-1,F:7,D:5,^45m)*      [D:0..31,F:0..127]
/// sony15  {40k,600}<1,-1|2,-1>(4,-1,F:7,D:8,^45m)*      [D:0..255,F:0..127]
/// sony20  {40k,600}<1,-1|2,-1>(4,-1,F:7,D:5,S:8,^45m)*  [D:0..31,S:0..255,F:0..127]
/// ```
fn sony(fields: &[(u32, u8)]) -> Result<Encoded, FrameError> {
    const PULSE_WIDTH: BitSpec = BitSpec { zero: [1, -1], one: [2, -1] };
    let mut frame = FrameBuilder::new(600);
    frame.units(&[4, -1]);
    for &(value, bits) in fields {
        frame.bits(PULSE_WIDTH, value, bits, Order::Lsb);
    }
    Ok(full_frame(40_000, frame.finish_period(45_000)?, 2))
}

/// Panasonic (Kaseikyo with the OEM bytes 2 and 32), an XOR check byte:
///
/// ```text
/// panasonic  {37k,432}<1,-1|1,-3>(8,-4,2:8,32:8,D:8,S:8,F:8,(D^S^F):8,1,-173)*
/// ```
fn panasonic(d: u32, s: u32, f: u32) -> Result<Encoded, FrameError> {
    let mut frame = FrameBuilder::new(432);
    frame.units(&[8, -4]);
    for byte in [2, 32, d, s, f, d ^ s ^ f] {
        frame.bits(PULSE_DISTANCE, byte, 8, Order::Lsb);
    }
    Ok(full_frame(37_000, frame.units(&[1]).finish_gap(173)?, 0))
}

/// JVC: the lead-in only before the first frame, the period counted from the data:
///
/// ```text
/// jvc  {38k,525}<1,-1|1,-3>(16,-8,(D:8,F:8,1,^59.08m)+)
/// ```
fn jvc(d: u32, f: u32) -> Result<Encoded, FrameError> {
    const UNIT_US: u32 = 525;
    const PERIOD_US: u32 = 59_080;
    let data = |frame: &mut FrameBuilder| {
        frame.start_period().bits(PULSE_DISTANCE, d, 8, Order::Lsb).bits(PULSE_DISTANCE, f, 8, Order::Lsb).units(&[1]);
    };
    let mut intro = FrameBuilder::new(UNIT_US);
    data(intro.units(&[16, -8]));
    let mut repeat = FrameBuilder::new(UNIT_US);
    data(&mut repeat);
    let (intro, repeat) = (intro.finish_period(PERIOD_US)?, repeat.finish_period(PERIOD_US)?);
    Ok(Encoded { carrier_hz: 38_000, intro, repeat: Some(repeat), min_repeats: 0 })
}

/// RCA at 58 kHz, and `rca38`, the same frame at 38.7 kHz (TCL televisions):
///
/// ```text
/// rca    {58k,460,msb}<1,-2|1,-4>(8,-8,D:4,F:8,~D:4,~F:8,1,-16)*    [D:0..15,F:0..255]
/// rca38  {38.7k,460,msb}<1,-2|1,-4>(8,-8,D:4,F:8,~D:4,~F:8,1,-16)*  [D:0..15,F:0..255]
/// ```
fn rca(carrier_hz: u32, d: u32, f: u32) -> Result<Encoded, FrameError> {
    const SPEC: BitSpec = BitSpec { zero: [1, -2], one: [1, -4] };
    let frame = FrameBuilder::new(460)
        .units(&[8, -8])
        .bits(SPEC, d, 4, Order::Msb)
        .bits(SPEC, f, 8, Order::Msb)
        .bits(SPEC, !d, 4, Order::Msb)
        .bits(SPEC, !f, 8, Order::Msb)
        .units(&[1])
        .finish_gap(16)?;
    Ok(full_frame(carrier_hz, frame, 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::signal::{Frame, MARK_MAX_US, SPACE_MAX_US};

    fn signal(text: &str, toggle: bool) -> Signal {
        let code: Code = text.parse().unwrap_or_else(|e| panic!("{text}: {e}"));
        encode(&code, Toggle::new(toggle)).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    /// A frame as one list, the gap last, like the raw key format.
    fn timeline(frame: &Frame) -> Vec<u32> {
        frame.durations().iter().map(|&d| u32::from(d)).chain([frame.gap_us()]).collect()
    }

    /// The spaces after the lead-in, read as bits: `one_us` is a one, anything else a zero.
    fn read_spaces(frame: &Frame, skip: usize, count: usize, one_us: u16) -> Vec<bool> {
        frame.durations().iter().skip(skip).skip(1).step_by(2).take(count).map(|&d| d == one_us).collect()
    }

    fn read_marks(frame: &Frame, skip: usize, count: usize, one_us: u16) -> Vec<bool> {
        frame.durations().iter().skip(skip).step_by(2).take(count).map(|&d| d == one_us).collect()
    }

    fn value(bits: &[bool], order: Order) -> u32 {
        let fold = |acc: u32, (i, &b): (usize, &bool)| match order {
            Order::Lsb => acc | (u32::from(b) << i),
            Order::Msb => (acc << 1) | u32::from(b),
        };
        bits.iter().enumerate().fold(0, fold)
    }

    /// The timings suitd sent to the lab's Arduino blasters, as the lab-director spec has them:
    /// `|`-separated, every duration divided by `divisor`.
    fn suitd(durations: &str, divisor: u32) -> Vec<u32> {
        durations.split('|').map(|d| d.parse::<u32>().unwrap() * divisor).collect()
    }

    #[test]
    fn necx2_matches_suitd_samsung_ok() {
        let bits = "11100000111000000001011011101001";
        let mut expected = String::from("4512|4512");
        for b in bits.chars() {
            expected.push_str(if b == '1' { "|564|1692" } else { "|564|564" });
        }
        expected.push_str("|564|46524");
        let s = signal("necx2:7.7:104", false);
        assert_eq!(timeline(s.intro()), suitd(&expected, 1));
        assert_eq!(s.repeat(), Some(s.intro()));
        assert_eq!((s.carrier_hz(), s.min_repeats()), (38_400, 0));
    }

    #[test]
    fn nec1_matches_suitd_hisense_ok() {
        let mut intro = String::from("4512|2256|");
        intro.push_str(&"282|282|".repeat(8));
        intro.push_str(&"282|846|".repeat(6));
        intro.push_str("282|282|282|846|282|846|282|282|282|846|282|282|282|846|282|282|");
        intro.push_str("282|282|282|282|282|282|282|846|282|282|282|846|282|282|282|846|282|846|282|846|");
        intro.push_str("282|20442");
        let s = signal("nec1:0.191:21", false);
        assert_eq!(timeline(s.intro()), suitd(&intro, 2));
        assert_eq!(timeline(s.repeat().unwrap()), suitd("4512|1128|282|48078", 2));
    }

    #[test]
    fn nec_frames_last_108_ms() {
        for text in ["nec1:4:8", "nec2:4:8", "necx1:7:104", "necx2:7:104"] {
            let s = signal(text, false);
            assert_eq!(s.intro().length_us(), 108_000, "{text}");
            assert_eq!(s.repeat().unwrap().length_us(), 108_000, "{text}");
        }
    }

    #[test]
    fn nec2_repeats_the_full_frame_and_necx1_sends_the_device_bit() {
        let s = signal("nec2:4:8", false);
        assert_eq!(s.repeat(), Some(s.intro()));
        assert_eq!(s.intro().durations()[..2], [9024, 4512]);
        // necx1:7 has D bit 0 set: the ditto carries a one.
        assert_eq!(timeline(signal("necx1:7:104", false).repeat().unwrap()), [4512, 4512, 564, 1692, 564, 96156]);
        assert_eq!(timeline(signal("necx1:6:104", false).repeat().unwrap()), [4512, 4512, 564, 564, 564, 97284]);
    }

    #[test]
    fn rc6_frames_toggle_and_last_107_ms() {
        // rc6:0:32, toggle 0, in units of 444 us, merged by hand from the IRP.
        let units: [u32; 41] = [
            6, 2, 1, 2, 1, 1, 1, 1, 1, 2, 2, // lead-in, start bit, mode 000, toggle 0
            1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // device 0
            1, 1, 1, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, // function 0010 0000
        ];
        let mut expected: Vec<u32> = units.iter().map(|u| u * 444).collect();
        expected.push(107_000 - 52 * 444);
        let s = signal("rc6:0:32", false);
        assert_eq!(timeline(s.intro()), expected);
        assert_eq!(s.repeat(), Some(s.intro()));
        assert_eq!(s.carrier_hz(), 36_000);
        let t1 = signal("rc6:0:32", true);
        assert_ne!(t1.intro(), s.intro());
        assert_eq!(t1.intro().length_us(), 107_000);
        assert_eq!(t1.intro().durations()[..2], [6 * 444, 2 * 444]);
    }

    #[test]
    fn rc5_matches_the_hand_encoded_frame() {
        // rc5:5:35, toggle 0: 1, field 1, T 0, D 00101, F 100011, merged by hand.
        let units: [u32; 21] = [1, 1, 2, 1, 1, 1, 1, 2, 2, 2, 1, 1, 2, 1, 1, 1, 1, 2, 1, 1, 1];
        let mut expected: Vec<u32> = units.iter().map(|u| u * 889).collect();
        expected.push(114_000 - 27 * 889);
        let s = signal("rc5:5:35", false);
        assert_eq!(timeline(s.intro()), expected);
        assert_eq!(s.carrier_hz(), 36_000);
        // Functions 64..127 clear the field bit: the frame starts with a longer mark.
        assert_eq!(signal("rc5:5:99", false).intro().durations()[0], 2 * 889);
        assert_ne!(signal("rc5:5:35", true).intro(), s.intro());
        assert_eq!(signal("rc5:5:35", true).intro().length_us(), 114_000);
    }

    #[test]
    fn sony_sends_three_45_ms_frames_lsb_first() {
        for (text, fields) in [
            ("sony12:1:51", &[(51, 7), (1, 5)][..]),
            ("sony15:151:37", &[(37, 7), (151, 8)][..]),
            ("sony20:26.200:99", &[(99, 7), (26, 5), (200, 8)][..]),
        ] {
            let s = signal(text, false);
            assert_eq!((s.carrier_hz(), s.min_repeats()), (40_000, 2), "{text}");
            assert_eq!(s.repeat(), Some(s.intro()));
            let frame = s.intro();
            assert_eq!(frame.length_us(), 45_000, "{text}");
            assert_eq!(frame.durations()[..2], [2400, 600]);
            let total: u8 = fields.iter().map(|&(_, bits)| bits).sum();
            let marks = read_marks(frame, 2, total.into(), 1200);
            assert_eq!(frame.durations().len(), 2 + 2 * usize::from(total) - 1, "{text}");
            let mut at = 0;
            for &(expected, bits) in fields {
                let bits = usize::from(bits);
                assert_eq!(value(&marks[at..at + bits], Order::Lsb), expected, "{text}");
                at += bits;
            }
        }
        // The exact frame of sony12:1:51 (Sony TV, channel up on many models).
        let expected = [
            2400, 600, 1200, 600, 1200, 600, 600, 600, 600, 600, 1200, 600, 1200, 600, 600, 600, 1200, 600, 600, 600,
            600, 600, 600, 600, 600, 25_200,
        ];
        assert_eq!(timeline(signal("sony12:1:51", false).intro()), expected);
    }

    #[test]
    fn panasonic_sends_oem_bytes_and_a_check_byte() {
        let s = signal("panasonic:128.0:73", false);
        assert_eq!((s.carrier_hz(), s.min_repeats()), (37_000, 0));
        let frame = s.intro();
        assert_eq!(frame.durations()[..2], [8 * 432, 4 * 432]);
        assert_eq!(frame.durations().len(), 2 + 2 * 48 + 1);
        assert_eq!(frame.gap_us(), 173 * 432);
        let bits = read_spaces(frame, 2, 48, 3 * 432);
        let bytes: Vec<u32> = bits.chunks(8).map(|b| value(b, Order::Lsb)).collect();
        assert_eq!(bytes, [2, 32, 128, 0, 73, 128 ^ 73]);
    }

    #[test]
    fn jvc_sends_the_lead_in_once() {
        let s = signal("jvc:3:23", false);
        assert_eq!(s.carrier_hz(), 38_000);
        let (intro, repeat) = (s.intro(), s.repeat().unwrap());
        assert_eq!(intro.durations()[..2], [16 * 525, 8 * 525]);
        assert_eq!(intro.durations()[2..], repeat.durations()[..]);
        assert_eq!(intro.length_us(), 24 * 525 + 59_080);
        assert_eq!(repeat.length_us(), 59_080);
        let bits = read_spaces(repeat, 0, 16, 3 * 525);
        assert_eq!((value(&bits[..8], Order::Lsb), value(&bits[8..], Order::Lsb)), (3, 23));
    }

    #[test]
    fn rca_sends_tcl_channel_up_like_suitd() {
        // suitd's "NEC4000" for TCL CH+: the 24 bits 0xF2D0D2 after the lead-in.
        for (text, carrier_hz) in [("rca:15:45", 58_000), ("rca38:15:45", 38_700)] {
            let s = signal(text, false);
            assert_eq!(s.carrier_hz(), carrier_hz);
            assert_eq!(s.repeat(), Some(s.intro()));
            let frame = s.intro();
            assert_eq!(frame.durations()[..2], [8 * 460, 8 * 460]);
            assert_eq!(value(&read_spaces(frame, 2, 24, 4 * 460), Order::Msb), 0xF2D0D2);
            assert_eq!(frame.durations().len(), 2 + 2 * 24 + 1);
            assert_eq!(frame.gap_us(), 16 * 460);
        }
    }

    #[test]
    fn every_protocol_encodes_every_field_value() {
        for p in Protocol::ALL {
            let sub = matches!(p, Protocol::Sony20 | Protocol::Panasonic).then_some(255);
            for (d, f) in [(0, 0), (1, 1), (15, 127), (15, 255), (31, 127), (255, 255)] {
                let Ok(code) = Code::new(p, d, sub, f) else { continue };
                for toggle in [false, true] {
                    let s = encode(&code, Toggle::new(toggle)).unwrap_or_else(|e| panic!("{code}: {e}"));
                    for frame in [Some(s.intro()), s.repeat()].into_iter().flatten() {
                        assert_eq!(frame.durations().len() % 2, 1, "{code}");
                        assert!(frame.durations().iter().all(|&d| d > 0) && frame.gap_us() > 0, "{code}");
                        // Within the limits raw keys are held to, so the RMT plays every frame as
                        // it is: marks up to 20 ms, spaces within one 15-bit RMT entry.
                        let (marks, spaces): (Vec<_>, Vec<_>) = frame.pulse_pairs().unzip();
                        assert!(marks.iter().all(|&m| u32::from(m) <= MARK_MAX_US), "{code}");
                        assert!(spaces.iter().all(|&s| u32::from(s) <= SPACE_MAX_US), "{code}");
                    }
                }
            }
        }
    }

    #[test]
    fn toggle_flips() {
        assert_eq!(Toggle::default().flipped(), Toggle::new(true));
        assert_eq!(Toggle::new(true).flipped(), Toggle::new(false));
    }
}
