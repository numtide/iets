//! Types, evaluation order, errors and output.

use std::io::Write;

use super::{Answer, Args, builtins};
use crate::error::{Class, Failed};
use crate::ops::Coerce;
use crate::sym;
use crate::vm::Vm;
use crate::word::*;

builtins! {
    "break" 1 Value break_;
    "abort" 1 Value abort;
    "throw" 1 Value throw;
    "__addErrorContext" 2 Context handled_by_the_loop;
    "__tryEval" 1 Try handled_by_the_loop;
    "__seq" 2 Cell seq;
    "__deepSeq" 2 Cell deep_seq;
    "__trace" 2 Cell trace;
    "__warn" 2 Cell warn;
    "__traceVerbose" 2 Cell trace_verbose;
    "__typeOf" 1 Value type_of;
    "isNull" 1 Value |vm: &mut Vm, a| answer(vm.arg(a, 0) == NULL);
    "__isFunction" 1 Value |vm: &mut Vm, a| answer(vm.heap.is_function(vm.arg(a, 0)));
    "__isInt" 1 Value |vm: &mut Vm, a| answer(vm.heap.as_int(vm.arg(a, 0)).is_some());
    "__isFloat" 1 Value |vm: &mut Vm, a| answer(vm.heap.as_float(vm.arg(a, 0)).is_some());
    "__isString" 1 Value |vm: &mut Vm, a| answer(vm.heap.is_string(vm.arg(a, 0)));
    "__isBool" 1 Value |vm: &mut Vm, a| answer(matches!(vm.arg(a, 0), TRUE | FALSE));
    "__isPath" 1 Value |vm: &mut Vm, a| answer(vm.heap.as_path(vm.arg(a, 0)).is_some());
    "__isAttrs" 1 Value |vm: &mut Vm, a| answer(vm.is_set(vm.arg(a, 0)));
    "__isList" 1 Value |vm: &mut Vm, a| answer(vm.heap.is_list(vm.arg(a, 0)));
    "__functionArgs" 1 Value function_args;
}

fn answer(yes: bool) -> Answer {
    Ok(bool_word(yes))
}

fn handled_by_the_loop(_: &mut Vm, _: Args) -> Answer {
    unreachable!("see `apply_builtin` in slow.rs")
}

fn break_(vm: &mut Vm, a: Args) -> Answer {
    Ok(vm.arg(a, 0))
}

fn message(vm: &mut Vm, a: Args) -> Result<Vec<u8>, Failed> {
    let (mut text, mut context) = (Vec::new(), 0);
    vm.coerce(vm.arg(a, 0), Coerce::PLAIN, &mut text, &mut context)?;
    Ok(text)
}

fn abort(vm: &mut Vm, a: Args) -> Answer {
    let text = message(vm, a)?;
    let start = "evaluation aborted with the following error message: '";
    Err(vm.failed(Class::Abort, [start.as_bytes(), &text, b"'"].concat()))
}

fn throw(vm: &mut Vm, a: Args) -> Answer {
    let text = message(vm, a)?;
    Err(vm.failed(Class::Throw, text))
}

fn seq(vm: &mut Vm, a: Args) -> Answer {
    vm.forced(vm.arg(a, 0))?;
    Ok(vm.arg(a, 1))
}

fn deep_seq(vm: &mut Vm, a: Args) -> Answer {
    vm.deep(vm.arg(a, 0))?;
    Ok(vm.arg(a, 1))
}

/// Writes one line to stderr. Nobody can use an error of this write.
fn say(start: &str, text: &[u8]) {
    let _ = std::io::stderr().write_all(&[start.as_bytes(), text, b"\n"].concat());
}

fn trace(vm: &mut Vm, a: Args) -> Answer {
    let value = vm.forced(vm.arg(a, 0))?;
    let text = if vm.heap.is_string(value) { vm.text_of(value).to_vec() } else { vm.show_all(value) };
    say("trace: ", &text);
    Ok(vm.arg(a, 1))
}

fn trace_verbose(vm: &mut Vm, a: Args) -> Answer {
    if vm.options.trace_verbose { trace(vm, a) } else { Ok(vm.arg(a, 1)) }
}

/// STAND-IN (team E): Nix has the layout of an error for a text with several lines, and `abort-on-warn`.
fn warn(vm: &mut Vm, a: Args) -> Answer {
    let text = vm.need_string(vm.arg(a, 0))?;
    say("evaluation warning: ", vm.text_of(text));
    Ok(vm.arg(a, 1))
}

fn type_of(vm: &mut Vm, a: Args) -> Answer {
    let value = vm.arg(a, 0);
    let name: &[u8] = match value {
        NULL => b"null",
        TRUE | FALSE => b"bool",
        _ if vm.heap.is_string(value) => b"string",
        _ if vm.is_set(value) => b"set",
        _ if vm.heap.is_list(value) => b"list",
        _ if vm.heap.is_function(value) => b"lambda",
        _ if vm.heap.as_int(value).is_some() => b"int",
        _ if vm.heap.as_path(value).is_some() => b"path",
        _ => b"float",
    };
    Ok(sym_word(vm.syms.intern(name)))
}

fn function_args(vm: &mut Vm, a: Args) -> Answer {
    let function = vm.arg(a, 0);
    if !vm.heap.is_function(function) {
        return Err(vm.failed(Class::Type, "'functionArgs' requires a function"));
    }
    let Some((body, _)) = vm.heap.lambda(function) else { return Ok(EMPTY_SET) };
    let form = vm.code.body(body).form;
    if form == NONE {
        return Ok(EMPTY_SET);
    }
    let form = &vm.code.forms[form as usize];
    let has_default = form.defaults.iter().map(|&default| bool_word(default != NONE));
    let entries: Vec<(Sym, Word)> = form.names.iter().copied().zip(has_default).collect();
    let origin = vm.origin(crate::origin::OriginEntry::Formals(body));
    Ok(vm.set_from(&entries, origin))
}

/// For `Last::Try`: `{ success = …; value = …; }`
impl Vm {
    pub(crate) fn try_result(&mut self, success: bool, value: Word) -> Word {
        let success_name = self.syms.intern(b"success");
        let mut names = [(sym::VALUE, value), (success_name, bool_word(success))];
        self.set_of(&mut names, 0)
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn try_eval() {
        for (expression, expected) in [
            ("builtins.tryEval (throw \"x\")", "{ success = false; value = false; }"),
            ("builtins.tryEval (assert 1 == 2; 3)", "{ success = false; value = false; }"),
            ("builtins.tryEval [ 1 ]", "{ success = true; value = [ 1 ]; }"),
            (
                "(builtins.tryEval (abort \"x\")).value or 1",
                "error: evaluation aborted with the following error message: 'x'",
            ),
            (
                "let t = throw \"x\"; in [ (builtins.tryEval t).success (builtins.tryEval t).success ]",
                "[ false false ]",
            ),
            (
                "(builtins.tryEval ({ a }: a)).value { }",
                "error: function 'anonymous lambda' called without required argument 'a'",
            ),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }

    #[test]
    fn error_context_changes_no_value() {
        assert_eq!(eval("builtins.addErrorContext (throw \"unused\") 5"), "5");
        assert_eq!(eval("builtins.addErrorContext \"while x\" (throw \"y\")"), "error: y");
        assert_eq!(eval("map (builtins.addErrorContext \"x\") [ 1 2 ]"), "[ 1 2 ]");
    }

    #[test]
    fn functions() {
        assert_eq!(eval("builtins.functionArgs ({ b ? 1, a, ... }: a)"), "{ a = false; b = true; }");
        assert_eq!(eval("builtins.functionArgs map"), "{ }");
        assert_eq!(eval("builtins.seq (throw \"a\") 1"), "error: a");
        assert_eq!(eval("builtins.deepSeq { a = [ (throw \"a\") ]; } 1"), "error: a");
    }
}
