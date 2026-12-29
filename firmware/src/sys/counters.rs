//! What happened since boot, for `/status`.

use core::sync::atomic::{AtomicU32, Ordering};

use irdra_core::Channel;
use irdra_core::api::status::Counters;
use irdra_core::jobs::sched::LANES;

pub struct Counter(AtomicU32);

impl Counter {
    const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    pub fn add_one(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn get(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
}

static FRAMES_SENT: [Counter; LANES] = [const { Counter::new() }; LANES];
pub static CAPTURES: Counter = Counter::new();
pub static UNDECODED: Counter = Counter::new();
pub static REFUSED: Counter = Counter::new();
pub static LINK_DROPS: Counter = Counter::new();

pub fn frame_sent(lane: Channel) {
    FRAMES_SENT[usize::from(lane.number())].add_one();
}

pub fn read() -> Counters {
    Counters {
        frames_sent: core::array::from_fn(|lane| FRAMES_SENT[lane].get()),
        captures: CAPTURES.get(),
        undecoded: UNDECODED.get(),
        refused: REFUSED.get(),
        link_drops: LINK_DROPS.get(),
    }
}
