//! Builtins without a name in the language: values, functions and builtins of the host.
//!
//! A builtin of the host is a call of one of these with its name as the first argument. Errors and texts show that name.

use super::{Answer, Args, BUILTINS, builtins, short_name, word_of};
use crate::collect::Caller;
use crate::error::{Place, calling_builtin};
use crate::host::{HostBuiltin, parts_ahead};
use crate::vm::Vm;
use crate::word::*;

builtins! {
    "hostValue" 1 Cell |vm: &mut Vm, a| { let number = number(vm, a); vm.force_host(number) };
    "hostFunction" 2 Cell |vm: &mut Vm, a| { let number = number(vm, a); vm.call_host(number, vm.arg(a, 1)) };
    "hostBuiltin1" 2 Cell run::<1>;
    "hostBuiltin2" 3 Cell run::<2>;
    "hostBuiltin3" 4 Cell run::<3>;
    "hostBuiltin4" 5 Cell run::<4>;
    "hostBuiltin5" 6 Cell run::<5>;
    "hostBuiltin6" 7 Cell run::<6>;
    "hostBuiltin7" 8 Cell run::<7>;
    "hostBuiltin8" 9 Cell run::<8>;
    "aheadIsEqual" 2 Cell is_equal_ahead;
    "aheadIsLikeItself" 1 Cell is_like_itself_ahead;
    "aheadIsDeep" 1 Cell is_deep_ahead;
    "aheadParts" 2 Cell |vm: &mut Vm, a| { parts_ahead(vm, vm.arg(a, 0), vm.arg(a, 1)).map(|()| TRUE) };
    "aheadPart" 2 Cell part_ahead;
}

const NAMED: &str = "hostBuiltin";

/// Their effects belong to Nix. In pure evaluation, `getEnv` has none.
const OF_NIX: [&str; 15] = [
    "exec",
    "fetchClosure",
    "fetchFinalTree",
    "fetchGit",
    "fetchMercurial",
    "fetchTarball",
    "fetchTree",
    "fetchurl",
    "findFile",
    "flakeRefToString",
    "getEnv",
    "getFlake",
    "importNative",
    "outputOf",
    "parseFlakeRef",
];

/// Constants that this evaluator makes itself.
const OWN_CONSTANTS: [&str; 5] = ["builtins", "derivation", "false", "null", "true"];

fn number(vm: &mut Vm, a: Args) -> u64 {
    vm.heap.as_int(vm.arg(a, 0)).expect("a number of the host") as u64
}

fn run<const COUNT: usize>(vm: &mut Vm, a: Args) -> Answer {
    let name = String::from_utf8_lossy(vm.syms.text(word_sym(vm.arg(a, 0)))).into_owned();
    let arguments: [Word; COUNT] = std::array::from_fn(|i| vm.arg(a, i as u32 + 1));
    let answer = match &name[..] {
        "findFile" => vm.file_of_host(arguments[0], arguments[1]),
        "getEnv" => vm.variable_of_host(arguments[0]),
        _ => vm.host_builtin(&name, &arguments),
    };
    answer.inspect_err(|_| vm.trace_at(calling_builtin(&name), Place::Caller))
}

/// Whether no text shows this builtin itself.
pub(crate) fn is_nameless(builtin: &str) -> bool {
    builtin.starts_with("host") || builtin.starts_with("ahead")
}

/// For `Vm::settle`: `==` for two cells.
fn is_equal_ahead(vm: &mut Vm, a: Args) -> Answer {
    let is_equal = vm.cell_eq(vm.arg(a, 0), vm.arg(a, 1))?;
    Ok(if is_equal { TRUE } else { FALSE })
}

/// For `Vm::settle`: `==` for two cells with this value, which is there.
fn is_like_itself_ahead(vm: &mut Vm, a: Args) -> Answer {
    let is_equal = vm.objects_eq(vm.arg(a, 0), vm.arg(a, 0), Caller::Any)?;
    Ok(if is_equal { TRUE } else { FALSE })
}

/// For `Vm::settle`: `deepSeq`.
fn is_deep_ahead(vm: &mut Vm, a: Args) -> Answer {
    vm.deep(vm.arg(a, 0))?;
    Ok(TRUE)
}

/// For `soon` of the host: goes through these attributes. Nobody but the helpers has the result, so what is not there is null.
fn part_ahead(vm: &mut Vm, a: Args) -> Answer {
    let mut value = vm.forced(vm.arg(a, 1))?;
    for i in 0..vm.length(vm.arg(a, 0)) {
        let name = word_sym(vm.heap.item(vm.arg(a, 0), i));
        if !vm.is_set(value) {
            return Ok(NULL);
        }
        let Some(cell) = vm.get(value, name) else { return Ok(NULL) };
        value = vm.forced(cell)?;
    }
    Ok(value)
}

/// Whether this value is a builtin of the host that waits for its name.
pub(crate) fn is_of_host(f: Word) -> bool {
    is_builtin(f) && BUILTINS[(f - FIRST_BUILTIN) as usize].name.starts_with(NAMED)
}

/// Whether this evaluator makes the value of this name itself.
pub(super) fn is_own_constant(name: &str) -> bool {
    OWN_CONSTANTS.contains(&name)
}

impl Vm {
    /// The value of a builtin that is a function.
    pub(super) fn function_for(&mut self, builtin: &HostBuiltin) -> Word {
        let HostBuiltin { name, arity, is_external, .. } = builtin;
        let is_of_nix = *is_external || OF_NIX.contains(&&name[..]) && !(name == "getEnv" && self.options.pure);
        let own = word_of(|own| short_name(own.name) == name && own.arity as u32 == *arity && !is_nameless(own.name));
        if let Some(own) = own.filter(|_| !is_of_nix) {
            return own;
        }
        let function = word_of(|own| own.name == format!("{NAMED}{arity}"));
        let function = function.unwrap_or_else(|| panic!("the builtin '{name}' has {arity} arguments"));
        let name = sym_word(self.syms.intern(name.as_bytes()));
        self.heap.partial(function, &[name])
    }
}
