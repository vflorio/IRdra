//! The bench loopback check: with a channel's LED at the board's own receivers, every protocol
//! sent must come back as the code that was sent, repeated as often, on the same carrier.
//!
//! The console's `loopback` sends [`codes`] one by one and compares what the learner saw with
//! [`check`]; `tools/loopback.py` does the same from a host, with more codes and the timings.

use core::fmt;

use crate::ir::capture::Report;
use crate::ir::code::Code;
use crate::ir::encode::{Toggle, encode};

/// One code per protocol, with both values of most bits. `rca` is missing: the TSOP38238 does not
/// follow its 58 kHz carrier, and `rca38` is the same frame.
const CODES: [&str; 12] = [
    "nec1:4:8",
    "nec2:4:8",
    "necx1:7:104",
    "necx2:7:104",
    "rc5:5:35",
    "rc6:0:32",
    "sony12:1:51",
    "sony15:84:21",
    "sony20:26.73:10",
    "panasonic:128.0:61",
    "jvc:3:23",
    "rca38:15:42",
];

/// How long each key is held: enough for every protocol to repeat, which is what tells `nec1` from
/// `nec2` and `necx1` from `necx2`, and short enough for the receiver, which loses a press of
/// `sony20` or `rca38` after about half a second.
pub const HOLD_MS: u32 = 300;

/// The carrier measured may differ from the one sent by 1/25, 4 %: the receiver lengthens the
/// marks, so the measure is 1 to 3 % low.
const CARRIER_DIVISOR: u32 = 25;

/// The codes to send.
pub fn codes() -> impl Iterator<Item = Code> {
    CODES.iter().filter_map(|code| code.parse().ok())
}

/// What the learner saw of a key press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    pub code: Option<Code>,
    pub carrier_hz: Option<u32>,
    pub repeats: u16,
    pub during_tx: bool,
}

impl From<&Report<'_>> for Seen {
    fn from(report: &Report<'_>) -> Self {
        Self {
            code: report.decoded.map(|d| d.code),
            carrier_hz: report.carrier_hz,
            repeats: report.press.repeats(),
            during_tx: report.during_tx,
        }
    }
}

/// How what came back differs from what was sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mismatch {
    NothingSeen,
    /// The press seen was not the board's own: a remote was used during the check.
    NotOurs,
    NotDecoded,
    Code(Code),
    Repeats {
        sent: u32,
        seen: u16,
    },
    CarrierNotMeasured,
    Carrier {
        sent_hz: u32,
        seen_hz: u32,
    },
    /// The code could not be encoded: an encoder bug.
    NotSent,
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NothingSeen => f.write_str("nothing received: is the LED at the receivers?"),
            Self::NotOurs => f.write_str("received a key press the board did not send"),
            Self::NotDecoded => f.write_str("received, but not decoded"),
            Self::Code(code) => write!(f, "received as {code}"),
            Self::Repeats { sent, seen } => write!(f, "sent {sent} repeats, received {seen}"),
            Self::CarrierNotMeasured => f.write_str("carrier not measured"),
            Self::Carrier { sent_hz, seen_hz } => write!(f, "sent at {sent_hz} Hz, received at {seen_hz} Hz"),
            Self::NotSent => f.write_str("not encoded"),
        }
    }
}

/// Compares `code`, sent held for `hold_ms`, with what came back.
pub fn check(code: Code, hold_ms: u32, seen: Option<Seen>) -> Result<Seen, Mismatch> {
    let seen = seen.ok_or(Mismatch::NothingSeen)?;
    if !seen.during_tx {
        return Err(Mismatch::NotOurs);
    }
    match seen.code {
        None => return Err(Mismatch::NotDecoded),
        Some(other) if other != code => return Err(Mismatch::Code(other)),
        Some(_) => {}
    }
    let (sent_hz, sent) = expected(code, hold_ms).ok_or(Mismatch::NotSent)?;
    if u32::from(seen.repeats) != sent {
        return Err(Mismatch::Repeats { sent, seen: seen.repeats });
    }
    let seen_hz = seen.carrier_hz.ok_or(Mismatch::CarrierNotMeasured)?;
    if seen_hz.abs_diff(sent_hz) > sent_hz / CARRIER_DIVISOR {
        return Err(Mismatch::Carrier { sent_hz, seen_hz });
    }
    Ok(seen)
}

/// The carrier and the number of repeats `code` is sent with. Not inlined: the signal it builds
/// is about 2 KiB, which the caller's frame should not carry.
#[inline(never)]
fn expected(code: Code, hold_ms: u32) -> Option<(u32, u32)> {
    let signal = encode(&code, Toggle::default()).ok()?;
    Some((signal.carrier_hz(), signal.repeats_for(hold_ms.saturating_mul(1000))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Protocol;
    use crate::ir::capture::{Burst, Grouper};

    /// What the learner would see of `code` held for `hold_ms`, through perfect receivers.
    fn loop_back(code: Code, hold_ms: u32) -> Seen {
        let signal = encode(&code, Toggle::default()).unwrap();
        let mut grouper = Grouper::new();
        let mut at = 0;
        let repeats = signal.repeats_for(hold_ms * 1000) as usize;
        for frame in [signal.intro()].into_iter().chain(signal.repeat().into_iter().cycle().take(repeats)) {
            let marks: u64 = frame.durations().iter().step_by(2).map(|&d| u64::from(d)).sum();
            let pulses = u32::try_from(marks * u64::from(signal.carrier_hz()) / 1_000_000).unwrap();
            let burst = Burst { start_us: at, durations: frame.durations(), carrier_pulses: pulses };
            assert!(grouper.push(&burst).is_none());
            at += u64::from(frame.length_us());
        }
        Seen::from(&Report::new(grouper.poll(u64::MAX).unwrap(), true))
    }

    #[test]
    fn every_protocol_but_rca_is_sent_once() {
        let sent: Vec<_> = codes().map(|code| code.protocol()).collect();
        let all: Vec<_> = Protocol::ALL.into_iter().filter(|&p| p != Protocol::Rca).collect();
        assert_eq!(sent, all);
    }

    #[test]
    fn every_code_passes_through_perfect_receivers() {
        for code in codes() {
            let seen = loop_back(code, HOLD_MS);
            assert!(seen.repeats > 0, "{code} is held long enough to repeat");
            assert_eq!(check(code, HOLD_MS, Some(seen)), Ok(seen), "{code}");
        }
    }

    #[test]
    fn differences_are_named() {
        let code: Code = "nec1:4:8".parse().unwrap();
        let other: Code = "nec1:4:9".parse().unwrap();
        let good = loop_back(code, HOLD_MS);
        let check = |seen| check(code, HOLD_MS, seen).unwrap_err();
        assert_eq!(check(None), Mismatch::NothingSeen);
        assert_eq!(check(Some(Seen { during_tx: false, ..good })), Mismatch::NotOurs);
        assert_eq!(check(Some(Seen { code: None, ..good })), Mismatch::NotDecoded);
        assert_eq!(check(Some(Seen { code: Some(other), ..good })), Mismatch::Code(other));
        assert_eq!(check(Some(Seen { repeats: 1, ..good })), Mismatch::Repeats { sent: 2, seen: 1 });
        assert_eq!(check(Some(Seen { carrier_hz: None, ..good })), Mismatch::CarrierNotMeasured);
        let far = Mismatch::Carrier { sent_hz: 38_400, seen_hz: 36_000 };
        assert_eq!(check(Some(Seen { carrier_hz: Some(36_000), ..good })), far);
        assert_eq!(far.to_string(), "sent at 38400 Hz, received at 36000 Hz");
    }
}
