//! Numbers.

use super::{Answer, Args, builtins};
use crate::collect::Caller;
use crate::error::{Class, Failed, Msg};
use crate::ops::Arith;
use crate::vm::Vm;
use crate::word::*;

builtins! {
    "__ceil" 1 Value |vm: &mut Vm, a| {
        round(vm, a, f64::ceil, "while evaluating the first argument passed to builtins.ceil")
    };
    "__floor" 1 Value |vm: &mut Vm, a| {
        round(vm, a, f64::floor, "while evaluating the first argument passed to builtins.floor")
    };
    "__add" 2 Cell |vm: &mut Vm, a| arith(vm, a, Arith::Add);
    "__sub" 2 Cell |vm: &mut Vm, a| arith(vm, a, Arith::Sub);
    "__mul" 2 Cell |vm: &mut Vm, a| arith(vm, a, Arith::Mul);
    "__div" 2 Cell |vm: &mut Vm, a| arith(vm, a, Arith::Div);
    "__bitAnd" 2 Cell |vm: &mut Vm, a| bits(vm, a, &AND, |x, y| x & y);
    "__bitOr" 2 Cell |vm: &mut Vm, a| bits(vm, a, &OR, |x, y| x | y);
    "__bitXor" 2 Cell |vm: &mut Vm, a| bits(vm, a, &XOR, |x, y| x ^ y);
    "__lessThan" 2 Cell less_than;
}

fn both(vm: &mut Vm, a: Args) -> Result<(Word, Word), Failed> {
    let mut x = vm.ready_value(Caller::Builtin(a), vm.arg(a, 0), &mut [])?;
    let y = vm.ready_value(Caller::Builtin(a), vm.arg(a, 1), &mut [&mut x])?;
    Ok((x, y))
}

fn arith(vm: &mut Vm, a: Args, op: Arith) -> Answer {
    let (x, y) = both(vm, a)?;
    match vm.arith(op, x, y) {
        ERR => Err(Failed),
        value => Ok(value),
    }
}

const AND: [&str; 2] = [
    "while evaluating the first argument passed to builtins.bitAnd",
    "while evaluating the second argument passed to builtins.bitAnd",
];
const OR: [&str; 2] = [
    "while evaluating the first argument passed to builtins.bitOr",
    "while evaluating the second argument passed to builtins.bitOr",
];
const XOR: [&str; 2] = [
    "while evaluating the first argument passed to builtins.bitXor",
    "while evaluating the second argument passed to builtins.bitXor",
];

fn bits(vm: &mut Vm, a: Args, why: &[&str; 2], op: fn(i64, i64) -> i64) -> Answer {
    let x = vm.need_arg(a, 0, &mut [], Vm::need_int, why[0])?;
    let y = vm.need_arg(a, 1, &mut [], Vm::need_int, why[1])?;
    Ok(vm.heap.int(op(x, y)))
}

fn less_than(vm: &mut Vm, a: Args) -> Answer {
    let (x, y) = both(vm, a)?;
    Ok(bool_word(vm.less(x, y)?))
}

/// Nix goes through a float for an integer, too, and fails if that changes it.
fn round(vm: &mut Vm, a: Args, how: fn(f64) -> f64, why: &str) -> Answer {
    let value = vm.arg(a, 0);
    let Some(number) = vm.heap.as_number(value) else {
        vm.fail_cell_type("a float", value);
        return vm.explain(Err(Failed), why);
    };
    let rounded = how(number);
    let limit = -(i64::MIN as f64);
    let fits = (-limit..limit).contains(&rounded);
    let msg = match vm.heap.as_int(value) {
        None if fits => return Ok(vm.heap.int(rounded as i64)),
        None => {
            let number = crate::print::short_float(number);
            Msg::new("NixFloat argument ").shown(number).text(" is not in the range of NixInt")
        }
        Some(i) if fits && rounded as i64 == i => return Ok(value),
        Some(i) => {
            let msg = Msg::new("Due to a bug (see https://github.com/NixOS/nix/issues/12899)");
            let msg = if fits {
                let why = " a loss of precision occurred in previous Nix versions because the NixInt argument ";
                msg.text(why).shown(i).text(" was rounded to ").shown(rounded as i64).text(".")
            } else {
                msg.text(" the NixInt argument ").shown(i).text(" caused undefined behavior in previous Nix versions.")
            };
            msg.text("\n\tFuture Nix versions might implement the correct behavior.")
        }
    };
    Err(vm.failed(Class::Eval, msg))
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn numbers() {
        for (expression, expected) in [
            ("builtins.ceil 1.2", "2"),
            ("builtins.floor (-1.2)", "-2"),
            ("builtins.floor 7", "7"),
            ("builtins.ceil 1.0e30", "error: NixFloat argument 1e+30 is not in the range of NixInt"),
            ("builtins.bitXor 6 3", "5"),
            ("builtins.add 1 2.5", "3.5"),
            ("builtins.lessThan 1 2", "true"),
            ("builtins.bitAnd 1 1.0", "error: expected an integer but found a float: 1"),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }
}
