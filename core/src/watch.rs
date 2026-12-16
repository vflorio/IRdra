//! Which tasks are alive: each one checks in, and says how long it may take until it does again.
//!
//! The hardware watchdog only sees that something feeds it. The firmware feeds it from one task
//! that looks here first, so a task that waits forever for an event that never comes is found out
//! too, though the rest of the board still runs.

/// The check-ins of `N` tasks, by index.
#[derive(Debug)]
pub struct Watch<const N: usize> {
    /// When each task is late, in microseconds since boot; `None` until it first checks in.
    due_us: [Option<u64>; N],
}

impl<const N: usize> Watch<N> {
    pub const fn new() -> Self {
        Self { due_us: [None; N] }
    }

    /// Task `task` is alive at `now_us`, and checks in again within `allowance_us`. A task is
    /// watched from its first check-in: one that is never started is not missed.
    pub fn check_in(&mut self, task: usize, now_us: u64, allowance_us: u64) {
        if let Some(due) = self.due_us.get_mut(task) {
            *due = Some(now_us.saturating_add(allowance_us));
        }
    }

    /// The first task that should have checked in before `now_us` and has not.
    pub fn late(&self, now_us: u64) -> Option<usize> {
        self.due_us.iter().position(|due| due.is_some_and(|due| due < now_us))
    }
}

impl<const N: usize> Default for Watch<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_never_started_is_not_late() {
        assert_eq!(Watch::<2>::new().late(u64::MAX), None);
    }

    #[test]
    fn a_task_is_late_once_its_allowance_is_over() {
        let mut watch = Watch::<3>::new();
        watch.check_in(0, 100, 50);
        watch.check_in(2, 100, 1_000);
        assert_eq!(watch.late(150), None);
        assert_eq!(watch.late(151), Some(0));
        watch.check_in(0, 151, 5_000);
        assert_eq!(watch.late(1_100), None);
        assert_eq!(watch.late(1_101), Some(2));
    }

    #[test]
    fn a_shorter_allowance_replaces_a_longer_one() {
        let mut watch = Watch::<1>::new();
        watch.check_in(0, 0, 10_000_000);
        watch.check_in(0, 5, 10);
        assert_eq!(watch.late(16), Some(0));
    }

    #[test]
    fn allowances_do_not_overflow_and_unknown_tasks_are_ignored() {
        let mut watch = Watch::<1>::new();
        watch.check_in(0, 5, u64::MAX);
        watch.check_in(1, 0, 0);
        assert_eq!(watch.late(u64::MAX - 1), None);
    }
}
