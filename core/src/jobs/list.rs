//! Lists that share one fixed pool of entries, so that a list in use can grow into the room that the
//! others leave free. An empty list costs nothing in the pool.

/// A list whose entries are in a [`Pool`]. Not `Clone`: it owns them, and gives them back by being
/// emptied with [`Pool::pop_front`].
#[derive(Debug, Default)]
pub struct List {
    /// Entry numbers count from 1; 0 is none.
    first: u16,
    last: u16,
    len: u16,
}

impl List {
    pub const fn new() -> Self {
        Self { first: 0, last: 0, len: 0 }
    }

    pub fn len(&self) -> usize {
        usize::from(self.len)
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// `N` entries, at most 65 534, shared by any number of [`List`]s. Every operation but
/// [`Pool::new`] takes the same time however full it is.
#[derive(Debug)]
pub struct Pool<T, const N: usize> {
    items: [Option<T>; N],
    /// The entry after each one, in its list or among the free ones. Apart from the items, which
    /// would be padded.
    next: [u16; N],
    /// The first of the entries given back.
    free: u16,
    /// Entries used at least once: those after them are free too.
    touched: u16,
    used: u16,
}

impl<T, const N: usize> Pool<T, N> {
    pub const fn new() -> Self {
        const { assert!(N < u16::MAX as usize) };
        Self { items: [const { None }; N], next: [0; N], free: 0, touched: 0, used: 0 }
    }

    /// Entries that no list holds.
    pub fn room(&self) -> usize {
        N - usize::from(self.used)
    }

    /// Adds `item` at the end of `list`; gives it back if there is no room.
    pub fn push_back(&mut self, list: &mut List, item: T) -> Result<(), T> {
        let entry = if self.free != 0 {
            let entry = self.free;
            self.free = self.next[index(entry)];
            entry
        } else if usize::from(self.touched) < N {
            self.touched += 1;
            self.touched
        } else {
            return Err(item);
        };
        self.items[index(entry)] = Some(item);
        self.next[index(entry)] = 0;
        if list.last == 0 {
            list.first = entry;
        } else {
            self.next[index(list.last)] = entry;
        }
        list.last = entry;
        list.len += 1;
        self.used += 1;
        Ok(())
    }

    /// Takes the first item of `list` out of it.
    pub fn pop_front(&mut self, list: &mut List) -> Option<T> {
        if list.first == 0 {
            return None;
        }
        let entry = list.first;
        list.first = core::mem::replace(&mut self.next[index(entry)], self.free);
        if list.first == 0 {
            list.last = 0;
        }
        list.len -= 1;
        self.free = entry;
        self.used -= 1;
        self.items[index(entry)].take()
    }

    pub fn front(&self, list: &List) -> Option<&T> {
        if list.first == 0 { None } else { self.items[index(list.first)].as_ref() }
    }

    pub fn front_mut(&mut self, list: &List) -> Option<&mut T> {
        if list.first == 0 { None } else { self.items[index(list.first)].as_mut() }
    }
}

impl<T, const N: usize> Default for Pool<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

fn index(entry: u16) -> usize {
    usize::from(entry) - 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn a_list_takes_the_room_the_others_leave() {
        let mut pool = Pool::<u8, 3>::new();
        let (mut a, mut b) = (List::new(), List::new());
        for n in 0..3 {
            pool.push_back(&mut a, n).unwrap();
        }
        assert_eq!((pool.room(), pool.push_back(&mut b, 9)), (0, Err(9)));
        assert_eq!(pool.pop_front(&mut a), Some(0));
        pool.push_back(&mut b, 9).unwrap();
        assert_eq!((pool.front(&a), pool.front(&b)), (Some(&1), Some(&9)));
        assert_eq!((a.len(), b.len()), (2, 1));
    }

    #[test]
    fn behaves_as_separate_queues() {
        // Pushes and pops in a pseudo-random order, against the standard library's queues.
        let mut pool = Pool::<u32, 16>::new();
        let mut lists = [const { List::new() }; 4];
        let mut model = [const { VecDeque::new() }; 4];
        let mut seed = 1u32;
        for n in 0..10_000 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let which = (seed >> 16) as usize % 4;
            if (seed >> 20) % 5 < 3 {
                let pushed = pool.push_back(&mut lists[which], n);
                let held: usize = model.iter().map(VecDeque::len).sum();
                assert_eq!(pushed.is_ok(), held < 16);
                if pushed.is_ok() {
                    model[which].push_back(n);
                }
            } else {
                assert_eq!(pool.pop_front(&mut lists[which]), model[which].pop_front());
            }
            for (list, model) in lists.iter().zip(&model) {
                assert_eq!((list.len(), pool.front(list)), (model.len(), model.front()));
            }
            assert_eq!(pool.room(), 16 - model.iter().map(VecDeque::len).sum::<usize>());
        }
    }
}
