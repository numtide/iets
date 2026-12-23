//! The sort of Nix, N/libutil/include/nix/util/sort.hh. A comparator that is not an order shows which algorithm sorts, and
//! the order of its calls, so this must make the same comparisons.

/// Smaller ranges get an insertion sort.
const SMALL: usize = 16;

/// `less(a, b)` tells whether `a` comes before `b`. The first error ends the sort.
pub fn peeksort<T: Copy, E>(items: &mut [T], less: impl FnMut(T, T) -> Result<bool, E>) -> Result<(), E> {
    let n = items.len();
    let mut sort = Sort { buffer: items.to_vec(), items, less };
    match n {
        0 | 1 => Ok(()),
        2 => {
            if sort.is_less(1, 0)? {
                sort.items.swap(0, 1);
            }
            Ok(())
        }
        _ => sort.range(0, n, 0, n),
    }
}

struct Sort<'i, T, F> {
    items: &'i mut [T],
    buffer: Vec<T>,
    less: F,
}

impl<T: Copy, E, F: FnMut(T, T) -> Result<bool, E>> Sort<'_, T, F> {
    fn is_less(&mut self, a: usize, b: usize) -> Result<bool, E> {
        (self.less)(self.items[a], self.items[b])
    }

    /// Sorts `begin..end`. `begin..left_end` and `right_start..end` are sorted.
    fn range(&mut self, begin: usize, end: usize, left_end: usize, right_start: usize) -> Result<(), E> {
        if left_end == end || right_start == begin {
            return Ok(());
        }
        if end - begin <= SMALL {
            return self.insert_each(begin, end);
        }
        let middle = begin + (end - begin) / 2;
        if middle <= left_end {
            self.range(left_end, end, left_end + 1, right_start)?;
            return self.merge(begin, left_end, end);
        }
        if middle >= right_start {
            self.range(begin, right_start, left_end, right_start - 1)?;
            return self.merge(begin, right_start, end);
        }
        // The run that has the item before the middle.
        let falls = self.is_less(middle, middle - 1)?;
        let start = self.run_start(left_end, middle, falls)?;
        let stop = self.run_end(middle - 1, right_start, falls)?;
        if falls {
            self.items[start..stop].reverse();
        }
        if start == begin && stop == end {
            return Ok(());
        }
        if middle - start < stop - middle {
            self.range(begin, start, left_end, start.wrapping_sub(1))?;
            self.range(start, end, stop, right_start)?;
            self.merge(begin, start, end)
        } else {
            self.range(begin, stop, left_end, start)?;
            self.range(stop, end, stop + 1, right_start)?;
            self.merge(begin, stop, end)
        }
    }

    fn insert_each(&mut self, begin: usize, end: usize) -> Result<(), E> {
        for current in begin + 1..end {
            let mut at = current;
            while at != begin && self.is_less(at, at - 1)? {
                self.items.swap(at, at - 1);
                at -= 1;
            }
        }
        Ok(())
    }

    /// The start of the run that ends at `end`. It goes back to `begin` at most.
    fn run_start(&mut self, begin: usize, mut end: usize, falls: bool) -> Result<usize, E> {
        while end - 1 > begin && self.is_less(end - 1, end - 2)? == falls {
            end -= 1;
        }
        Ok(end - 1)
    }

    /// The end of the run that starts at `begin`.
    fn run_end(&mut self, mut begin: usize, end: usize, falls: bool) -> Result<usize, E> {
        while begin + 1 != end && self.is_less(begin + 1, begin)? == falls {
            begin += 1;
        }
        Ok(begin + 1)
    }

    fn merge(&mut self, begin: usize, middle: usize, end: usize) -> Result<(), E> {
        let (left_end, right_end) = (middle - begin, end - begin);
        self.buffer[..right_end].copy_from_slice(&self.items[begin..end]);
        let (mut left, mut right, mut to) = (0, left_end, begin);
        while left != left_end && right != right_end {
            let take_right = (self.less)(self.buffer[right], self.buffer[left])?;
            let from = if take_right { &mut right } else { &mut left };
            self.items[to] = self.buffer[*from];
            *from += 1;
            to += 1;
        }
        self.items[to..][..left_end - left].copy_from_slice(&self.buffer[left..left_end]);
        to += left_end - left;
        self.items[to..][..right_end - right].copy_from_slice(&self.buffer[right..right_end]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::peeksort;
    use crate::testing::Random;

    #[test]
    fn sorts_and_keeps_the_order_of_equal_items() {
        let mut random = Random::new(3);
        for n in 0..200 {
            for keys in [2, 10, 1000] {
                let mut items: Vec<(u32, u32)> = (0..n).map(|i| (random.below(keys), i)).collect();
                if n % 3 == 0 {
                    items[..n as usize / 2].sort_unstable();
                }
                let mut expected = items.clone();
                expected.sort_by_key(|item| item.0);
                let result: Result<(), ()> = peeksort(&mut items, |a, b| Ok(a.0 < b.0));
                assert_eq!((result, items), (Ok(()), expected));
            }
        }
    }

    #[test]
    fn no_order() {
        let mut items = [1, 2, 3];
        let result: Result<(), ()> = peeksort(&mut items, |_, _| Ok(true));
        assert_eq!((result, items), (Ok(()), [3, 2, 1]));
        assert_eq!(peeksort(&mut items, |_, _| Err("stop")), Err("stop"));
    }
}
