use super::goal::FIRST_REST;
use super::*;
use crate::ctx::Union;
use crate::sys;
use crate::testing::{check_heap, eval, eval_as_program, many, vm_with};
use crate::vm::Options;

/// Loops of native code and of the code of the evaluator, with values that live and values that die.
const PROGRAMS: [&str; 14] = [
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
    // The names of one literal come after each other, and each name makes garbage while the values before it wait.
    "let name = a: b: a + b; long = n: \"${n}${toString 1}\"; in map (i: { ${name \"x\" \"0\"} = name \"a\" \"1\"; ${name \"y\" \"1\"} = [ i ]; ${long \"b\"} = [ (i + 1) ]; ${long \"c\"} = name \"k\" \"2\"; ${long \"d\"} = [ i ]; }) [ 1 2 3 ]",
];

/// Native code that waits for something that makes garbage, at each place where it can wait. `w` is such a call.
const WAITING: &[&str] = &[
    "toJSON { a = w { outPath = w \"x\"; b = w 1; }; c = w { __toString = s: w \"y${w s.d}\"; d = \"z\"; }; e = [ (w 1) (w [ (w 2) ]) ]; }",
    "map (i: toJSON (w { outPath = w { outPath = w \"n${toString i}\"; }; })) [ 1 2 3 ]",
    "\"${w { __toString = s: w \"1\"; }}\"",
    "map (i: \"a${w \"b${toString i}\"}c${w { outPath = w \"/x\"; }}\") [ 1 2 3 ]",
    "map (i: w { outPath = w \"a\"; } + w \"b${toString i}\") [ 1 2 3 ]",
    "map (i: [ (toString (w i)) ([ (w i) { a = w [ i ]; } ] == [ (w i) { a = w [ i ]; } ]) (w \"z\") ]) [ 1 2 3 ]",
    "map (i: (w { a = w i; b = w \"t${toString i}\"; }) == (w { a = w i; b = w \"t${toString i}\"; })) [ 1 2 3 ]",
    "concatMap (i: w [ (w i) (w (i + 1)) ]) (w [ (w 1) (w 2) (w 3) ])",
    "filter (i: w (i > 1)) (w [ (w 1) (w 2) (w 3) ])",
    "[ (any (i: w (i > 5)) (w [ (w 1) (w 2) ])) (all (i: w (i > 0)) (w [ (w 1) (w 2) ])) ]",
    "foldl' (a: i: w { n = w (a.n + i); }) { n = 0; } (w [ (w 1) (w 2) (w 3) ])",
    "sort (a: b: w (a < b)) (w [ (w 3) (w 1) (w 2) (w 5) (w 4) ])",
    "[ (partition (i: w (i > 1)) (w [ (w 1) (w 2) ])) (groupBy (i: w \"g${toString (w (i / 2))}\") (w [ 1 2 3 4 ])) ]",
    "[ (elem (w 7) (w [ (w 1) (w \"x\") (w 7) ])) (elem { a = w 1; } (w [ (w { a = w 2; }) (w { a = w 1; }) ])) ]",
    "map (e: e.key) (genericClosure (w { startSet = w [ (w { key = w 1; }) ]; operator = e: if e.key > 20 then [ ] else w [ (w { key = w (e.key * 2); }) ]; }))",
    "listToAttrs (w (map (i: w { name = w \"n${toString i}\"; value = w i; }) [ 1 2 3 1 ]))",
    "[ (catAttrs (w \"a\") (w [ (w { a = w 1; }) (w { }) (w { a = 2; }) ])) (removeAttrs (w { a = 1; b = 2; c = 3; }) (w [ (w \"a\") (w \"c\") ])) ]",
    "[ (intersectAttrs (w { a = 1; }) (w { a = w 2; b = 3; })) (hasAttr (w \"a\") (w { a = 1; })) (getAttr (w \"a\") (w { a = w 1; })) ]",
    "zipAttrsWith (w (n: vs: w (foldl' (a: b: a + w b) 0 vs))) (w [ (w { a = w 1; }) (w { a = 2; b = 3; }) ])",
    "replaceStrings (w [ (w \"a\") (w \"b\") ]) (w [ (w \"1${w \"-\"}\") (w \"2\") ]) (w \"abcab\")",
    "[ (concatStringsSep (w \",\") (w [ (w \"a\") (w { outPath = w \"b\"; }) (w \"c\") ])) (substring (w 1) (w 2) (w \"abcd\")) ]",
    "[ (match (w \"(a)(b)?\") (w \"ab\")) (split (w \"(x)\") (w \"axbxc\")) (toString (w [ (w 1) (w [ (w { outPath = w \"p\"; }) ]) ])) ]",
    "let s = { a = w 1; b = w [ (w 2) s ]; }; in deepSeq (w s) (seq (w s.a) (w s.a))",
    "[ (elemAt (w [ 1 (w 2) ]) (w 1)) (head (w [ (w 1) ])) (length (w [ 1 2 ])) (attrNames (w { a = 1; })) (tryEval (w (throw (w \"x\")))) ]",
    "map (i: (derivation { name = w \"n${toString i}\"; system = w \"s\"; builder = w \"/b\"; args = w [ (w \"x\") (w { outPath = w \"y\"; }) ]; e = w [ (w 1) (w \"z\") ]; }).drvPath) [ 1 2 3 ]",
    "map (i: (derivation { name = w \"n${toString i}\"; system = w \"s\"; builder = w \"/b\"; __structuredAttrs = w true; e = w { a = w [ (w 1) ]; o.outPath = w \"q\"; }; }).drvPath) [ 1 2 3 ]",
    "map (i: (derivation { name = w \"n${toString i}\"; system = w \"s\"; builder = w \"/b\"; __ignoreNulls = w true; x = w null; outputs = w [ (w \"out\") (w \"dev\") ]; }).dev.outPath) [ 1 2 3 ]",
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
fn collections_change_no_value_for_native_code_that_waits() {
    for program in WAITING {
        let start = "with builtins; let w = v: let old = genList (i: [ i ]) 9; in seq (foldl' (a: b: a + length b) 0 old) v; in ";
        let (program, as_json) = (format!("{start}({program})"), format!("{start}toJSON ({program})"));
        let expected = eval(&as_json);
        assert!(!expected.starts_with("error"), "{expected} {program}");
        for count in [1, 2, 3, 7] {
            let (_lock, mut vm) = vm_with(stress(count));
            let cell = vm.eval_text(as_json.as_bytes(), b"/");
            let value = vm.forced(cell).expect("a value");
            let mut out = Vec::new();
            vm.print(value, &mut out).expect("a text");
            check_heap(&vm);
            assert_eq!(String::from_utf8_lossy(&out), expected, "{count} {program}");
            assert_eq!(vm.collector.most_closed, 1, "only this test is native code with unknown words: {program}");
        }
        let threads = Options { threads: many(4), ..stress(3) };
        assert_eq!(eval_as_program(threads, &as_json, true), expected, "{program}");
        assert_eq!(json(stress(2), &program).0, json(Options::default(), &program).0, "{program}");
    }
}

/// The operations that can free the frame of their own code, with the place of the error in this frame.
#[test]
fn collections_change_no_error_of_an_operation() {
    const START: &str =
        "with builtins; let w = v: let old = genList (i: [ i ]) 9; in seq (foldl' (a: b: a + length b) 0 old) v; in ";
    for operation in [
        "a + { outPath = w (throw a); }",
        "a + { b = 1; }",
        "a + (w { outPath = w { c = a; }; })",
        "\"${a}${{ __toString = s: w (throw a); }}\"",
        "\"${{ outPath = w a.b; }}${a}\"",
        "{ outPath = w (x: a); } + a",
        "(a + { outPath = w a; }) + (a + { outPath = w (x + 1); })",
        "a == \"b\" || { b = w (throw a); } == { b = 1; }",
        "{ b = w a; } < { b = 1; }",
        // The message has the names of the selection up to the one that failed.
        "{ n1.y = { }; }.${b}.${\"y\"}.${\"q${{ outPath = w a.b; }}\"}",
        "{ n1.y = { }; }.${b}.${\"y\"}.${\"q\" + { outPath = w a.b; }}",
    ] {
        // The garbage before the frame lets the frame move, and `b` makes none, so it does so in the middle of the operation.
        let body = format!("let a = w \"n${{toString x}}\"; b = \"n${{toString x}}\"; in {operation}");
        let program = format!("{START}map (i: let v = w (w i); in seq v ((x: {body}) v)) [ 1 2 ]");
        let report = |options: Options| {
            let (_lock, mut vm) = vm_with(options);
            let cell = vm.eval_text(program.as_bytes(), b"/");
            let (mut out, mut text) = (Vec::new(), Vec::new());
            let failed = vm
                .forced(cell)
                .and_then(|value| vm.print_json(value, Place::Unknown, true, &mut out, &mut Union::default()));
            assert!(failed.is_err(), "{program}");
            vm.report(&mut text, true);
            String::from_utf8(text).expect("a text")
        };
        let expected = report(Options::default());
        for count in 1..20 {
            assert_eq!(report(stress(count)), expected, "{count} {program}");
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

/// A collection frees the attributes of a derivation. Later, the program makes the same one again.
#[test]
fn a_derivation_comes_again_after_its_attributes_went_away() {
    let program = "let
        drv = i: derivation { name = \"n\"; system = \"s\"; builder = \"/b\"; args = [ (toString (builtins.bitAnd i 3)) ]; };
        on = i: derivation { name = \"m\"; system = \"s\"; builder = \"/b\"; needs = [ (drv i) (drv (i + 1)).outPath ]; };
      in builtins.genList (i: [ (drv i).outPath (on i).drvPath ]) 30";
    let as_json = format!("builtins.toJSON ({program})");
    let (expected, ..) = json(Options::default(), program);
    for read_only in [true, false] {
        for count in [1, 7] {
            let (text, collections, ..) = json(Options { read_only, ..stress(count) }, program);
            assert_eq!(text, expected);
            assert!(collections > 0);
            let threads = Options { read_only, threads: many(3), ..stress(count) };
            assert_eq!(eval_as_program(threads, &as_json, true), eval(&as_json));
        }
    }
}

#[test]
fn helpers_rest_when_they_lose_most_of_their_work() {
    const MADE: usize = FIRST_REST;
    let (mut goal, mut all) = (Goal::default(), 0);
    let mut rests = |percent: usize| {
        all += MADE;
        goal.rest_helpers(all, MADE, (MADE / 100 * percent, MADE / 100), false);
        let start = all;
        while goal.is_resting(all) {
            all += MADE;
        }
        (all - start) / MADE
    };
    assert_eq!([50, 51, 0, 90].map(&mut rests), [0, 1, 0, 1]);
    assert_eq!([90, 90, 10, 90].map(&mut rests), [2, 4, 0, 1], "a rest that does not help is longer the next time");
    let mut goal = Goal::default();
    goal.rest_helpers(MADE, MADE, (MADE / 10 * 9, MADE / 10), false);
    assert!(!goal.is_resting(MADE), "the main thread has used their work");
    let mut goal = Goal::default();
    goal.rest_helpers(MADE, MADE, (MADE, 0), false);
    goal.rest_helpers(2 * MADE + MIB, 2 * MADE, (MIB, 0), false);
    assert!(!goal.is_resting(2 * MADE + MIB), "the rest has just ended, so this says nothing");
    let mut goal = Goal::default();
    goal.rest_helpers(MIB, MIB, (0, 0), true);
    goal.rest_helpers(2 * MIB, MIB, (0, 0), true);
    assert!(
        goal.is_resting(2 * MADE) && !goal.is_resting(2 * MADE + 2 * MIB),
        "with a full memory, also after a short time"
    );
}

#[test]
fn the_goal_is_near_the_memory_of_nix_or_near_what_is_live() {
    let (_lock, mut vm) = vm_with(Options::default());
    assert!(!vm.is_due(0));
    let most = |other: usize| Weight(420 * MIB).most_heap(other * MIB) / MIB;
    assert!((800..900).contains(&most(0)), "{}", most(0));
    assert_eq!(most(0) - most(300), 300);
    let mut goal_for = |weight: usize| {
        vm.collector.goal.highest = 0;
        vm.set_goal_after(Weight(weight * MIB), 0, 0, 0, true, false);
        vm.collector.goal.bytes / MIB
    };
    // The memory of the other tests is in this process, too, and it changes at any time.
    let goal = goal_for(420);
    assert!((512..=most(0)).contains(&goal), "{goal}");
    assert_eq!(goal_for(2000), 1000, "Nix would need 3500 MiB, but nearly nothing is live");
}

#[test]
fn a_large_heap_grows_only_after_a_collection_of_all_of_it() {
    let (_lock, mut vm) = vm_with(Options::default());
    let fence = EndWords { objects: FIRST_OBJECT, thunks: FIRST_THUNK };
    vm.collector.settled = EndWords { objects: FIRST_OBJECT + (100 * MIB / 8) as Word, thunks: FIRST_THUNK };
    vm.collector.goal.whole = 100 * MIB;
    vm.collector.goal.bytes = 1500 * MIB;
    assert_eq!(vm.fence_after_survivors(fence, 900 * MIB, false).objects, vm.collector.settled.objects);
    assert_eq!(vm.fence_after_survivors(fence, 1100 * MIB, false).objects, fence.objects);
    vm.collector.goal.note_size(1600 * MIB);
    assert_eq!(vm.fence_after_survivors(fence, 1400 * MIB, false).objects, vm.collector.settled.objects);
    assert_eq!(vm.fence_after_survivors(fence, 1500 * MIB, false).objects, fence.objects);
    vm.collector.settled = fence;
}

#[test]
fn a_program_that_keeps_most_of_its_heap_has_few_collections() {
    let most = |live: usize, is_whole, is_single| Goal::most_after(live * MIB, 2000 * MIB, is_whole, is_single) / MIB;
    assert_eq!(
        [(900, true), (900, false), (1100, true), (1100, false)].map(|(live, whole)| most(live, whole, false)),
        [1800, 1800, 4400, 2200]
    );
    assert_eq!(
        [(900, true), (900, false), (1100, true), (1100, false)].map(|(live, whole)| most(live, whole, true)),
        [2700, 1800, 4400, 2200]
    );
    assert_eq!(most(200, true, true), 1000);
}

#[test]
fn each_level_of_native_code_has_its_own_goal() {
    let mut goal = Goal::default();
    goal.set(0, 500);
    goal.set(300, 900);
    goal.set(800, 2000);
    assert_eq!([0, 299, 300, 799, 800, 1700].map(|old| goal.at(old)), [500, 500, 900, 900, 2000, 2000]);
    goal.set(200, 600);
    assert_eq!([0, 199, 200, 800].map(|old| goal.at(old)), [500, 500, 600, 600], "what came later is gone");
    assert_eq!(goal.bytes, 600);
}

#[test]
fn a_goal_after_a_look_at_nearly_all_is_right_for_all_code() {
    let (_lock, mut vm) = vm_with(Options::default());
    vm.heap.list(&vec![TRUE; 16 * MIB / 8]);
    let least = vm.least_old();
    for (old, is_for_all) in [(0, true), (least, true), (least + 1, false)] {
        vm.collector.goal.set(0, 512 * MIB);
        vm.set_goal_after(Weight(900 * MIB), 7, old, MIB, true, false);
        assert_eq!(vm.collector.goal.low() == vm.collector.goal.at(7), is_for_all, "{old}");
        assert_eq!(vm.collector.goal.low() == 512 * MIB, !is_for_all, "{old}");
    }
}

/// Each item leaves more than 10 MB of garbage. The first ones come while native code around the loop runs.
#[test]
fn garbage_between_two_items_goes_away_inside_of_native_code() {
    let item = "let n = builtins.length (builtins.genList (x: x + i) 500000); in builtins.seq n [ n ]";
    let part = format!("builtins.concatMap (i: {item}) (builtins.genList (i: i) 100)");
    let live = "builtins.genList (x: { inherit x; }) 1000000";
    let program =
        format!("let live = {live}; in builtins.deepSeq live (builtins.length live + builtins.length ({part}))");
    let (_lock, mut vm) = vm_with(Options::default());
    let cell = vm.eval_text(program.as_bytes(), b"/");
    let value = vm.forced(cell).expect("a number");
    assert!(vm.collections() > 0);
    assert_eq!(vm.heap.as_int(value), Some(1_000_100));
    assert!(vm.heap.resident() < 900 * MIB, "{} MB", vm.heap.resident() / MIB);
}

/// One half of a large result is live, and it is garbage soon.
#[test]
fn a_collection_inside_of_a_large_result_does_not_make_the_heap_large() {
    let (_lock, mut vm) = vm_with(Options::default());
    let fence = vm.heap.end_words();
    vm.collector.settled = EndWords { objects: fence.objects + 1000, thunks: fence.thunks + 1000 };
    vm.collector.goal.highest = 2000 * MIB;
    for (is_inside, is_program, stays) in [(false, true, true), (true, false, true), (true, true, false)] {
        vm.set_goal_after(Weight(900 * MIB), 0, 0, 0, true, is_inside);
        assert_eq!(vm.collector.goal.bytes <= par::room_to_end(), is_inside);
        let next = vm.fence_after_survivors(fence, 1 << 30, is_program);
        assert_eq!(next.objects > fence.objects, stays, "{is_inside} {is_program}");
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
            vm.between_results(Caller::Program, &mut results);
        }
    }
    vm.end_results(&mut results);
    vm.drop_handle(root);
    assert!(vm.returns() > 10);
}

/// The first program filled the objects, and now thunks come.
#[test]
#[cfg_attr(miri, ignore)]
fn the_memory_of_dead_objects_goes_back() {
    let (_lock, mut vm) = vm_with(Options::default());
    let start = vm.heap.end_words();
    let mut large = vec![b'x'; MIB];
    for i in 0..100 {
        large[i as usize] = i;
        vm.heap.string(&large, 0);
    }
    unsafe { vm.heap.shrink(start, None) };
    assert!(vm.heap.resident() >= 100 * MIB, "it stays after a collection");
    assert_eq!(vm.heap.needed(200 * MIB, [16 * MIB, 16 * MIB]), None);
    assert_eq!(vm.heap.needed(64 * MIB, [16 * MIB, 0]), None, "only the same area needs memory");
    let needed = vm.heap.needed(64 * MIB, [0, 16 * MIB]).expect("too much memory");
    let before = sys::resident().expect("a number");
    vm.heap.give_back(needed);
    let after = sys::resident().expect("a number");
    assert!(vm.heap.resident() < 17 * MIB && before - after >= 80 * MIB, "{needed:?} {before} {after}");
    let text = vm.heap.string(&large, 0);
    assert!(vm.text_of(text) == large);
    check_heap(&vm);
}

/// Many sets with names of their own, errors with texts of their own, and long comparisons. The tables stay small.
#[test]
fn collections_free_the_tables() {
    let shapes =
        "builtins.foldl' (a: i: a + builtins.length (builtins.attrNames { \"u${toString i}\" = 1; b = 2; })) 0";
    let errors = "builtins.foldl' (a: i: if (builtins.tryEval (throw \"n${toString i}\")).success then a else a + 2) 0";
    let equal = "builtins.foldl' (a: i: if { x = [ i { a = toString i; } ]; } == { x = [ i { a = toString i; } ]; } then a + 2 else a) 0";
    for program in [shapes, errors, equal] {
        let (_lock, mut vm) = vm_with(stress(1));
        let cell = vm.eval_text(format!("{program} (builtins.genList (i: i) 500)").as_bytes(), b"/");
        let value = vm.forced(cell).expect("a value");
        assert_eq!(vm.heap.as_int(value), Some(1000));
        assert!(vm.shapes.bytes_made().0 < 30 << 10, "{} {program}", vm.shapes.bytes_made().0);
        assert!(vm.error.numbers() < 100 && vm.collections() > 100, "{} {program}", vm.error.numbers());
    }
}

/// Two threads fill two parts of the heap. A view in the lower part is made after its owner in the upper part.
#[test]
fn an_old_view_keeps_a_new_owner() {
    let (_lock, mut vm) = vm_with(Options { threads: many(2), ..stress(1) });
    vm.heap.share();
    vm.note_first_helper();
    let fence = vm.heap.new_border();
    let lower = vm.heap.take_area();
    vm.heap.set_area(crate::heap::Area::default());
    assert!(vm.heap.take_parts(None));
    let bytes: Vec<u8> = (0..4000).map(|i| b'a' + (i % 23) as u8).collect();
    let numbers: Vec<Word> = (0..200).filter_map(small_int_word).collect();
    vm.heap.string(&[b'-'; 5000], 0);
    let (text, list) = (vm.heap.string(&bytes, 0), vm.heap.list(&numbers));
    let upper = vm.heap.take_area();
    vm.heap.set_area(lower);
    let part = vm.heap.slice(&vm.syms, text, 100..3100, 0);
    let tail = vm.heap.tail(list);
    let both = vm.heap.list(&[part, tail, text]);
    assert!(
        [part, tail, both].iter().all(|&word| word < fence.objects) && text > fence.objects && list > fence.objects
    );
    vm.heap.join(vec![upper]);
    let args = vm.machine.sp;
    unsafe {
        vm.collect(0, fence, Births::default(), Active::Native { args, words: &mut [], held: &mut [], caller: None })
    };
    let first = vm.heap.item(both, 2);
    assert!(first < text, "the texts before it are gone");
    assert!(*vm.text_of(part) == bytes[100..3100] && *vm.text_of(first) == bytes);
    assert_eq!(vm.heap.items(tail).expect("a list"), &numbers[1..]);
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "a table has the word")]
fn a_word_that_nobody_renewed_is_found() {
    let (_lock, mut vm) = vm_with(Options::default());
    let text = vm.heap.string(&[b'x'; 200], 0);
    check::check_words(&mut vm);
    vm.heap.by_word.texts[0] = text + 1;
    check::check_words(&mut vm);
}

/// The second pass needs the recipe of a thunk that failed before some collections.
#[test]
fn a_failed_thunk_gets_its_recipe_back() {
    use crate::heap::{read_pair, state, write_pair};
    let (_lock, mut vm) = vm_with(Options::default());
    let expression =
        b"let garbage = builtins.genList (i: i) 300; numbers = map (i: i * builtins.length garbage) [ 1 2 3 ];
        in builtins.seq (builtins.deepSeq numbers garbage) [ (map (i: i + 1) numbers) ]";
    let cell = vm.eval_text(expression, b"/");
    let list = vm.forced(cell).expect("a list");
    let list = vm.hold(list);
    let thunk = vm.heap.item(vm.held(list), 0);
    assert!(vm.heap.done(thunk).is_none());
    let (state, second) = unsafe { read_pair(at(thunk)) };
    vm.par.failed.push(crate::team::Failure { thunk, state, second });
    unsafe { write_pair(at(thunk), state::FAILED, 0) };
    vm.options.collect_stress = 1;
    for _ in 0..3 {
        vm.heap.string(&[b'x'; 200], 0);
        vm.safe_point_now(Caller::Program, [], &mut []);
    }
    assert!(vm.collections() > 1);
    let new = vm.heap.item(vm.held(list), 0);
    assert!(new < thunk, "the garbage before it is gone");
    let failed = vm.par.failed.pop().expect("a failure");
    assert_eq!(failed.thunk, new);
    unsafe { write_pair(at(new), failed.state, failed.second) };
    assert_eq!(eval_list(&mut vm, new), [301, 601, 901]);
}

fn eval_list(vm: &mut Vm, cell: Word) -> Vec<i64> {
    let list = vm.forced(cell).expect("a list");
    let mut numbers = Vec::new();
    for i in 0..vm.length(list) {
        let item = vm.forced(vm.heap.item(list, i)).expect("a number");
        numbers.push(vm.heap.as_int(item).expect("a number"));
    }
    numbers
}
