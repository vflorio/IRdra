//! The scheduler: which channel transmits next, and when.
//!
//! Every channel has a lane, a FIFO of jobs; a job is one request's keys and its key delay. The
//! firmware's arbiter task asks [`Scheduler::next`] what to do, transmits the key it gets (intro
//! and repeats, holding the transmitter for all its frames), then reports the end of its last mark
//! and its trailing gap to [`Scheduler::sent`]. The lane is due again after that gap and the key
//! delay, and that time is free for other lanes.
//!
//! The policy:
//! - the key due first goes first: a lane is due when its previous key's gap and delay are over,
//!   or when its job arrived, whichever is later; ties go round-robin from the lane after the one
//!   that sent last;
//! - so no lane starves: once a lane is due, every other lane sends at most once before it;
//! - a cancel drops the queued jobs at once, but never cuts the key being transmitted: the job it
//!   belongs to ends with it.
//!
//! Keys are opaque to the scheduler (`K`), and are moved out to the caller when sent or dropped,
//! so that whatever they hold (a raw pool slot) can be released.

use crate::channel::Channel;
use crate::encode::Toggle;

pub const LANES: usize = Channel::COUNT as usize;
/// Jobs a lane holds, the running one included.
pub const JOBS_PER_LANE: usize = 4;
/// Keys in one job.
pub const KEYS_MAX: usize = 32;

pub type Keys<K> = heapless::Deque<K, KEYS_MAX>;

/// Names a job from its submission to its [`Finished`] report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ticket(u32);

/// Why a job was not queued. Nothing was: the keys come back.
#[derive(Debug)]
pub struct Refused<K> {
    pub reason: Refusal,
    pub keys: Keys<K>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NoKeys,
    LaneFull,
}

/// What the arbiter does next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision<K> {
    /// Transmit `key` on `lane` with `toggle`, then call [`Scheduler::sent`].
    Send { lane: Channel, key: K, toggle: Toggle },
    /// Nothing is due before `until_us`: wait for it, or for new work.
    Wait { until_us: u64 },
    /// No work at all: wait for new work.
    Idle,
    /// A key is being transmitted: [`Scheduler::sent`] has not been called for it yet.
    Busy,
}

/// How a job ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Every key was transmitted. `wait_us` runs from the submission to the first key, and
    /// `duration_us` from the first key to the end of the last mark.
    Sent { wait_us: u64, duration_us: u64 },
    /// Cancelled before its last key.
    Cancelled,
}

/// A job that left its lane, with the keys it did not send.
#[derive(Debug)]
pub struct Finished<K> {
    pub ticket: Ticket,
    pub outcome: Outcome,
    pub unsent: Keys<K>,
}

#[derive(Debug)]
struct Job<K> {
    ticket: Ticket,
    keys: Keys<K>,
    key_delay_us: u32,
    submitted_us: u64,
    first_start_us: Option<u64>,
    cancelled: bool,
}

impl<K> Job<K> {
    fn finished(self, end_us: u64) -> Finished<K> {
        let outcome = match self.first_start_us {
            Some(start_us) if self.keys.is_empty() => Outcome::Sent {
                wait_us: start_us.saturating_sub(self.submitted_us),
                duration_us: end_us.saturating_sub(start_us),
            },
            _ => Outcome::Cancelled,
        };
        Finished { ticket: self.ticket, outcome, unsent: self.keys }
    }
}

#[derive(Debug)]
struct Lane<K> {
    jobs: heapless::Deque<Job<K>, JOBS_PER_LANE>,
    /// When the gap and delay after its last key are over.
    ready_us: u64,
    toggle: Toggle,
}

impl<K> Lane<K> {
    const fn new() -> Self {
        Self { jobs: heapless::Deque::new(), ready_us: 0, toggle: Toggle::new(false) }
    }

    /// When its next key may go; `None` without work.
    fn due_us(&self) -> Option<u64> {
        self.jobs.front().map(|job| job.submitted_us.max(self.ready_us))
    }
}

/// The lanes, and the key in flight.
#[derive(Debug)]
pub struct Scheduler<K> {
    lanes: [Lane<K>; LANES],
    in_flight: Option<Channel>,
    /// Where the round-robin starts: the lane after the one that sent last.
    cursor: u8,
    next_ticket: u32,
}

impl<K> Default for Scheduler<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K> Scheduler<K> {
    pub const fn new() -> Self {
        Self { lanes: [const { Lane::new() }; LANES], in_flight: None, cursor: 0, next_ticket: 0 }
    }

    /// Queues a job on `lane`: its keys in order, at least `key_delay_us` apart.
    pub fn submit(
        &mut self,
        lane: Channel,
        keys: Keys<K>,
        key_delay_us: u32,
        now_us: u64,
    ) -> Result<Ticket, Refused<K>> {
        if keys.is_empty() {
            return Err(Refused { reason: Refusal::NoKeys, keys });
        }
        let ticket = Ticket(self.next_ticket);
        let job = Job { ticket, keys, key_delay_us, submitted_us: now_us, first_start_us: None, cancelled: false };
        self.lanes[usize::from(lane.number())]
            .jobs
            .push_back(job)
            .map_err(|job| Refused { reason: Refusal::LaneFull, keys: job.keys })?;
        self.next_ticket = self.next_ticket.wrapping_add(1);
        Ok(ticket)
    }

    /// Jobs on `lane`, the running one included.
    pub fn depth(&self, lane: Channel) -> usize {
        self.lanes[usize::from(lane.number())].jobs.len()
    }

    /// Whether `lane` can take another job.
    pub fn has_room(&self, lane: Channel) -> bool {
        self.depth(lane) < JOBS_PER_LANE
    }

    /// Picks the key to transmit at `now_us`, and takes it out of its job.
    pub fn next(&mut self, now_us: u64) -> Decision<K> {
        if self.in_flight.is_some() {
            return Decision::Busy;
        }
        let Some((due_us, lane)) = self.first_due() else {
            return Decision::Idle;
        };
        if due_us > now_us {
            return Decision::Wait { until_us: due_us };
        }
        let state = &mut self.lanes[usize::from(lane.number())];
        let toggle = state.toggle;
        // A lane with a job always has a key in it: `sent` removes a job with its last key.
        let Some(job) = state.jobs.front_mut() else { return Decision::Idle };
        let Some(key) = job.keys.pop_front() else { return Decision::Idle };
        job.first_start_us.get_or_insert(now_us);
        self.in_flight = Some(lane);
        Decision::Send { lane, key, toggle }
    }

    /// Reports the key in flight transmitted: its last mark ended at `end_us`, and its protocol
    /// wants `gap_us` of silence after it. Returns its job if that was its last key, or if the job
    /// was cancelled meanwhile.
    #[must_use]
    pub fn sent(&mut self, end_us: u64, gap_us: u32) -> Option<Finished<K>> {
        let lane = self.in_flight.take()?;
        self.cursor = (lane.number() + 1) % Channel::COUNT;
        let state = &mut self.lanes[usize::from(lane.number())];
        state.toggle = state.toggle.flipped();
        let job = state.jobs.front()?;
        state.ready_us = end_us + u64::from(gap_us) + u64::from(job.key_delay_us);
        if job.keys.is_empty() || job.cancelled { state.jobs.pop_front().map(|job| job.finished(end_us)) } else { None }
    }

    /// Drops every job of `lane`. The job of a key in flight on it ends when [`Scheduler::sent`]
    /// reports that key; the others are returned now.
    #[must_use]
    pub fn cancel(&mut self, lane: Channel) -> heapless::Vec<Finished<K>, JOBS_PER_LANE> {
        let in_flight = self.in_flight == Some(lane);
        let jobs = &mut self.lanes[usize::from(lane.number())].jobs;
        let mut kept = None;
        if in_flight {
            kept = jobs.pop_front().map(|job| Job { cancelled: true, ..job });
        }
        let dropped = core::iter::from_fn(|| jobs.pop_front()).map(|job| Finished {
            ticket: job.ticket,
            outcome: Outcome::Cancelled,
            unsent: job.keys,
        });
        let dropped = dropped.collect();
        // The deque was just emptied: there is room for the job kept.
        kept.and_then(|job| jobs.push_back(job).ok());
        dropped
    }

    /// The lane due first, ties going round-robin from the cursor.
    fn first_due(&self) -> Option<(u64, Channel)> {
        let lanes = (0..Channel::COUNT).map(|i| (self.cursor + i) % Channel::COUNT);
        let due = lanes.filter_map(|n| Some((self.lanes[usize::from(n)].due_us()?, n)));
        // `min_by_key` keeps the first of equal keys: the round-robin order breaks ties.
        let (due_us, n) = due.min_by_key(|&(due_us, _)| due_us)?;
        Channel::try_from(n).ok().map(|lane| (due_us, lane))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key as the simulated transmitter sees it: frames lasting `length_us` in all, then a
    /// trailing gap of `gap_us`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Key {
        id: u16,
        length_us: u32,
        gap_us: u32,
    }

    fn keys(lane: u8, count: u16, length_us: u32, gap_us: u32) -> Keys<Key> {
        let mut keys = Keys::new();
        for i in 0..count {
            keys.push_back(Key { id: u16::from(lane) * 100 + i, length_us, gap_us }).unwrap();
        }
        keys
    }

    fn ch(n: u8) -> Channel {
        Channel::try_from(n).unwrap()
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Sent {
        lane: u8,
        id: u16,
        start_us: u64,
        toggle: Toggle,
    }

    /// Runs the arbiter loop on a simulated clock until idle: returns what was sent, the reports,
    /// and the time at the end.
    fn run(sched: &mut Scheduler<Key>, mut now_us: u64) -> (Vec<Sent>, Vec<Finished<Key>>, u64) {
        let (mut sent, mut finished) = (Vec::new(), Vec::new());
        loop {
            match sched.next(now_us) {
                Decision::Send { lane, key, toggle } => {
                    assert_eq!(sched.next(now_us), Decision::Busy);
                    sent.push(Sent { lane: lane.number(), id: key.id, start_us: now_us, toggle });
                    now_us += u64::from(key.length_us);
                    finished.extend(sched.sent(now_us, key.gap_us));
                }
                Decision::Wait { until_us } => {
                    assert!(until_us > now_us);
                    now_us = until_us;
                }
                Decision::Idle => return (sent, finished, now_us),
                Decision::Busy => unreachable!(),
            }
        }
    }

    fn order(sent: &[Sent]) -> Vec<u16> {
        sent.iter().map(|s| s.id).collect()
    }

    #[test]
    fn the_key_due_first_goes_first() {
        let mut sched = Scheduler::new();
        sched.submit(ch(3), keys(3, 1, 1_000, 0), 0, 0).unwrap();
        sched.submit(ch(1), keys(1, 1, 1_000, 0), 0, 10).unwrap();
        let (sent, _, _) = run(&mut sched, 10);
        assert_eq!(order(&sent), [300, 100]);
    }

    #[test]
    fn ties_go_round_robin_from_the_lane_after_the_last() {
        let mut sched = Scheduler::new();
        sched.submit(ch(5), keys(5, 1, 1_000, 0), 0, 0).unwrap();
        let (_, _, now) = run(&mut sched, 0);
        for n in [2, 5, 7] {
            sched.submit(ch(n), keys(n, 1, 1_000, 0), 0, now).unwrap();
        }
        let (sent, _, _) = run(&mut sched, now);
        assert_eq!(order(&sent), [700, 200, 500]);
    }

    #[test]
    fn gaps_and_key_delays_are_free_for_other_lanes() {
        let mut sched = Scheduler::new();
        sched.submit(ch(0), keys(0, 2, 70_000, 40_000), 250_000, 0).unwrap();
        sched.submit(ch(1), keys(1, 2, 70_000, 40_000), 0, 1).unwrap();
        let (sent, _, _) = run(&mut sched, 0);
        assert_eq!(order(&sent), [0, 100, 101, 1]);
        // Lane 1 waits only for its own gap; lane 0's second key is exactly as late as it asked.
        assert_eq!(sent[1].start_us, 70_000);
        assert_eq!(sent[2].start_us, 70_000 + 70_000 + 40_000);
        assert_eq!(sent[3].start_us, 70_000 + 40_000 + 250_000);
    }

    #[test]
    fn a_lone_job_is_timed_exactly() {
        let mut sched = Scheduler::new();
        sched.submit(ch(9), keys(9, 3, 67_500, 40_500), 250_000, 1_000).unwrap();
        let (sent, finished, _) = run(&mut sched, 1_000);
        let starts: Vec<u64> = sent.iter().map(|s| s.start_us).collect();
        assert_eq!(starts, [1_000, 1_000 + 358_000, 1_000 + 2 * 358_000]);
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].outcome, Outcome::Sent { wait_us: 0, duration_us: 2 * 358_000 + 67_500 });
    }

    #[test]
    fn no_lane_starves() {
        // Every lane keeps sending, with different key lengths and no gap or delay: once due, a
        // lane waits at most for the key in flight and one key of every other lane.
        let mut sched = Scheduler::new();
        let length = |n: u8| 20_000 + u32::from(n) * 10_000;
        for n in 0..Channel::COUNT {
            for _ in 0..JOBS_PER_LANE {
                sched.submit(ch(n), keys(n, 32, length(n), 0), 0, 0).unwrap();
            }
        }
        let (sent, finished, _) = run(&mut sched, 0);
        assert_eq!(sent.len(), LANES * JOBS_PER_LANE * 32);
        assert_eq!(finished.len(), LANES * JOBS_PER_LANE);
        let longest = u64::from(length(Channel::COUNT - 1));
        for n in 0..Channel::COUNT {
            let starts: Vec<u64> = sent.iter().filter(|s| s.lane == n).map(|s| s.start_us).collect();
            for pair in starts.windows(2) {
                let due = pair[0] + u64::from(length(n));
                assert!(pair[1] - due <= LANES as u64 * longest, "lane {n} waited {} us", pair[1] - due);
            }
        }
    }

    #[test]
    fn a_key_holds_the_transmitter_until_reported() {
        let mut sched = Scheduler::new();
        sched.submit(ch(0), keys(0, 1, 1_000, 0), 0, 0).unwrap();
        sched.submit(ch(1), keys(1, 1, 1_000, 0), 0, 0).unwrap();
        assert!(matches!(sched.next(0), Decision::Send { .. }));
        assert_eq!(sched.next(5_000), Decision::Busy);
        assert!(sched.sent(1_000, 0).is_some());
        assert!(matches!(sched.next(1_000), Decision::Send { .. }));
    }

    #[test]
    fn toggles_flip_per_key_and_per_lane() {
        let mut sched = Scheduler::new();
        sched.submit(ch(0), keys(0, 3, 1_000, 0), 0, 0).unwrap();
        sched.submit(ch(1), keys(1, 1, 1_000, 0), 0, 0).unwrap();
        let (sent, _, now) = run(&mut sched, 0);
        let toggles = |lane| sent.iter().filter(|s| s.lane == lane).map(|s| s.toggle).collect::<Vec<_>>();
        assert_eq!(toggles(0), [Toggle::new(false), Toggle::new(true), Toggle::new(false)]);
        assert_eq!(toggles(1), [Toggle::new(false)]);
        // The toggle carries over to the next job of the lane.
        sched.submit(ch(0), keys(0, 1, 1_000, 0), 0, now).unwrap();
        let (sent, _, _) = run(&mut sched, now);
        assert_eq!(sent[0].toggle, Toggle::new(true));
    }

    #[test]
    fn cancel_never_cuts_a_key() {
        let mut sched = Scheduler::new();
        let running = sched.submit(ch(4), keys(4, 3, 1_000, 0), 0, 0).unwrap();
        let queued = sched.submit(ch(4), keys(4, 2, 1_000, 0), 0, 0).unwrap();
        let other = sched.submit(ch(6), keys(6, 1, 1_000, 0), 0, 0).unwrap();
        let Decision::Send { lane, key, .. } = sched.next(0) else { panic!() };
        assert_eq!((lane, key.id), (ch(4), 400));

        let dropped = sched.cancel(ch(4));
        assert_eq!(dropped.len(), 1);
        assert_eq!((dropped[0].ticket, dropped[0].outcome, dropped[0].unsent.len()), (queued, Outcome::Cancelled, 2));
        // The key in flight finishes, then its job ends with the two keys it did not send.
        assert_eq!(sched.depth(ch(4)), 1);
        let ended = sched.sent(1_000, 0).unwrap();
        assert_eq!((ended.ticket, ended.outcome, ended.unsent.len()), (running, Outcome::Cancelled, 2));
        assert_eq!(sched.depth(ch(4)), 0);

        let (sent, finished, _) = run(&mut sched, 1_000);
        assert_eq!(order(&sent), [600]);
        assert_eq!(finished[0].ticket, other);
    }

    #[test]
    fn cancel_between_keys_drops_the_running_job_at_once() {
        let mut sched = Scheduler::new();
        let ticket = sched.submit(ch(2), keys(2, 2, 1_000, 0), 100_000, 0).unwrap();
        let Decision::Send { .. } = sched.next(0) else { panic!() };
        assert!(sched.sent(1_000, 0).is_none());
        let dropped = sched.cancel(ch(2));
        assert_eq!((dropped[0].ticket, dropped[0].outcome, dropped[0].unsent.len()), (ticket, Outcome::Cancelled, 1));
        assert_eq!(sched.next(200_000), Decision::Idle);
    }

    #[test]
    fn waits_for_the_lane_due_first() {
        let mut sched = Scheduler::new();
        sched.submit(ch(0), keys(0, 2, 1_000, 500), 2_000, 0).unwrap();
        let Decision::Send { .. } = sched.next(0) else { panic!() };
        assert!(sched.sent(1_000, 500).is_none());
        assert_eq!(sched.next(1_000), Decision::Wait { until_us: 3_500 });
        sched.submit(ch(1), keys(1, 1, 1_000, 0), 0, 1_200).unwrap();
        assert!(matches!(sched.next(1_200), Decision::Send { lane, .. } if lane == ch(1)));
    }

    #[test]
    fn refusals_give_the_keys_back() {
        let mut sched = Scheduler::new();
        let refused = sched.submit(ch(0), Keys::<Key>::new(), 0, 0).unwrap_err();
        assert_eq!(refused.reason, Refusal::NoKeys);
        for _ in 0..JOBS_PER_LANE {
            sched.submit(ch(0), keys(0, 1, 1_000, 0), 0, 0).unwrap();
        }
        assert!(!sched.has_room(ch(0)));
        let refused = sched.submit(ch(0), keys(0, 3, 1_000, 0), 0, 0).unwrap_err();
        assert_eq!((refused.reason, refused.keys.len()), (Refusal::LaneFull, 3));
        assert!(sched.has_room(ch(1)));
    }

    #[test]
    fn tickets_are_distinct() {
        let mut sched = Scheduler::new();
        let a = sched.submit(ch(0), keys(0, 1, 1_000, 0), 0, 0).unwrap();
        let b = sched.submit(ch(1), keys(1, 1, 1_000, 0), 0, 0).unwrap();
        assert_ne!(a, b);
    }
}
