//! Functions and values of the host.

use super::{Answer, Args, builtins};
use crate::vm::Vm;

builtins! {
    "callHost" 2 Cell call_host;
    "forceHost" 1 Cell force_host;
}

fn number(vm: &mut Vm, a: Args) -> u64 {
    vm.heap.as_int(vm.arg(a, 0)).expect("a number of the host") as u64
}

fn call_host(vm: &mut Vm, a: Args) -> Answer {
    let number = number(vm, a);
    vm.call_host(number, vm.arg(a, 1))
}

fn force_host(vm: &mut Vm, a: Args) -> Answer {
    let number = number(vm, a);
    vm.force_host(number)
}
