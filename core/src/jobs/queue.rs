//! The board's work: the scheduler with the jobs of every channel, and the pool with the frames of
//! their raw keys.
//!
//! The two are used together, behind one lock, so that a job is either queued with all its frames
//! or leaves nothing behind. Every key that comes out of the scheduler gives its frames back here,
//! whether it was sent, cancelled or dropped.
//!
//! The jobs of the control connection are also in the [`Ledger`], which remembers how they ended.

use crate::channel::Channel;
use crate::ir::code::Code;
use crate::ir::encode::Toggle;
use crate::ir::signal::{FrameError, Signal};
use crate::jobs::control::{Answer, BadLine, Message, Reply, parse_line};
use crate::jobs::key::{Key, RawPool, Source};
use crate::jobs::ledger::{Entry, Ledger, State};
use crate::jobs::sched::{Decision, Finished, Keys, LANES, Outcome, Refusal, Refused, Scheduler, Ticket};
use crate::jobs::send::{Id, SendError, SendJob, parse_send};

/// The first ticket of the control connection's jobs, one for each entry of the ledger. Those below
/// are free for others.
pub const CONTROL_TICKETS: u8 = 128;
const _: () = assert!(CONTROL_TICKETS as usize + crate::jobs::ledger::REMEMBERED <= 256);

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
    ledger: Ledger,
}

impl Queue {
    pub const fn new() -> Self {
        Self { sched: Scheduler::new(), pool: RawPool::new(), ledger: Ledger::new() }
    }

    /// Parses the body of a send request and queues it on `lane`; returns the request's `id`.
    pub fn accept(&mut self, ticket: Ticket, lane: Channel, body: &[u8], now_us: u64) -> Result<Option<Id>, SendError> {
        // Known before parsing, so that a job with no room does not take pool frames either.
        self.sched.has_room(lane, 1).map_err(refusal)?;
        let SendJob { id, keys, key_delay_ms, .. } = parse_send(body, &mut self.pool)?;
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

    /// Does what a line of the control connection asks, and writes the line to reply into `out`, of
    /// [`crate::jobs::control::REPLY_MAX`] bytes. The jobs it cancels are passed to `ended`. A line
    /// about the journal is handed back, for the firmware, which keeps it.
    pub fn control(&mut self, line: &[u8], now_us: u64, out: &mut [u8], ended: impl FnMut(Ended)) -> Answer {
        let done = match parse_line(line, &mut self.pool) {
            Ok(Message::Send(job)) => return Answer::Reply(self.control_send(job, now_us, out)),
            Ok(Message::Outcome { id }) => return Answer::Reply(reply_state(&id, self.ledger.state(&id), out)),
            Ok(Message::Ping) => return Answer::Reply(Reply::Pong {}.render(out)),
            Ok(Message::Logs { after }) => return Answer::Logs { after },
            Ok(Message::Cancel { channel }) => Channel::try_from(channel).map_err(SendError::Channel),
            Err(BadLine { id, error }) => return Answer::Reply(refuse(id.as_deref(), &error, out)),
        };
        Answer::Reply(match done {
            Ok(lane) => {
                let jobs = self.cancel(lane, ended);
                Reply::Cancel { channel: lane.number(), jobs }.render(out)
            }
            Err(error) => refuse(None, &error, out),
        })
    }

    fn control_send(&mut self, job: SendJob, now_us: u64, out: &mut [u8]) -> usize {
        let SendJob { id, channel, keys, key_delay_ms } = job;
        let known = id.as_deref().and_then(|id| self.ledger.state(id));
        let checked = match (&id, channel, known) {
            (None, ..) => Err(SendError::NoId),
            (Some(id), _, Some(state)) => {
                release(&mut self.pool, keys);
                return reply_state(id, Some(state), out);
            }
            (_, None, _) => Err(SendError::NoChannel),
            (Some(id), Some(channel), None) => {
                let lane = Channel::try_from(channel).map_err(SendError::Channel);
                // Checked before an older job is forgotten to make room for this one.
                lane.and_then(|lane| self.sched.has_room(lane, keys.len()).map(|()| (lane, id)).map_err(refusal))
            }
        };
        let opened = checked.and_then(|(lane, id)| {
            let entry = self.ledger.open(id.clone()).ok_or(SendError::QueueFull)?;
            Ok((lane, id, Ticket(CONTROL_TICKETS + entry.number())))
        });
        match opened {
            Ok((lane, id, ticket)) => match self.submit(ticket, lane, keys, key_delay_ms, now_us) {
                Ok(()) => Reply::Accepted { id }.render(out),
                // Cannot be: there is room, and a request without keys was refused by the parser.
                Err(error) => refuse(Some(id), &error, out),
            },
            Err(error) => {
                release(&mut self.pool, keys);
                refuse(id.as_deref(), &error, out)
            }
        }
    }

    /// Writes the line for the next job of the control connection that is over and has not been told
    /// yet; returns its length.
    pub fn tell(&mut self, out: &mut [u8]) -> Option<usize> {
        self.ledger.tell().map(|(id, outcome)| Reply::ended(id, outcome).render(out))
    }

    #[cfg(test)]
    pub(crate) fn free_blocks(&self) -> usize {
        self.pool.free_blocks()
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
            refusal(reason)
        })
    }

    /// What to do at `now_us`: see [`Scheduler::next`]. A key to send goes to [`Self::load`].
    pub fn next(&mut self, now_us: u64) -> Decision<Key> {
        self.sched.next(now_us)
    }

    /// Builds the signal of a key to send into `signal`, and gives its frames back to the pool.
    /// Then report it with [`Self::sent`], or with [`Self::failed`], also if this fails.
    pub fn load(&mut self, key: Key, toggle: Toggle, signal: &mut Signal) -> Result<(), FrameError> {
        let built = key.load(toggle, &self.pool, signal);
        key.release(&mut self.pool);
        built
    }

    /// Reports the key in flight sent: see [`Scheduler::sent`]. Returns its job if it is over.
    #[must_use]
    pub fn sent(&mut self, start_us: u64, end_us: u64, gap_us: u32) -> Option<Ended> {
        let finished = self.sched.sent(start_us, end_us, gap_us)?;
        Some(end(&mut self.pool, &mut self.ledger, finished))
    }

    /// Reports that the key in flight could not be sent: its job is over.
    #[must_use]
    pub fn failed(&mut self, now_us: u64) -> Option<Ended> {
        let finished = self.sched.failed(now_us)?;
        Some(end(&mut self.pool, &mut self.ledger, finished))
    }

    /// Cancels the jobs of `lane`, and returns how many: see [`Scheduler::cancel`]. Those that are
    /// over now are passed to `ended`.
    pub fn cancel(&mut self, lane: Channel, mut ended: impl FnMut(Ended)) -> usize {
        let Self { sched, pool, ledger } = self;
        sched.cancel(lane, |finished| ended(end(pool, ledger, finished)))
    }

    /// Jobs on each channel, the running one included.
    pub fn depths(&self) -> [u8; LANES] {
        self.sched.depths()
    }
}

fn refusal(reason: Refusal) -> SendError {
    match reason {
        Refusal::NoKeys => SendError::NoKeys,
        Refusal::LaneFull => SendError::LaneFull,
        Refusal::QueueFull => SendError::QueueFull,
    }
}

fn refuse(id: Option<&str>, error: &SendError, out: &mut [u8]) -> usize {
    let retry = error.is_busy();
    Reply::Refused { id, error: &crate::text::text::<160>(error), retry }.render(out)
}

fn reply_state(id: &str, state: Option<State>, out: &mut [u8]) -> usize {
    match state {
        None => Reply::Unknown { id },
        Some(State::Queued) => Reply::Accepted { id },
        Some(State::Ended(outcome)) => Reply::ended(id, outcome),
    }
    .render(out)
}

fn end(pool: &mut RawPool, ledger: &mut Ledger, finished: Finished<Key>) -> Ended {
    release(pool, finished.unsent);
    if let Some(entry) = finished.ticket.0.checked_sub(CONTROL_TICKETS).and_then(Entry::from_number) {
        ledger.close(entry, finished.outcome);
    }
    Ended { ticket: finished.ticket, outcome: finished.outcome }
}

fn release(pool: &mut RawPool, keys: Keys<Key>) {
    keys.into_iter().for_each(|key| key.release(pool));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::key::RAW_BLOCKS;
    use crate::jobs::sched::{JOBS_MAX, JOBS_PER_LANE};

    const CODE: &str = r#"{"code":"nec1:4:8"}"#;
    const RAW: &str = r#"{"raw":{"carrierHz":38000,"intro":[9000,4500,560,40000],"repeat":[9000,2250,560,96000]}}"#;

    fn body(keys: &[&str]) -> Vec<u8> {
        format!(r#"{{"id":"x","keys":[{}],"keyDelayMs":10}}"#, keys.join(",")).into_bytes()
    }

    fn ch(n: u8) -> Channel {
        Channel::try_from(n).unwrap()
    }

    fn free(queue: &Queue) -> usize {
        queue.pool.free_blocks()
    }

    /// Takes the key due at `now_us` and loads its signal.
    fn load_next(queue: &mut Queue, now_us: u64) -> Signal {
        let Decision::Send { key, toggle, .. } = queue.next(now_us) else { panic!("nothing due") };
        let mut signal = Signal::EMPTY;
        queue.load(key, toggle, &mut signal).unwrap();
        signal
    }

    #[test]
    fn a_job_goes_from_request_to_outcome() {
        let mut queue = Queue::new();
        let id = queue.accept(Ticket(7), ch(2), &body(&[CODE, RAW]), 0).unwrap();
        assert_eq!(id.as_deref(), Some("x"));
        assert_eq!(free(&queue), RAW_BLOCKS - 2);
        assert_eq!(queue.depths()[..4], [0, 0, 1, 0]);

        assert_eq!(load_next(&mut queue, 1_000).intro().durations().len(), 67);
        assert_eq!(queue.sent(1_200, 60_000, 40_000), None);
        assert_eq!(queue.next(60_000), Decision::Wait { until_us: 110_000 });
        // The frames are free again as soon as the signal is built from them.
        assert_eq!(load_next(&mut queue, 110_000).intro().durations(), [9000, 4500, 560]);
        assert_eq!(free(&queue), RAW_BLOCKS);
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
        // Two blocks for every key: 126 of them leave three.
        for lane in 0..7 {
            queue.accept(Ticket(0), ch(lane), &body(&[RAW; 18]), 0).unwrap();
        }
        assert_eq!(free(&queue), 3);
        assert_eq!(queue.accept(Ticket(1), ch(1), &body(&[RAW, RAW]), 0), Err(SendError::PoolFull));
        assert_eq!((free(&queue), queue.depths()[1]), (3, 1));
        assert!(queue.accept(Ticket(1), ch(1), &body(&[RAW]), 0).is_ok());
    }

    #[test]
    fn a_full_queue_takes_no_frames() {
        let mut queue = Queue::new();
        for n in 0..JOBS_MAX {
            queue.accept(Ticket(0), ch((n / JOBS_PER_LANE) as u8), &body(&[CODE]), 0).unwrap();
        }
        assert_eq!(queue.accept(Ticket(1), ch(7), &body(&[RAW]), 0), Err(SendError::QueueFull));
        assert_eq!(free(&queue), RAW_BLOCKS);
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
        assert_eq!(free(&queue), RAW_BLOCKS - 4);
        assert_eq!(queue.sent(0, 10, 0), Some(Ended { ticket: Ticket(1), outcome: Outcome::Cancelled }));
        assert_eq!(free(&queue), RAW_BLOCKS);

        queue.accept(Ticket(3), ch(0), &body(&[RAW, RAW]), 20_000).unwrap();
        load_next(&mut queue, 20_000);
        assert_eq!(queue.failed(20_000), Some(Ended { ticket: Ticket(3), outcome: Outcome::Failed }));
        assert_eq!((free(&queue), queue.depths()), (RAW_BLOCKS, [0; LANES]));
    }
}
