//! What became of the last jobs of the control connection, by `id`.
//!
//! A connection that drops leaves the controller not knowing whether a key went out, and sending a
//! power key again undoes it. So the board remembers: a job whose `id` is here is never queued
//! again, and its controller can ask how it ended. The memory is empty after a boot.

use crate::jobs::sched::{JOBS_MAX, Outcome};
use crate::jobs::send::Id;

/// Jobs remembered, those still queued included: at least 32 of those that are over.
pub const REMEMBERED: usize = JOBS_MAX + 32;

/// A job's place in the ledger, its own until its `id` is forgotten.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry(u8);

impl Entry {
    pub(crate) fn number(self) -> u8 {
        self.0
    }

    pub(crate) fn from_number(n: u8) -> Option<Self> {
        (usize::from(n) < REMEMBERED).then_some(Self(n))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Queued, or being sent.
    Queued,
    Ended(Outcome),
}

#[derive(Debug)]
struct Record {
    id: Id,
    state: State,
    /// Ended, and the controller has not been told.
    untold: bool,
    /// Grows from job to job as they are queued, then as they end: the lowest ended is the oldest.
    age: u32,
}

#[derive(Debug)]
pub struct Ledger {
    records: [Option<Record>; REMEMBERED],
    clock: u32,
}

impl Default for Ledger {
    fn default() -> Self {
        Self::new()
    }
}

impl Ledger {
    pub const fn new() -> Self {
        Self { records: [const { None }; REMEMBERED], clock: 0 }
    }

    /// What is known of job `id`.
    pub fn state(&self, id: &str) -> Option<State> {
        self.records.iter().flatten().find(|record| record.id == id).map(|record| record.state)
    }

    /// Notes a job as queued, in place of the one that ended first if there is no room. `None` if
    /// every job here is still queued.
    pub fn open(&mut self, id: Id) -> Option<Entry> {
        let free = self.records.iter().position(Option::is_none);
        let i = free.or_else(|| self.oldest(|_| true))?;
        self.records[i] = Some(Record { id, state: State::Queued, untold: false, age: self.tick() });
        u8::try_from(i).ok().map(Entry)
    }

    /// Notes how a job ended.
    pub fn close(&mut self, entry: Entry, outcome: Outcome) {
        let age = self.tick();
        if let Some(record) = &mut self.records[usize::from(entry.0)] {
            (record.state, record.untold, record.age) = (State::Ended(outcome), true, age);
        }
    }

    /// The job that ended first among those not told yet, which is told now.
    pub fn tell(&mut self) -> Option<(&Id, Outcome)> {
        let i = self.oldest(|record| record.untold)?;
        let record = self.records[i].as_mut()?;
        record.untold = false;
        match record.state {
            State::Ended(outcome) => Some((&record.id, outcome)),
            State::Queued => None,
        }
    }

    fn oldest(&self, wanted: impl Fn(&Record) -> bool) -> Option<usize> {
        let ended = self.records.iter().enumerate().filter_map(|(i, record)| {
            let record = record.as_ref()?;
            (matches!(record.state, State::Ended(_)) && wanted(record)).then_some((record.age, i))
        });
        ended.min().map(|(_, i)| i)
    }

    fn tick(&mut self) -> u32 {
        // 2^32 jobs outlast any board.
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: usize) -> Id {
        Id::try_from(n.to_string().as_str()).unwrap()
    }

    #[test]
    fn jobs_are_told_once_in_the_order_they_ended() {
        let mut ledger = Ledger::new();
        let [a, b, _] = [1, 2, 3].map(|n| ledger.open(id(n)).unwrap());
        assert_eq!((ledger.state("1"), ledger.state("4")), (Some(State::Queued), None));
        assert_eq!(ledger.tell(), None);
        ledger.close(b, Outcome::Failed);
        ledger.close(a, Outcome::Cancelled);
        assert_eq!(ledger.tell(), Some((&id(2), Outcome::Failed)));
        assert_eq!(ledger.tell(), Some((&id(1), Outcome::Cancelled)));
        assert_eq!(ledger.tell(), None);
        assert_eq!(ledger.state("1"), Some(State::Ended(Outcome::Cancelled)));
    }

    #[test]
    fn the_job_that_ended_first_is_forgotten_first_and_a_queued_one_never() {
        let mut ledger = Ledger::new();
        let entries: Vec<Entry> = (0..REMEMBERED).map(|n| ledger.open(id(n)).unwrap()).collect();
        assert_eq!(ledger.open(id(999)), None);
        ledger.close(entries[5], Outcome::Cancelled);
        ledger.close(entries[2], Outcome::Cancelled);
        assert_eq!(ledger.open(id(999)), Some(entries[5]));
        assert_eq!((ledger.state("5"), ledger.state("999")), (None, Some(State::Queued)));
        assert_eq!(ledger.open(id(1000)), Some(entries[2]));
        assert_eq!(ledger.open(id(1001)), None);
    }
}
