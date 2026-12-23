//! Helpers for unit tests.

use std::sync::{Mutex, MutexGuard};

use crate::heap::Heap;
use crate::vm::{Options, Vm};

/// The heap has a fixed address, so only one test at a time can have one.
static HEAP: Mutex<()> = Mutex::new(());

pub type Lock = MutexGuard<'static, ()>;

fn lock() -> Lock {
    HEAP.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Use `let (_lock, mut heap) = heap();`. The last name is dropped first, and the heap must go before the lock.
pub fn heap() -> (Lock, Heap) {
    let lock = lock();
    (lock, Heap::new().expect("a heap"))
}

/// As `heap`.
pub fn vm() -> (Lock, Vm) {
    vm_with(Options::default())
}

pub fn vm_with(options: Options) -> (Lock, Vm) {
    let lock = lock();
    (lock, Vm::new(options).expect("an evaluator"))
}

/// The value of an expression as `nix-instantiate --eval --strict` prints it, or `error: …`.
pub fn eval(expression: &str) -> String {
    eval_with(Options::default(), expression)
}

pub fn eval_with(options: Options, expression: &str) -> String {
    let (_lock, mut vm) = vm_with(options);
    let mut out = Vec::new();
    let value = vm.eval_text(expression.as_bytes(), b"/");
    let printed = vm.deep(value).and_then(|()| {
        let value = vm.force(value);
        vm.print(value, &mut out)
    });
    if printed.is_err() {
        out = [b"error: ", vm.error.current.msg.as_bytes()].concat();
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// As `eval`, with the stack that the program has. A test thread has only a small one.
pub fn eval_deep(expression: &str) -> String {
    let expression = expression.to_string();
    native::stack::with_stack(1 << 30, move || eval(&expression))
}

/// A small generator of numbers. The same seed gives the same numbers.
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Random {
        Random(seed)
    }

    pub fn below(&mut self, end: u32) -> u32 {
        self.0 = self.0.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(0x1405_7B7E_F767_814F);
        ((self.0 >> 32) * end as u64 >> 32) as u32
    }
}
