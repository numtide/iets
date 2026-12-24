//! The processors that share the L3 cache with the current one.

unsafe extern "C" {
    fn native_near(set: *mut [u64; 16]) -> i32;
    fn native_stay(set: *const [u64; 16]);
}

/// Some of the processors that a thread may use.
#[derive(Clone, Copy, Debug)]
pub struct Processors {
    set: [u64; 16],
    pub count: usize,
}

impl Processors {
    /// Those with the L3 cache of the processor that runs this thread now. `None` if this thread may use no others, or if the
    /// system does not tell.
    pub fn near() -> Option<Processors> {
        let mut set = [0; 16];
        // SAFETY: the C code writes the 128 bytes of a `cpu_set_t`.
        let count = unsafe { native_near(&mut set) } as usize;
        (count > 0).then_some(Processors { set, count })
    }

    /// From now on, this thread and those that it starts run only here.
    pub fn stay(&self) {
        unsafe { native_stay(&self.set) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_stays_near() {
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let Some(near) = Processors::near() else { return };
                assert!(near.count >= 1 && near.count == near.set.iter().map(|word| word.count_ones() as usize).sum());
                near.stay();
                assert!(Processors::near().is_none(), "the thread can use only these now");
            });
        });
    }
}
