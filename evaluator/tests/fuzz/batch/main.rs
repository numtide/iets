//! batch FILE GROUP FIRST MODE    evaluates the programs of FILE from number FIRST on
//!
//! As `oracle.cc`, with the evaluator of this repository in one process. GROUP programs share an evaluator. MODE is `helpers`
//! or `all`, as for `--check`.

use std::io::Write;

use nixeval::check::CheckMode;
use nixeval::ctx::Union;
use nixeval::error::{Class, Failed, Place};
use nixeval::print_xml::Xml;
use nixeval::vm::{Options, Vm};
use nixeval::word::Word;

fn main() {
    let words: Vec<String> = std::env::args().collect();
    let [_, file, group, first, mode] = &words[..] else { panic!("usage: batch FILE GROUP FIRST helpers|all") };
    let text = std::fs::read(file).expect("the programs");
    let (group, first): (usize, usize) = (group.parse().expect("a number"), first.parse().expect("a number"));
    let check = if mode == "all" { CheckMode::All } else { CheckMode::Helpers };
    native::stack::with_stack(1 << 30, move || run(&text, group, first, check));
}

fn run(text: &[u8], group: usize, first: usize, check: CheckMode) {
    let dir = std::env::current_dir().expect("a folder").into_os_string().into_string().expect("a plain name");
    let programs: Vec<&[u8]> = text.split_inclusive(|&c| c == 0).map(|text| &text[..text.len() - 1]).collect();
    let mut kept: Option<Vm> = None;
    let max_call_depth = std::env::var("DEPTH").map_or(1000, |depth| depth.parse().expect("a depth"));
    for (number, program) in programs.iter().enumerate().skip(first) {
        if number % group == 0 {
            kept = None;
        }
        let features = vec!["flakes".to_string()];
        let new = |late| {
            let options = Options { late, check, max_call_depth, features: features.clone(), ..Options::default() };
            Vm::new(options).expect("an evaluator")
        };
        let mut vm = kept.take().unwrap_or_else(|| new(true));
        let mut record = answer(&mut vm, number, program, dir.as_bytes());
        let is_wrong = vm.has_wrong_code();
        if is_wrong {
            drop(vm);
            vm = new(false);
            record = answer(&mut vm, number, program, dir.as_bytes());
        }
        // A file with a wrong text stays an error for all that comes later. `oracle.cc` has the same rule.
        let is_kept = !matches!(vm.error.current.class, Class::Syntax | Class::Undefined) || record[0] == b'=';
        if !is_wrong && is_kept && vm.finish_checks().is_ok() {
            kept = Some(vm);
        }
        record.push(0);
        let mut out = std::io::stdout();
        out.write_all(&record).and_then(|()| out.flush()).expect("standard output");
        std::io::stderr().write_all(b"\0").expect("standard error");
    }
}

fn answer(vm: &mut Vm, number: usize, program: &[u8], dir: &[u8]) -> Vec<u8> {
    let mut out = format!("= {number}\n").into_bytes();
    let result = evaluate(vm, program, dir, &mut out);
    if vm.finish_checks().and(result).is_ok() {
        return out;
    }
    let message = vm.error.current.msg.as_bytes().to_vec();
    let class = vm.error.current.class;
    let mut out = format!("! {number} {} {}\n", name_of(class), message.len()).into_bytes();
    out.extend_from_slice(&message);
    vm.report(&mut out, true);
    out
}

/// The name that `oracle.cc` has for the class. `Plain` is an error that is no `EvalError`.
fn name_of(class: Class) -> String {
    match class {
        Class::Overflow | Class::Library => "Eval".to_string(),
        Class::Io | Class::Usage | Class::Forbidden => "Plain".to_string(),
        class => format!("{class:?}"),
    }
}

fn evaluate(vm: &mut Vm, program: &[u8], dir: &[u8], out: &mut Vec<u8>) -> Result<(), Failed> {
    let cell: Word = vm.eval_text(&program[1..], dir);
    let value = vm.forced(cell)?;
    let mut contexts = Union::default();
    match program[0] {
        b'x' | b'y' => vm.print_xml(value, Xml { strict: program[0] == b'x', location: false }, out, &mut contexts),
        b'j' | b'n' => vm.print_json(value, Place::Unknown, program[0] == b'j', out, &mut contexts),
        format => {
            if format == b's' {
                vm.deep(value)?;
            }
            vm.print(value, out)
        }
    }
}
