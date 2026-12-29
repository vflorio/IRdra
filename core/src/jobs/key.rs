//! Keys as the scheduler queues them, and the pool that holds the frames of raw keys.
//!
//! A code key is a few bytes: its signal is encoded when it is transmitted. A raw key's frames are
//! up to 1 KiB each, but mostly far shorter, so they live in the blocks of a [`RawPool`] shared by
//! all lanes, as many as each needs, and the key holds [`Slot`]s. A slot is not `Clone`: it is
//! released by value, once, when the key has been sent, cancelled or refused ([`Key::release`]).

use core::num::NonZeroU8;

use crate::ir::code::Code;
use crate::ir::encode::{Toggle, encode_into};
use crate::ir::signal::{Frame, FrameError, Part, RawCheck, RawError, Signal};

/// Blocks for the raw frames of all lanes together: as many as a [`Slot`] can number.
pub const RAW_BLOCKS: usize = 255;
/// Durations in a block. A NEC frame takes two blocks, its ditto one, the longest frame eight.
pub const BLOCK_DURATIONS: usize = 64;

/// Longest hold of one key, and longest delay between keys: a request cannot keep a lane, or the
/// transmitter, for longer than this per key.
pub const HOLD_MAX_MS: u32 = 10_000;
pub const KEY_DELAY_MAX_MS: u32 = 10_000;

/// A frame of the pool, named by its first block. Released by value.
#[derive(Debug, PartialEq, Eq)]
pub struct Slot(BlockId);

/// A block's number, from 1.
type BlockId = NonZeroU8;

#[derive(Debug)]
struct Block {
    durations: [u16; BLOCK_DURATIONS],
    /// The silence after the frame, in its first block only.
    gap_us: u32,
    /// Durations in this block.
    len: u8,
    /// Where the frame goes on.
    next: Option<BlockId>,
}

impl Block {
    const EMPTY: Self = Self { durations: [0; BLOCK_DURATIONS], gap_us: 0, len: 0, next: None };

    fn durations(&self) -> &[u16] {
        &self.durations[..usize::from(self.len)]
    }
}

/// The frames of raw keys.
#[derive(Debug)]
pub struct RawPool {
    blocks: [Block; RAW_BLOCKS],
    /// Bit `i % 32` of word `i / 32` set: block `i + 1` is taken.
    taken: [u32; RAW_BLOCKS.div_ceil(32)],
}

impl Default for RawPool {
    fn default() -> Self {
        Self::new()
    }
}

impl RawPool {
    pub const fn new() -> Self {
        Self { blocks: [Block::EMPTY; RAW_BLOCKS], taken: [0; RAW_BLOCKS.div_ceil(32)] }
    }

    pub fn free_blocks(&self) -> usize {
        RAW_BLOCKS - self.taken.iter().map(|word| word.count_ones() as usize).sum::<usize>()
    }

    /// Copies the frame in `slot` into `frame`, which must be empty.
    fn read(&self, slot: &Slot, frame: &mut Frame) {
        frame.set_gap(self.blocks[index(slot.0)].gap_us);
        let mut at = Some(slot.0);
        while let Some(id) = at {
            let block = &self.blocks[index(id)];
            frame.append(block.durations());
            at = block.next;
        }
    }

    pub fn release(&mut self, slot: Slot) {
        let mut at = Some(slot.0);
        while let Some(id) = at {
            let i = index(id);
            self.taken[i / 32] &= !(1 << (i % 32));
            at = self.blocks[i].next.take();
        }
    }

    /// Takes an empty block.
    fn take(&mut self) -> Option<BlockId> {
        let (word, bits) = self.taken.iter().enumerate().find(|(_, bits)| **bits != u32::MAX)?;
        let i = word * 32 + bits.trailing_ones() as usize;
        // The last word has a bit more than there are blocks.
        let id = u8::try_from(i + 1).ok().and_then(BlockId::new)?;
        self.taken[word] |= 1 << (i % 32);
        let block = &mut self.blocks[i];
        (block.gap_us, block.len, block.next) = (0, 0, None);
        Some(id)
    }

    /// Stores the frame that `fill` pushes; its blocks go back to the pool if `fill` fails, if the
    /// frame is not valid, or if the pool has no room for all of it.
    pub(crate) fn fill<E>(
        &mut self,
        part: Part,
        fill: impl FnOnce(&mut RawFiller<'_>) -> Result<(), Filled<E>>,
    ) -> Result<Slot, Filled<E>> {
        let first = self.take().ok_or(Filled::Full)?;
        let mut filler = RawFiller { pool: self, last: first, check: RawCheck::new(part) };
        let filled = fill(&mut filler).and_then(|()| filler.check.finish().map_err(Filled::Raw));
        match filled {
            Ok(gap_us) => {
                self.blocks[index(first)].gap_us = gap_us;
                Ok(Slot(first))
            }
            Err(e) => {
                self.release(Slot(first));
                Err(e)
            }
        }
    }

    /// Releases the slot numbered `id`, for the parser's clean-up of keys it has dropped.
    pub(crate) fn release_id(&mut self, id: NonZeroU8) {
        self.release(Slot(id));
    }
}

fn index(id: BlockId) -> usize {
    usize::from(id.get()) - 1
}

/// Fills a frame of the pool, one duration at a time, taking blocks as they are needed.
pub(crate) struct RawFiller<'a> {
    pool: &'a mut RawPool,
    last: BlockId,
    check: RawCheck,
}

impl RawFiller<'_> {
    pub fn push<E>(&mut self, us: u32) -> Result<(), Filled<E>> {
        let Some(duration) = self.check.push(us).map_err(Filled::Raw)? else { return Ok(()) };
        if usize::from(self.pool.blocks[index(self.last)].len) == BLOCK_DURATIONS {
            let next = self.pool.take().ok_or(Filled::Full)?;
            self.pool.blocks[index(self.last)].next = Some(next);
            self.last = next;
        }
        let block = &mut self.pool.blocks[index(self.last)];
        block.durations[usize::from(block.len)] = duration;
        block.len += 1;
        Ok(())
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
    pub(crate) fn id(&self) -> NonZeroU8 {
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
                let (intro, repeat) = signal.start_raw(raw.carrier_hz, raw.min_repeats);
                pool.read(&raw.intro, intro);
                if let Some(slot) = &raw.repeat {
                    pool.read(slot, repeat);
                }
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
        pool.fill(Part::Intro, |f| durations.iter().try_for_each(|&us| f.push(us)))
    }

    fn read(pool: &RawPool, slot: &Slot) -> Frame {
        let mut signal = Signal::EMPTY;
        pool.read(slot, signal.start_raw(0, 0).0);
        signal.intro().clone()
    }

    /// `count` durations, each different from its neighbours, then the gap.
    fn long(count: u32) -> Vec<u32> {
        (1..=count).chain([40_000]).collect()
    }

    #[test]
    fn blocks_are_taken_and_released() {
        let mut pool = RawPool::new();
        let slots: Vec<Slot> = (0..RAW_BLOCKS).map(|_| filled(&mut pool, &[560, 560]).unwrap()).collect();
        assert_eq!(pool.free_blocks(), 0);
        assert_eq!(filled(&mut pool, &[560, 560]), Err(Filled::Full));
        let mut slots = slots.into_iter();
        pool.release(slots.nth(2).unwrap());
        let last = slots.next_back().unwrap();
        pool.release(last);
        let reused = filled(&mut pool, &[900, 900]).unwrap();
        assert_eq!((reused.id().get(), read(&pool, &reused).durations()), (3, &[900][..]));
        assert_eq!(filled(&mut pool, &[900, 900]).unwrap().id().get(), 255);
        assert_eq!(pool.free_blocks(), 0);
    }

    #[test]
    fn a_frame_takes_the_blocks_it_needs() {
        for (durations, blocks) in [(1, 1), (63, 1), (65, 2), (67, 2), (127, 2), (129, 3), (511, 8)] {
            let mut pool = RawPool::new();
            let slot = filled(&mut pool, &long(durations)).unwrap();
            assert_eq!(pool.free_blocks(), RAW_BLOCKS - blocks, "{durations} durations");
            let frame = read(&pool, &slot);
            assert!(frame.durations().iter().map(|&d| u32::from(d)).eq(1..=durations));
            assert_eq!(frame.gap_us(), 40_000);
            pool.release(slot);
            assert_eq!(pool.free_blocks(), RAW_BLOCKS);
        }
    }

    #[test]
    fn frames_in_scattered_blocks_stay_apart() {
        let mut pool = RawPool::new();
        let mut short: Vec<Slot> = (0..RAW_BLOCKS).map(|_| filled(&mut pool, &[560, 560]).unwrap()).collect();
        // Every other block is free: 127 of them.
        for i in (1..RAW_BLOCKS).step_by(2).rev() {
            pool.release(short.remove(i));
        }
        let frames: Vec<Slot> = (0..15).map(|n| filled(&mut pool, &long(483 + 2 * n)).unwrap()).collect();
        assert_eq!(pool.free_blocks(), 7);
        // A frame that runs out of blocks halfway gives them back.
        assert_eq!(filled(&mut pool, &long(511)), Err(Filled::Full));
        assert_eq!(pool.free_blocks(), 7);
        for (n, slot) in (0..).zip(&frames) {
            assert!(read(&pool, slot).durations().iter().map(|&d| u32::from(d)).eq(1..=483 + 2 * n));
        }
        assert!(short.iter().all(|slot| read(&pool, slot).durations() == [560]));
        short.into_iter().chain(frames).for_each(|slot| pool.release(slot));
        assert_eq!(pool.free_blocks(), RAW_BLOCKS);
    }

    #[test]
    fn a_failed_fill_leaves_the_blocks_free() {
        let mut pool = RawPool::new();
        assert_eq!(filled(&mut pool, &[560]), Err(Filled::Raw(RawError::NotMarkSpacePairs(Part::Intro))));
        let zero = RawError::ZeroDuration { part: Part::Intro, index: 1 };
        assert_eq!(filled(&mut pool, &[560, 0, 560]), Err(Filled::Raw(zero)));
        assert_eq!(pool.fill(Part::Intro, |_| Err(Filled::Source(()))), Err(Filled::Source(())));
        assert_eq!(filled(&mut pool, &long(513)), Err(Filled::Raw(RawError::TooLong(Part::Intro))));
        assert_eq!(pool.free_blocks(), RAW_BLOCKS);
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
        assert_eq!(pool.free_blocks(), RAW_BLOCKS);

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
