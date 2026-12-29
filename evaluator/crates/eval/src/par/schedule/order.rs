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
