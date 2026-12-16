//! Keys as the scheduler queues them, and the pool that holds the frames of raw keys.
//!
//! A code key is a few bytes: its signal is encoded when it is transmitted. A raw key's frames are
//! up to 1 KiB each, so they live in a [`RawPool`] shared by all lanes, and the key holds [`Slot`]s.
//! A slot is not `Clone`: it is released by value, once, when the key has been sent, cancelled or
//! refused ([`Key::release`]).

use crate::code::Code;
use crate::encode::{Toggle, encode_into};
use crate::signal::{Frame, FrameError, Part, RawError, RawFiller, Signal};

/// Raw frames held at once, all lanes together.
pub const RAW_SLOTS: usize = 32;

/// Longest hold of one key, and longest delay between keys: a request cannot keep a lane, or the
/// transmitter, for longer than this per key.
pub const HOLD_MAX_MS: u32 = 10_000;
pub const KEY_DELAY_MAX_MS: u32 = 10_000;

/// A frame of the pool. Released by value.
#[derive(Debug, PartialEq, Eq)]
pub struct Slot(u8);

/// The frames of raw keys.
#[derive(Debug)]
pub struct RawPool {
    frames: [Frame; RAW_SLOTS],
    /// Bit `i` set: slot `i` is taken.
    taken: u32,
}

impl Default for RawPool {
    fn default() -> Self {
        Self::new()
    }
}

impl RawPool {
    pub const fn new() -> Self {
        Self { frames: [Frame::EMPTY; RAW_SLOTS], taken: 0 }
    }

    pub fn free_slots(&self) -> usize {
        RAW_SLOTS - self.taken.count_ones() as usize
    }

    pub fn frame(&self, slot: &Slot) -> &Frame {
        &self.frames[usize::from(slot.0)]
    }

    pub fn release(&mut self, slot: Slot) {
        self.taken &= !(1 << slot.0);
    }

    /// Takes a free slot and fills it with `fill`; the slot goes back to the pool if `fill` fails.
    pub(crate) fn fill<E>(
        &mut self,
        part: Part,
        fill: impl FnOnce(&mut RawFiller<'_>) -> Result<(), E>,
    ) -> Result<Slot, Filled<E>> {
        let index = (!self.taken).trailing_zeros();
        let slot = u8::try_from(index).ok().filter(|&i| usize::from(i) < RAW_SLOTS).ok_or(Filled::Full)?;
        let mut filler = self.frames[usize::from(slot)].raw_filler(part);
        fill(&mut filler).map_err(Filled::Source)?;
        filler.finish().map_err(Filled::Raw)?;
        self.taken |= 1 << slot;
        Ok(Slot(slot))
    }

    /// Releases the slot at `index`, for the parser's clean-up of keys it has dropped.
    pub(crate) fn release_index(&mut self, index: u8) {
        self.release(Slot(index));
    }
}

/// Why a pool frame could not be filled.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Filled<E> {
    Full,
    Raw(RawError),
    /// The source of the durations failed (the JSON being parsed).
    Source(E),
}

impl Slot {
    pub(crate) fn index(&self) -> u8 {
        self.0
    }
}

/// A raw key: its carrier and frames, validated when they were filled in.
#[derive(Debug, PartialEq, Eq)]
pub struct RawKey {
    pub(crate) carrier_hz: u32,
    pub(crate) intro: Slot,
    pub(crate) repeat: Option<Slot>,
    pub(crate) min_repeats: u8,
}

/// What a key sends.
#[derive(Debug, PartialEq, Eq)]
pub enum Source {
    Code(Code),
    Raw(RawKey),
}

/// One key of a request: what it sends, and how long it is held.
#[derive(Debug, PartialEq, Eq)]
pub struct Key {
    pub source: Source,
    pub hold_ms: u32,
}

impl Key {
    /// Builds the signal to transmit in `signal`, with the lane's toggle for protocols that have one.
    pub fn load(&self, toggle: Toggle, pool: &RawPool, signal: &mut Signal) -> Result<(), FrameError> {
        match &self.source {
            Source::Code(code) => encode_into(code, toggle, signal),
            Source::Raw(raw) => {
                let repeat = raw.repeat.as_ref().map(|slot| pool.frame(slot));
                signal.set_raw(raw.carrier_hz, pool.frame(&raw.intro), repeat, raw.min_repeats);
                Ok(())
            }
        }
    }

    /// As [`Self::load`], into a new signal.
    #[cfg(test)]
    pub(crate) fn signal(&self, toggle: Toggle, pool: &RawPool) -> Result<Signal, FrameError> {
        let mut signal = Signal::EMPTY;
        self.load(toggle, pool, &mut signal).map(|()| signal)
    }

    /// Gives the key's frames back to the pool.
    pub fn release(self, pool: &mut RawPool) {
        if let Source::Raw(raw) = self.source {
            pool.release(raw.intro);
            raw.repeat.into_iter().for_each(|slot| pool.release(slot));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode;

    fn filled(pool: &mut RawPool, durations: &[u32]) -> Result<Slot, Filled<()>> {
        pool.fill(Part::Intro, |f| {
            for &us in durations {
                f.push(us).map_err(|_| ())?;
            }
            Ok(())
        })
    }

    #[test]
    fn slots_are_taken_and_released() {
        let mut pool = RawPool::new();
        let slots: Vec<Slot> = (0..RAW_SLOTS).map(|_| filled(&mut pool, &[560, 560]).unwrap()).collect();
        assert_eq!(pool.free_slots(), 0);
        assert_eq!(filled(&mut pool, &[560, 560]), Err(Filled::Full));
        let mut slots = slots.into_iter();
        let third = slots.nth(2).unwrap();
        pool.release(third);
        assert_eq!(filled(&mut pool, &[900, 900]).unwrap(), Slot(2));
        assert_eq!(pool.frame(&Slot(2)).durations(), [900]);
    }

    #[test]
    fn a_failed_fill_leaves_the_slot_free() {
        let mut pool = RawPool::new();
        assert_eq!(filled(&mut pool, &[560]), Err(Filled::Raw(RawError::NotMarkSpacePairs(Part::Intro))));
        assert_eq!(filled(&mut pool, &[560, 0, 560]), Err(Filled::Source(())));
        assert_eq!(pool.free_slots(), RAW_SLOTS);
    }

    #[test]
    fn keys_give_their_signal_and_their_slots_back() {
        let mut pool = RawPool::new();
        let intro = filled(&mut pool, &[9_000, 4_500, 560, 40_000]).unwrap();
        let repeat = filled(&mut pool, &[9_000, 2_250, 560, 96_000]).unwrap();
        let key = Key {
            source: Source::Raw(RawKey { carrier_hz: 38_000, intro, repeat: Some(repeat), min_repeats: 1 }),
            hold_ms: 0,
        };
        let signal = key.signal(Toggle::default(), &pool).unwrap();
        assert_eq!((signal.carrier_hz(), signal.min_repeats()), (38_000, 1));
        assert_eq!(signal.intro().durations(), [9_000, 4_500, 560]);
        assert_eq!(signal.repeat().unwrap().gap_us(), 96_000);
        key.release(&mut pool);
        assert_eq!(pool.free_slots(), RAW_SLOTS);

        let code = Key { source: Source::Code("nec1:4:8".parse().unwrap()), hold_ms: 0 };
        assert_eq!(code.signal(Toggle::default(), &pool).unwrap().carrier_hz(), 38_400);
    }

    #[test]
    fn holding_a_key_sends_repeats_until_the_hold_is_over() {
        let nec = encode(&"nec1:4:8".parse().unwrap(), Toggle::default()).unwrap();
        // NEC: 108 ms per frame, no minimum.
        assert_eq!(nec.repeats_for(0), 0);
        assert_eq!(nec.repeats_for(108_000), 0);
        assert_eq!(nec.repeats_for(108_001), 1);
        assert_eq!(nec.repeats_for(800_000), 7);
        // Sony: three frames at least.
        let sony = encode(&"sony12:1:51".parse().unwrap(), Toggle::default()).unwrap();
        assert_eq!(sony.repeats_for(0), 2);
        assert_eq!(sony.repeats_for(1_000_000), 22);
    }
}
