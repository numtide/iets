//! Small protocols between two threads, for Miri: it gives an atomic read each value that the memory model allows. An x86-64
//! processor never shows most of these.

use super::*;
use crate::table::{NumberMap, Numbers, Table};
use crate::testing::{many, vm_with};
use crate::vm::Options;

const fn rounds(count: u32) -> u32 {
    if cfg!(miri) { 12 } else { count }
}

/// The helper goes to sleep at the time when the next task comes. If both miss what the other one did, nobody ever wakes.
#[test]
fn a_new_task_wakes_a_helper() {
    let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
    let team = &mut vm.par.team;
    let (mut helper, done) = (team.again(1), Parker::new());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut turn = helper.sleep_idle(None);
            while let Some(area) = turn {
                while helper.take().is_some() {
                    done.wake();
                }
                turn = helper.sleep_idle(Some(area));
            }
        });
        for i in 0..rounds(20_000) {
            team.push(Task::new(How::Value, 1, i..i + 1));
            done.sleep();
        }
        team.signs.parkers[1].wake();
    });
}

#[test]
fn a_key_comes_with_its_value() {
    let (_lock, _vm) = vm_with(Options { threads: many(2), ..Options::default() });
    let mut map = Shared::new(NumberMap::new(4));
    let reader = map.again(1);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            for key in 0..rounds(20_000) {
                while reader.get(key as u64).inspect(|&value| assert_eq!(value, key + 1)).is_none() {
                    std::hint::spin_loop();
                }
            }
        });
        for key in 0..rounds(20_000) {
            let _lock = map.lock();
            map.insert(key as u64, key + 1);
        }
    });
}

#[test]
fn a_number_comes_with_its_thing() {
    let (_lock, _vm) = vm_with(Options { threads: many(2), ..Options::default() });
    let hash = |thing: u32| thing.wrapping_mul(0x9E37_79B1);
    let mut all = Shared::new((Table::shared("test table", 1 << 16, 0), Numbers::new(4)));
    let reader = all.again(1);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            for thing in 0..rounds(20_000) {
                while reader.1.find(hash(thing), |number| reader.0.get(number) == thing).is_err() {
                    std::hint::spin_loop();
                }
            }
        });
        for thing in 0..rounds(20_000) {
            let _lock = all.lock();
            let all = &mut *all;
            let number = all.0.push(thing);
            let slot = all.1.find(hash(thing), |number| all.0.get(number) == thing).expect_err("a new thing");
            all.1.add(slot, number, |number| hash(all.0.get(number)));
        }
    });
}

/// What one thread writes and another one reads through a word, many times on the processor itself. The writer has to wait for the lines
/// of an object, because the reader had them in the last round, but not for those of the words. So without an order, the word comes first.
mod real {
    use super::*;
    use crate::par::{self, wait_until};
    // Miri does not know accesses of two sizes at one place, so it leaves out two of these tests.
    use std::sync::atomic::fence;

    const COUNT: usize = if cfg!(miri) { 8 } else { 1 << 12 };
    const ROUNDS: u32 = if cfg!(miri) { 2 } else { 400 };
    /// The words of an object: two lines of a processor with lines of 128 bytes.
    const SIZE: usize = 64;

    struct Places(Vec<u64>, Vec<u32>);
    // SAFETY: the tests say who writes what.
    unsafe impl Sync for Places {}

    impl Places {
        fn new() -> Places {
            Places(vec![0; COUNT + 16], vec![0; COUNT * SIZE])
        }
        fn word(&self, i: usize) -> *mut u32 {
            self.0.as_ptr().wrapping_add(i) as *mut u32
        }
        fn object(&self, i: usize) -> *mut u32 {
            self.1.as_ptr().wrapping_add(i * SIZE) as *mut u32
        }
    }

    /// `send` makes a word say `value`, and `get` gives it, or 0. The result is how many objects were not complete.
    fn lost(send: impl Fn(*mut u32, u32) + Sync, get: impl Fn(*const u32) -> u32 + Sync) -> u32 {
        let places = Places::new();
        let (start, end) = (AtomicU32::new(0), AtomicU32::new(0));
        let mut lost = 0;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for round in 1..=ROUNDS {
                    wait_until(|| start.load(Ordering::SeqCst) == round);
                    for i in 0..COUNT {
                        let object = places.object(i);
                        // SAFETY: the reader looks at this object only after the word.
                        unsafe {
                            object.write_volatile(round);
                            object.add(SIZE - 1).write_volatile(round);
                        }
                        send(places.word(i), round);
                    }
                    end.store(round, Ordering::SeqCst);
                }
            });
            for round in 1..=ROUNDS {
                start.store(round, Ordering::SeqCst);
                for i in 0..COUNT {
                    // From the last word of a line on: the writer has the line then, and writes its words fast.
                    let i = i ^ 7;
                    wait_until(|| get(places.word(i)) == round);
                    let object = places.object(i);
                    // SAFETY: the writer has published it.
                    let found = unsafe { [object.add(SIZE - 1).read_volatile(), object.read_volatile()] };
                    lost += u32::from(found != [round; 2]);
                }
                wait_until(|| end.load(Ordering::SeqCst) == round);
                for i in 0..COUNT {
                    // SAFETY: the writer waits.
                    unsafe { *places.word(i) = 0 };
                }
                fence(Ordering::SeqCst);
            }
        });
        lost
    }

    fn low(word: *const u32) -> u32 {
        unsafe { par::read_both(word) as u32 }
    }

    #[test]
    fn a_published_word() {
        let send = |word, value| unsafe { par::publish(word, value) };
        assert_eq!(lost(send, |word| unsafe { par::read(word) }), 0);
    }

    #[test]
    fn two_published_words() {
        assert_eq!(lost(|word, value| unsafe { par::publish_both(word, value as u64) }, low), 0);
    }

    #[test]
    fn a_published_address() {
        let send = |word: *mut u32, value: u32| unsafe {
            par::publish_address(word.cast::<*mut u8>(), std::ptr::without_provenance_mut(value as usize))
        };
        let get = |word: *const u32| unsafe { par::read_address(word.cast::<*mut u8>()).addr() as u32 };
        assert_eq!(lost(send, get), 0);
    }

    #[test]
    fn the_end_of_a_thunk_of_the_main_thread() {
        assert_eq!(lost(|word, value| _ = unsafe { par::swap_both(word, value as u64) }, low), 0);
    }

    #[test]
    fn the_end_of_a_thunk_of_a_helper() {
        assert_eq!(lost(|word, value| assert!(unsafe { par::change_both(word, 0, value as u64) }), low), 0);
    }

    #[test]
    fn a_slot_that_gets_its_cell() {
        let (_lock, _vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let send = |word, value| _ = unsafe { par::replace(word, 0, value) };
        assert_eq!(lost(send, |word| unsafe { par::read(word) }), 0);
    }

    /// The numbers lie far from the lock, and each thread changes some of them.
    #[test]
    fn what_a_lock_protects() {
        const THREADS: u32 = 3;
        const TIMES: u32 = if cfg!(miri) { 12 } else { 300_000 };
        let (_lock, _vm) = vm_with(Options { threads: many(4), ..Options::default() });
        let table = Shared::new(vec![0u64; 1 << 10]);
        std::thread::scope(|scope| {
            for thread in 1..=THREADS {
                let mut table = table.again(thread);
                scope.spawn(move || {
                    for i in 0..TIMES as usize {
                        let _lock = table.lock();
                        let place = i % 4 * 64;
                        table[place + 512] += 1;
                        table[place] += 1;
                    }
                });
            }
        });
        assert_eq!(table.iter().sum::<u64>(), 2 * (THREADS * TIMES) as u64);
    }

    /// A helper ends a thunk, and another thread asks it for a signal at the same time. The states have 32 bits, and the end 64.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_question_or_the_end() {
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let thunks: Vec<Word> = (0..COUNT).map(|_| vm.heap.new_thunk(1 << 2 | state::CODE, 7)).collect();
        let [start, end, asked, seen] = [const { AtomicU32::new(0) }; 4];
        const BUSY: u32 = 5 << 2 | state::BUSY | 1 << par::OWNER_SHIFT;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for round in 1..=ROUNDS {
                    wait_until(|| start.load(Ordering::SeqCst) == round);
                    for &thunk in &thunks {
                        let done = state::DONE as u64 | (round as u64) << 32;
                        let before = unsafe { par::swap_both(at(thunk), done) };
                        seen.fetch_add((before as u32 & WAITED != 0) as u32, Ordering::Relaxed);
                    }
                    end.store(round, Ordering::SeqCst);
                }
            });
            for round in 1..=ROUNDS {
                for &thunk in &thunks {
                    unsafe { *(at(thunk) as *mut u64) = BUSY as u64 | 7 << 32 };
                }
                start.store(round, Ordering::SeqCst);
                for &thunk in &thunks {
                    asked.fetch_add(ask_owner(thunk) as u32, Ordering::Relaxed);
                    let both = unsafe { par::read_both(at(thunk)) };
                    let [state, value] = [both as u32, (both >> 32) as u32];
                    assert!(is_busy(state) && value == 7 || state == state::DONE && value == round, "{both:x}");
                }
                wait_until(|| end.load(Ordering::SeqCst) == round);
            }
        });
        assert!(asked.load(Ordering::SeqCst) > 0, "never at the same time");
        assert_eq!(asked.into_inner(), seen.into_inner());
    }

    /// The main thread takes the height away with a write of 32 bits. Who sees that also sees the value beside it.
    #[test]
    #[cfg_attr(miri, ignore)]
    fn half_of_a_thunk_that_is_done() {
        let places = Places::new();
        let turn = AtomicU32::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for round in 1..=ROUNDS {
                    wait_until(|| turn.load(Ordering::SeqCst) == 3 * round - 2);
                    for i in 0..COUNT {
                        assert!(unsafe { par::change_both(places.word(i), 0, 1 << 3 | 1 | (round as u64) << 32) });
                    }
                }
            });
            scope.spawn(|| {
                for round in 1..=ROUNDS {
                    wait_until(|| turn.load(Ordering::SeqCst) == 3 * round - 2);
                    for i in 0..COUNT {
                        wait_until(|| unsafe { par::read(places.word(i)) } != 0);
                        unsafe { par::publish(places.word(i), 1) };
                    }
                    turn.store(3 * round - 1, Ordering::SeqCst);
                }
            });
            for round in 1..=ROUNDS {
                turn.store(3 * round - 2, Ordering::SeqCst);
                for i in 0..COUNT {
                    loop {
                        let both = unsafe { par::read_both(places.word(i)) };
                        assert_eq!(both as u32 != 0, both >> 32 != 0, "{both:x}");
                        if both as u32 == 1 {
                            assert_eq!(both >> 32, round as u64);
                            break;
                        }
                    }
                }
                wait_until(|| turn.load(Ordering::SeqCst) == 3 * round - 1);
                (0..COUNT).for_each(|i| unsafe { *(places.word(i) as *mut u64) = 0 });
            }
        });
    }
}
