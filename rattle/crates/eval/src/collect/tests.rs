use super::*;
use crate::ctx::Union;
use crate::testing::{check_heap, eval, eval_as_program, many, vm_with};
use crate::vm::Options;

/// Loops of native code and of the code of the evaluator, with values that live and values that die.
const PROGRAMS: [&str; 13] = [
    "builtins.foldl' (a: i: a + toString i) \"\" (builtins.genList (i: i) 300)",
    "let go = n: s: if n == 0 then s else go (n - 1) (s // { ${toString n} = [ n s.a ]; }); in go 60 { a = 1; }",
    "builtins.sort (a: b: a.k < b.k) (builtins.genList (i: { k = builtins.bitAnd (i * 7) 31; v = [ i ]; }) 100)",
    "map (e: e.key) (builtins.genericClosure { startSet = [ { key = 1; } ]; operator = e: if e.key > 200 then [ ] else [ { key = e.key * 2; } { key = e.key * 3; } ]; })",
    "let xs = [ 1 ] ++ map (x: x * 2) (builtins.genList (i: builtins.elemAt xs i) 20); in xs",
    "builtins.zipAttrsWith (n: vs: builtins.foldl' builtins.add 0 vs) (builtins.genList (i: { a = i; \"b${toString (i / 9)}\" = i; }) 50)",
    "let f = { a, b ? a + 1, ... }@args: [ a b (builtins.attrNames args) ]; in map (i: f { a = i; c = i; }) [ 1 2 3 ]",
    "builtins.tryEval (builtins.deepSeq (map (i: if i == 40 then throw \"x\" else [ i ]) (builtins.genList (i: i) 50)) 1)",
    // Buffers that grow at both ends, and views of their parts, which live longer than the buffer or the original text.
    "let grow = b: n: builtins.foldl' (l: i: if i / 3 * 3 == i then [ i ] ++ l else l ++ [ [ n i ] ]) b (builtins.genList (i: i) 90);
      base = grow [ 0 ] 1; drop = n: l: if n == 0 then l else drop (n - 1) (builtins.tail l); in [ (grow base 2) (grow base 3) (drop 80 base) (drop 70 (grow base 4)) ]",
    "let grow = b: n: builtins.foldl' (s: i: s + toString (n * i) + \"-\") b (builtins.genList (i: i) 120); base = grow (builtins.toFile \"x\" \"\") 1;
      part = s: builtins.genList (i: builtins.substring (i * 9) (i * 11) s) 20; in [ (grow base 2) (grow base 3) (part base) (part (grow base 4)) ]",
    "let front = n: builtins.foldl' (s: i: \"${toString (n * i)}-\" + s) \"\" (builtins.genList (i: i) 120); tail = s: if s == \"\" then [ ] else [ s ] ++ tail (builtins.substring 40 100000 s);
      in [ (front 1) (tail (front 7)) (builtins.split \"(-[0-9]4)\" (front 3)) ]",
    // A long text that `concatStringsSep` keeps while it makes the texts after it.
    "let long = n: builtins.concatStringsSep \"\" (builtins.genList (i: toString (n + i)) 600); in
      map (n: builtins.concatStringsSep \"-\" [ (toString n) (long n) (toString (builtins.stringLength (long 1))) (toString [ n (n + 1) ]) ]) [ 1 2 3 ]",
    "builtins.mapAttrs (n: v: builtins.concatStringsSep n v) (builtins.groupBy (s: builtins.substring 0 1 s) (map toString (builtins.genList (i: i) 40)))",
];

/// Its first result makes most of the others. The names say what they need of each other.
const RESULTS: &str = "let
    work = i: builtins.foldl' (a: b: a + b) i (builtins.genList (x: x) 50);
    xs = builtins.genList (i: { v = if i == 0 then work 0 else 1 + (builtins.elemAt xs (i - 1)).v; }) 30;
    f = x: x + work 1; left = [ f ]; right = [ f ];
    file = import <nix/derivation-internal.nix>;
    drv = n: derivation { name = \"n${toString n}\"; system = \"s\"; builder = \"/b\"; needs = if n == 0 then null else drv (n - 1); };
  in {
    all = map (x: x.v) xs; last = (builtins.elemAt xs 29).v; same = left == right; mapped = builtins.mapAttrs (n: v: v + 1) (builtins.elemAt xs 9);
    d1 = drv 3; d2 = drv 3; d3 = (drv 2).drvPath; z = left == right; nested.a = { b = work 5; c = [ (work 6) xs ]; }; names = builtins.attrNames (drv 1);
  }";

fn stress(count: u32) -> Options {
    Options { collect_stress: count, ..Options::default() }
}

/// The JSON of an expression, with the numbers of collections, returns and messages.
fn json(options: Options, expression: &str) -> (String, u64, u64, usize) {
    let (_lock, mut vm) = vm_with(options);
    let messages = crate::builtins::messages::count();
    let cell = vm.eval_text(expression.as_bytes(), b"/");
    let value = vm.forced(cell).expect("a value");
    let mut out = Vec::new();
    vm.print_json(value, Place::Unknown, true, &mut out, &mut Union::default()).expect("a text");
    check_heap(&vm);
    let messages = crate::builtins::messages::count() - messages;
    (String::from_utf8(out).expect("a text"), vm.collections(), vm.returns(), messages)
}

#[test]
fn collections_change_no_value() {
    for program in PROGRAMS {
        let expected = eval(&format!("builtins.toJSON ({program})"));
        for count in [1, 2, 3, 7] {
            let (_lock, mut vm) = vm_with(stress(count));
            let cell = vm.eval_text(format!("builtins.toJSON ({program})").as_bytes(), b"/");
            let mut out = Vec::new();
            let value = vm.forced(cell).expect("a value");
            vm.print(value, &mut out).expect("a text");
            check_heap(&vm);
            assert_eq!(String::from_utf8_lossy(&out), expected, "{count} {program}");
            assert!(vm.collections() > 0, "{count} {program}");
        }
    }
}

#[test]
fn collections_with_helpers_change_no_value() {
    for program in PROGRAMS {
        let text = format!("builtins.toJSON ({program})");
        let expected = eval(&text);
        for count in [1, 7] {
            let options = Options { threads: many(4), ..stress(count) };
            assert_eq!(eval_as_program(options, &text, true), expected, "{count} {program}");
        }
    }
}

#[test]
fn results_are_equal_after_a_way_back() {
    let (expected, ..) = json(Options::default(), RESULTS);
    for count in [1, 5, 50] {
        let (text, collections, returns, _) = json(stress(count), RESULTS);
        assert_eq!(text, expected);
        assert!(collections > 0 && returns > 3, "{collections} collections, {returns} returns");
    }
}

#[test]
fn a_message_comes_once() {
    let program = "let x = builtins.trace \"once\" 1; in builtins.genList (i: x + i) 40";
    let (text, _, returns, messages) = json(stress(1), program);
    assert!(text.starts_with("[1,2,3,"));
    assert_eq!(messages, 1);
    assert!(returns > 3);
}

/// The program asks for one attribute after the other.
#[test]
fn handles_stay_between_questions() {
    let (_lock, mut vm) = vm_with(stress(1));
    let cell = vm.eval_text(
        b"let big = i: builtins.genList (x: x * i) 100; in { a = big 1; b = big 2; c = { d = big 3; }; }",
        b"/",
    );
    let root = vm.forced(cell).expect("a set");
    let root = vm.hold(root);
    let mut results = Results::default();
    for _ in 0..20 {
        for (name, expected) in [("a", 99), ("b", 198), ("a", 99)] {
            let name = vm.name_of(name.as_bytes());
            let list = vm.get(vm.held(root), name).expect("an attribute");
            let list = vm.forced(list).expect("a list");
            let last = vm.forced(vm.heap.item(list, 99)).expect("a number");
            assert_eq!(vm.heap.as_int(last), Some(expected));
            vm.between_results(Caller::Program, &mut results, &mut Vec::new());
        }
    }
    vm.end_results(&mut results);
    vm.drop_handle(root);
    assert!(vm.returns() > 10);
}
