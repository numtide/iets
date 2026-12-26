//! The processors that share the L3 cache with the current one.

const WORDS: usize = 16;

/// Some of the processors that a thread may use.
#[derive(Clone, Copy, Debug)]
pub struct Processors {
    /// One bit for each.
    set: [u64; WORDS],
    pub count: usize,
}

const _: () = assert!(size_of::<libc::cpu_set_t>() == size_of::<[u64; WORDS]>());

impl Processors {
    /// Those with the L3 cache of the processor that runs this thread now. `None` if this thread may use no others, or if the
    /// system does not tell.
    pub fn near() -> Option<Processors> {
        let allowed = allowed()?;
        // SAFETY: it only returns a number.
        let current = unsafe { libc::sched_getcpu() };
        let caches = format!("/sys/devices/system/cpu/cpu{current}/cache");
        let of_cache = |index: usize, name: &str| std::fs::read_to_string(format!("{caches}/index{index}/{name}")).ok();
        // The index is mostly the level.
        let index = (0..4).rev().find(|&index| of_cache(index, "level").is_some_and(|level| level.trim() == "3"))?;
        let mut set = from_list(&of_cache(index, "shared_cpu_list")?)?;
        set.iter_mut().zip(allowed).for_each(|(near, allowed)| *near &= allowed);
        let count = set.iter().map(|word| word.count_ones() as usize).sum();
        (set != allowed && count > 0).then_some(Processors { set, count })
    }

    /// From now on, this thread and those that it starts run only here.
    pub fn stay(&self) {
        // SAFETY: the set has the size of a `cpu_set_t`. If the system refuses it, the thread is only slower.
        unsafe { libc::sched_setaffinity(0, size_of_val(&self.set), self.set.as_ptr().cast()) };
    }
}

fn allowed() -> Option<[u64; WORDS]> {
    let mut set = [0; WORDS];
    // SAFETY: as in `stay`.
    let status = unsafe { libc::sched_getaffinity(0, size_of_val(&set), set.as_mut_ptr().cast()) };
    (status == 0).then_some(set)
}

/// A list of the kernel, such as `0-7,16-23`.
fn from_list(text: &str) -> Option<[u64; WORDS]> {
    let mut set = [0; WORDS];
    for part in text.trim().split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        for number in first.parse::<usize>().ok()?..=last.parse().ok()? {
            *set.get_mut(number / 64)? |= 1 << (number % 64);
        }
    }
    Some(set)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_lists() {
        let bits = |text: &str| from_list(text).map(|set| set[..2].to_vec());
        assert_eq!(bits("0-7,16-23\n"), Some(vec![0xff_00ff, 0]));
        assert_eq!(bits("3,64"), Some(vec![8, 1]));
        assert_eq!((bits(""), bits("1-"), bits("0-1024")), (None, None, None));
    }

    #[test]
    fn a_thread_stays_near() {
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let Some(near) = Processors::near() else { return };
                assert!(near.count >= 1);
                near.stay();
                assert!(Processors::near().is_none(), "the thread can use only these now");
            });
        });
    }
}
