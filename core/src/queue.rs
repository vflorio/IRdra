//! The board's work: the scheduler with the jobs of every channel, and the pool with the frames of
//! their raw keys.
//!
//! The two are used together, behind one lock, so that a job is either queued with all its frames
//! or leaves nothing behind. Every key that comes out of the scheduler gives its frames back here,
//! whether it was sent, cancelled or dropped.

use crate::channel::Channel;
use crate::code::Code;
use crate::encode::Toggle;
use crate::key::{Key, RawPool, Source};
use crate::sched::{Decision, Finished, Keys, LANES, Outcome, Refusal, Refused, Scheduler, Ticket};
use crate::send::{Id, SendError, SendJob, parse_send};
use crate::signal::{FrameError, Signal};

/// A job that is over, for whoever waits for its ticket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ended {
    pub ticket: Ticket,
    pub outcome: Outcome,
}

#[derive(Debug, Default)]
pub struct Queue {
    sched: Scheduler<Key>,
    pool: RawPool,
}

impl Queue {
    pub const fn new() -> Self {
        Self { sched: Scheduler::new(), pool: RawPool::new() }
    }

    /// Parses the body of a send request and queues it on `lane`; returns the request's `id`.
    pub fn accept(&mut self, ticket: Ticket, lane: Channel, body: &[u8], now_us: u64) -> Result<Option<Id>, SendError> {
        // Known before parsing, so that a job with no room does not take pool frames either.
        if !self.sched.has_room(lane) {
            return Err(SendError::LaneFull);
        }
        let SendJob { id, keys, key_delay_ms } = parse_send(body, &mut self.pool)?;
        self.submit(ticket, lane, keys, key_delay_ms, now_us)?;
        Ok(id)
    }

    /// Queues a job of one key, for the console.
    pub fn accept_key(
        &mut self,
        ticket: Ticket,
        lane: Channel,
        code: Code,
        hold_ms: u32,
        now_us: u64,
    ) -> Result<(), SendError> {
        let mut keys = Keys::new();
        // One key always fits.
        let _ = keys.push_back(Key { source: Source::Code(code), hold_ms });
        self.submit(ticket, lane, keys, 0, now_us)
    }

    fn submit(
        &mut self,
        ticket: Ticket,
        lane: Channel,
        keys: Keys<Key>,
        key_delay_ms: u32,
        now_us: u64,
    ) -> Result<(), SendError> {
        let key_delay_us = key_delay_ms.saturating_mul(1000);
        self.sched.submit(ticket, lane, keys, key_delay_us, now_us).map_err(|Refused { reason, keys }| {
            release(&mut self.pool, keys);
            match reason {
                Refusal::NoKeys => SendError::NoKeys,
                Refusal::LaneFull => SendError::LaneFull,
            }
        })
    }

    /// What to do at `now_us`: see [`Scheduler::next`]. A key to send goes to [`Self::load`].
    pub fn next(&mut self, now_us: u64) -> Decision<Key> {
        self.sched.next(now_us)
    }

    /// Builds the signal of a key to send into `signal`, and gives its frames back to the pool.
    /// Then report it with [`Self::sent`], or with [`Self::failed`], also if this fails.
    // A signal is about 2 KiB: built here, its copies stay out of the caller's stack frame.
    #[inline(never)]
    pub fn load(&mut self, key: Key, toggle: Toggle, signal: &mut Option<Signal>) -> Result<(), FrameError> {
        let built = key.signal(toggle, &self.pool).map(|built| *signal = Some(built));
        key.release(&mut self.pool);
        built
    }

    /// Reports the key in flight sent: see [`Scheduler::sent`]. Returns its job if it is over.
    #[must_use]
    pub fn sent(&mut self, start_us: u64, end_us: u64, gap_us: u32) -> Option<Ended> {
        let finished = self.sched.sent(start_us, end_us, gap_us)?;
        Some(end(&mut self.pool, finished))
    }

    /// Reports that the key in flight could not be sent: its job is over.
    #[must_use]
    pub fn failed(&mut self, now_us: u64) -> Option<Ended> {
        let finished = self.sched.failed(now_us)?;
        Some(end(&mut self.pool, finished))
    }

    /// Cancels the jobs of `lane`, and returns how many: see [`Scheduler::cancel`]. Those that are
    /// over now are passed to `ended`.
    pub fn cancel(&mut self, lane: Channel, mut ended: impl FnMut(Ended)) -> usize {
        let Self { sched, pool } = self;
        sched.cancel(lane, |finished| ended(end(pool, finished)))
    }

    /// Jobs on each channel, the running one included.
    pub fn depths(&self) -> [u8; LANES] {
        self.sched.depths()
    }
}

fn end(pool: &mut RawPool, finished: Finished<Key>) -> Ended {
    release(pool, finished.unsent);
    Ended { ticket: finished.ticket, outcome: finished.outcome }
}

fn release(pool: &mut RawPool, keys: Keys<Key>) {
    keys.into_iter().for_each(|key| key.release(pool));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::RAW_SLOTS;
    use crate::sched::JOBS_PER_LANE;

    const CODE: &str = r#"{"code":"nec1:4:8"}"#;
    const RAW: &str = r#"{"raw":{"carrierHz":38000,"intro":[9000,4500,560,40000],"repeat":[9000,2250,560,96000]}}"#;

    fn body(keys: &[&str]) -> Vec<u8> {
        format!(r#"{{"id":"x","keys":[{}],"keyDelayMs":10}}"#, keys.join(",")).into_bytes()
    }

    fn ch(n: u8) -> Channel {
        Channel::try_from(n).unwrap()
    }

    fn free(queue: &Queue) -> usize {
        queue.pool.free_slots()
    }

    /// Takes the key due at `now_us` and loads its signal.
    fn load_next(queue: &mut Queue, now_us: u64) -> Signal {
        let Decision::Send { key, toggle, .. } = queue.next(now_us) else { panic!("nothing due") };
        let mut signal = None;
        queue.load(key, toggle, &mut signal).unwrap();
        signal.unwrap()
    }

    #[test]
    fn a_job_goes_from_request_to_outcome() {
        let mut queue = Queue::new();
        let id = queue.accept(Ticket(7), ch(2), &body(&[CODE, RAW]), 0).unwrap();
        assert_eq!(id.as_deref(), Some("x"));
        assert_eq!(free(&queue), RAW_SLOTS - 2);
        assert_eq!(queue.depths()[..4], [0, 0, 1, 0]);

        assert_eq!(load_next(&mut queue, 1_000).intro().durations().len(), 67);
        assert_eq!(queue.sent(1_200, 60_000, 40_000), None);
        assert_eq!(queue.next(60_000), Decision::Wait { until_us: 110_000 });
        // The frames are free again as soon as the signal is built from them.
        assert_eq!(load_next(&mut queue, 110_000).intro().durations(), [9000, 4500, 560]);
        assert_eq!(free(&queue), RAW_SLOTS);
        let outcome = Outcome::Sent { wait_us: 1_200, duration_us: 118_800 };
        assert_eq!(queue.sent(110_200, 120_000, 40_000), Some(Ended { ticket: Ticket(7), outcome }));
        assert_eq!(queue.depths(), [0; LANES]);
    }

    #[test]
    fn a_full_lane_takes_no_frames() {
        let mut queue = Queue::new();
        for n in 0..JOBS_PER_LANE {
            queue.accept(Ticket(n as u8), ch(0), &body(&[RAW]), 0).unwrap();
        }
        let taken = free(&queue);
        assert_eq!(queue.accept(Ticket(9), ch(0), &body(&[RAW]), 0), Err(SendError::LaneFull));
        assert_eq!(free(&queue), taken);
        let code = "nec1:4:8".parse().unwrap();
        assert_eq!(queue.accept_key(Ticket(9), ch(0), code, 0, 0), Err(SendError::LaneFull));
        assert_eq!(queue.accept_key(Ticket(9), ch(1), code, 0, 0), Ok(()));
    }

    #[test]
    fn a_full_pool_refuses_the_whole_request() {
        let mut queue = Queue::new();
        queue.accept(Ticket(0), ch(0), &body(&[RAW; RAW_SLOTS / 2 - 1]), 0).unwrap();
        assert_eq!(free(&queue), 2);
        assert_eq!(queue.accept(Ticket(1), ch(1), &body(&[RAW, RAW]), 0), Err(SendError::PoolFull));
        assert_eq!((free(&queue), queue.depths()[1]), (2, 0));
        assert!(queue.accept(Ticket(1), ch(1), &body(&[RAW]), 0).is_ok());
    }

    #[test]
    fn cancelled_and_failed_jobs_give_their_frames_back() {
        let mut queue = Queue::new();
        for ticket in [1, 2] {
            queue.accept(Ticket(ticket), ch(0), &body(&[RAW, RAW, RAW]), 0).unwrap();
        }
        load_next(&mut queue, 0);
        let mut ended = Vec::new();
        assert_eq!(queue.cancel(ch(0), |job| ended.push(job)), 2);
        assert_eq!(ended, [Ended { ticket: Ticket(2), outcome: Outcome::Cancelled }]);
        assert_eq!(free(&queue), RAW_SLOTS - 4);
        assert_eq!(queue.sent(0, 10, 0), Some(Ended { ticket: Ticket(1), outcome: Outcome::Cancelled }));
        assert_eq!(free(&queue), RAW_SLOTS);

        queue.accept(Ticket(3), ch(0), &body(&[RAW, RAW]), 20_000).unwrap();
        load_next(&mut queue, 20_000);
        assert_eq!(queue.failed(20_000), Some(Ended { ticket: Ticket(3), outcome: Outcome::Failed }));
        assert_eq!((free(&queue), queue.depths()), (RAW_SLOTS, [0; LANES]));
    }
}
