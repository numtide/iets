//! How long the helpers needed for the cells with the same code. A thread gives no cells away that cost less than the question for
//! a helper: a loop with millions of small lists would be slower with more threads.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

const PLACES: usize = 1 << 16;

/// By the hash of the code. 0: no helper had such a cell yet.
static COSTS: [AtomicU8; PLACES] = [const { AtomicU8::new(0) }; PLACES];
static HAS_COSTS: AtomicBool = AtomicBool::new(false);

/// The largest cost, and that of code that nobody knows. A smaller one says how often a cell needs 64 ns.
pub const HIGH: u32 = u8::MAX as u32;
const UNIT: u32 = 6;
/// What a task has to cost, at least.
pub const LEAST: u32 = 10_000 >> UNIT;
/// What its cells have to cost on average. The main thread needs nearly as long for a value that another processor has made.
pub const LEAST_CELL: u32 = 256 >> UNIT;
/// What a helper takes of a task at one time, at least.
pub const PART: u32 = 40_000 >> UNIT;

fn place(code: u32) -> &'static AtomicU8 {
    &COSTS[(code.wrapping_mul(0x9E37_79B9) >> 16) as usize]
}

/// For new code.
pub fn forget() {
    if HAS_COSTS.swap(false, Ordering::Relaxed) {
        COSTS.iter().for_each(|cost| cost.store(0, Ordering::Relaxed));
    }
}

pub fn cost_of(code: u32) -> u32 {
    match place(code).load(Ordering::Relaxed) {
        0 => HIGH,
        cost => cost as u32,
    }
}

/// A high cost counts at once, and a lower one bit by bit.
pub fn note_cost(code: u32, time: Duration) {
    let place = place(code);
    let new = (time.as_nanos() >> UNIT).clamp(1, HIGH as u128) as u32;
    let old = cost_of(code);
    let next = if new >= old { new } else { old - (old - new).div_ceil(8) };
    if next != place.load(Ordering::Relaxed) as u32 {
        place.store(next as u8, Ordering::Relaxed);
        HAS_COSTS.store(true, Ordering::Relaxed);
    }
}
