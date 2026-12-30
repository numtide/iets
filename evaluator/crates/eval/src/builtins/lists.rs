//! Lists.

use std::collections::VecDeque;

use super::keys::Keys;
use super::peeksort::peeksort;
use super::{Answer, Args, BUILTINS, builtins};
use crate::ahead::Pace;
use crate::collect::{Caller, Held};
use crate::error::{Class, Failed, Msg};
use crate::lanes::equal_or_not_immediate;
use crate::par::How;
use crate::safe_point;
use crate::sym;
use crate::vm::Vm;
use crate::word::*;

builtins! {
    "__genericClosure" 1 Value generic_closure;
    "__elemAt" 2 Value elem_at;
    "__head" 1 Value head;
    "__tail" 1 Value tail;
    "map" 2 Value map;
    "__filter" 2 Value filter;
    "__elem" 2 Value elem;
    "__concatLists" 1 Value concat_lists;
    "__length" 1 Value length;
    "__foldl'" 3 Cell foldl_strict;
    "__any" 2 Cell |vm: &mut Vm, a| any_or_all(vm, a, true, &ANY);
    "__all" 2 Cell |vm: &mut Vm, a| any_or_all(vm, a, false, &ALL);
    "__genList" 2 Value gen_list;
    "__sort" 2 Value sort;
    "__partition" 2 Cell partition;
    "__groupBy" 2 Cell group_by;
    "__concatMap" 2 Cell concat_map;
}

fn elem_at(vm: &mut Vm, a: Args) -> Answer {
    let index =
        vm.need_arg(a, 1, &mut [], Vm::need_int, "while evaluating the second argument passed to 'builtins.elemAt'")?;
    let list = vm.list_arg(a, 0, &mut [], "while evaluating the first argument passed to 'builtins.elemAt'")?;
    match vm.heap.items(list).and_then(|items| items.get(usize::try_from(index).ok()?)) {
        Some(&item) => Ok(item),
        None => {
            let n = vm.length(list);
            let msg =
                Msg::new("'builtins.elemAt' called with index ").shown(index).text(" on a list of size ").shown(n);
            Err(vm.failed(Class::Eval, msg))
        }
    }
}

fn head(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.list_arg(a, 0, &mut [], "while evaluating the first argument passed to 'builtins.head'")?;
    if list == EMPTY_LIST {
        return Err(vm.failed(Class::Eval, "'builtins.head' called on an empty list"));
    }
    Ok(vm.heap.item(list, 0))
}

fn tail(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.list_arg(a, 0, &mut [], "while evaluating the first argument passed to 'builtins.tail'")?;
    if list == EMPTY_LIST {
        return Err(vm.failed(Class::Eval, "'builtins.tail' called on an empty list"));
    }
    Ok(vm.heap.tail(list))
}

fn length(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.list_arg(a, 0, &mut [], "while evaluating the first argument passed to builtins.length")?;
    Ok(vm.heap.int(vm.length(list) as i64))
}

fn map(vm: &mut Vm, a: Args) -> Answer {
    let mut list = vm.list_arg(a, 1, &mut [], "while evaluating the second argument passed to builtins.map")?;
    if list == EMPTY_LIST {
        return Ok(list);
    }
    let why = "while evaluating the first argument passed to builtins.map";
    let f = vm.function_arg(a, 0, &mut [&mut list], why)?;
    vm.list_of(vm.length(list), |heap, i| heap.app(f, &[heap.item(list, i)]))
}

fn gen_list(vm: &mut Vm, a: Args) -> Answer {
    let n = vm.need_arg(a, 1, &mut [], Vm::need_int, "while evaluating the second argument passed to builtins.genList")?;
    let Ok(n) = usize::try_from(n) else {
        return Err(vm.failed(Class::Eval, Msg::new("cannot create list of size ").shown(n)));
    };
    let why = "while evaluating the first argument passed to builtins.genList";
    let f = vm.function_arg(a, 0, &mut [], why)?;
    vm.list_of(n, |heap, i| {
        let index = heap.int(i as i64);
        heap.app(f, &[index])
    })
}

fn filter(vm: &mut Vm, a: Args) -> Answer {
    let mut list = vm.list_arg(a, 1, &mut [], "while evaluating the second argument passed to builtins.filter")?;
    if list == EMPTY_LIST {
        return Ok(list);
    }
    let why = "while evaluating the first argument passed to builtins.filter";
    let f = vm.function_arg(a, 0, &mut [&mut list], why)?;
    let n = vm.length(list);
    let mut kept = vm.ops.words.take();
    let mut calls = vm.calls(a, f, list);
    for i in 0..n {
        safe_point!(vm, Caller::Builtin(a), [], [calls]);
        let now = calls;
        let result = vm.opened(a, &mut [&mut calls], |vm| vm.do_call(now, i))?;
        let why = "while evaluating the return value of the filtering function passed to builtins.filter";
        if vm.need(Vm::need_bool, result, why)? {
            kept.push(i as u32);
        }
    }
    let list = vm.arg(a, 1);
    let made = if kept.len() == n { list } else { items_at(vm, list, &kept)? };
    vm.ops.words.put(kept);
    Ok(made)
}

/// A list of some items of a list.
fn items_at(vm: &mut Vm, list: Word, places: &[u32]) -> Answer {
    vm.ask_room(size_of_val(places))?;
    Ok(vm.heap.list_of(places.len(), |heap, i| heap.item(list, places[i] as usize)))
}

fn elem(vm: &mut Vm, a: Args) -> Answer {
    let mut list = vm.list_arg(a, 1, &mut [], "while evaluating the second argument passed to builtins.elem")?;
    vm.set_arg(a, 1, list);
    let count = vm.length(list);
    let (mut word, mut is_known) = (None, false);
    let mut i = 0;
    while i < count {
        if !is_known {
            vm.nested(|vm| vm.ready(Caller::Builtin(a), vm.arg(a, 0), &mut []))?;
            word = word_of_equal(vm, vm.arg(a, 0))?;
            list = vm.arg(a, 1);
        }
        if let Some(word) = word {
            // A helper asks at the safe point.
            i += others_before(&vm.heap.items(list).expect("a list")[i..count.min(i + MOST_ITEMS)], word);
            if i == count {
                break;
            }
        }
        let collections = vm.collections();
        safe_point!(vm, Caller::Builtin(a), [], []);
        list = vm.arg(a, 1);
        let item = vm.heap.item(list, i);
        let was_done = vm.heap.done(item).is_some();
        if vm.cell_eq_for(vm.arg(a, 0), item, Caller::Builtin(a))? {
            return Ok(TRUE);
        }
        list = vm.arg(a, 1);
        vm.heap.shorten_item(list, i);
        // An evaluation can make a symbol of the text, and a collection or `shorten_item` can write it into the list.
        is_known = word != Some(HOLE) || was_done && vm.collections() == collections;
        i += 1;
    }
    Ok(FALSE)
}

/// So many items take less than 1 ms.
const MOST_ITEMS: usize = 1 << 20;

/// The only immediate word that equals the value of a cell, or `HOLE` if there is none now. `None` if there can be more of them.
fn word_of_equal(vm: &mut Vm, cell: Word) -> Result<Option<Word>, Failed> {
    let value = vm.nested(|vm| vm.forced(cell))?;
    if !is_obj(value) {
        return Ok(Some(value));
    }
    if !vm.heap.is_string(value) {
        return Ok(None);
    }
    Ok(Some(vm.syms.find(vm.text_of(value)).map_or(HOLE, sym_word)))
}

/// The number of immediate words before `word` or before another cell or object.
fn others_before(items: &[Word], word: Word) -> usize {
    let (lanes, rest) = items.as_chunks::<8>();
    for (i, lane) in lanes.iter().enumerate() {
        let found = equal_or_not_immediate(lane, word);
        if found != 0 {
            return i * 8 + found.trailing_zeros() as usize;
        }
    }
    let other = |&item: &Word| item == word || is_obj(item) || is_thunk(item);
    lanes.len() * 8 + rest.iter().position(other).unwrap_or(rest.len())
}

fn concat_lists(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.list_arg(a, 0, &mut [], "while evaluating the first argument passed to builtins.concatLists")?;
    let count = vm.length(list);
    let mut lists = vm.ops.words.take();
    vm.offer_items(list, How::Value);
    for i in 0..count {
        safe_point!(vm, Caller::Builtin(a), [], [lists]);
        let why = "while evaluating a value of the list passed to builtins.concatLists";
        let item = vm.ready(Caller::Builtin(a), vm.heap.item(vm.arg(a, 0), i), &mut [&mut lists])?;
        lists.push(vm.list_for(item, why)?);
    }
    joined(vm, lists)
}

/// One list that is not empty stays the same value. `lists` is a spare buffer.
fn joined(vm: &mut Vm, lists: Vec<Word>) -> Answer {
    if vm.is_helper() {
        let count: usize = lists.iter().map(|&list| vm.length(list)).sum();
        vm.ask_room((count + lists.len()) * size_of::<Word>())?;
    }
    let mut filled = lists.iter().filter(|&&list| list != EMPTY_LIST);
    let made = match (filled.next(), filled.next()) {
        (None, _) => Ok(EMPTY_LIST),
        (Some(&list), None) => Ok(list),
        _ => vm.heap.join_lists_while(&lists, || !native::host::was_stopped()).ok_or_else(|| {
            vm.fail_calls();
            Failed
        }),
    };
    vm.ops.words.put(lists);
    made
}

fn concat_map(vm: &mut Vm, a: Args) -> Answer {
    let (f, list) = function_and_list(vm, a, &CONCAT_MAP)?;
    let count = vm.length(list);
    let mut lists = vm.ops.words.take();
    let mut calls = vm.calls(a, f, list);
    for i in 0..count {
        safe_point!(vm, Caller::Builtin(a), [], [lists, calls]);
        let now = calls;
        let result = vm.opened(a, &mut [&mut lists, &mut calls], |vm| {
            let result = vm.do_call(now, i)?;
            vm.forced(result)
        })?;
        if !vm.heap.is_list(result) {
            vm.fail_type("a list", result);
            let (own, function) = (vm.place_of_value(result), vm.place_of_value(vm.arg(a, 0)));
            vm.trace_at(CONCAT_MAP.result, own.or(function));
            return Err(Failed);
        }
        lists.push(result);
    }
    joined(vm, lists)
}

fn foldl_strict(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.foldlStrict";
    let mut f = vm.function_arg(a, 0, &mut [], why)?;
    let why = "while evaluating the third argument passed to builtins.foldlStrict";
    let list = vm.list_arg(a, 2, &mut [&mut f], why)?;
    vm.set_arg(a, 0, f);
    vm.set_arg(a, 2, list);
    for i in 0..vm.length(list) {
        safe_point!(vm, Caller::Builtin(a), [], []);
        let result =
            vm.opened(a, &mut [], |vm| vm.called(vm.arg(a, 0), &[vm.arg(a, 1), vm.heap.item(vm.arg(a, 2), i)]))?;
        vm.set_arg(a, 1, result);
    }
    Ok(vm.arg(a, 1))
}

/// The reasons for the function, the list, and the result of the function.
struct Reasons {
    function: &'static str,
    list: &'static str,
    result: &'static str,
}

const ANY: Reasons = Reasons {
    function: "while evaluating the first argument passed to builtins.any",
    list: "while evaluating the second argument passed to builtins.any",
    result: "while evaluating the return value of the function passed to builtins.any",
};

const ALL: Reasons = Reasons {
    function: "while evaluating the first argument passed to builtins.all",
    list: "while evaluating the second argument passed to builtins.all",
    result: "while evaluating the return value of the function passed to builtins.all",
};

const PARTITION: Reasons = Reasons {
    function: "while evaluating the first argument passed to builtins.partition",
    list: "while evaluating the second argument passed to builtins.partition",
    result: "while evaluating the return value of the partition function passed to builtins.partition",
};

const GROUP_BY: Reasons = Reasons {
    function: "while evaluating the first argument passed to builtins.groupBy",
    list: "while evaluating the second argument passed to builtins.groupBy",
    result: "while evaluating the return value of the grouping function passed to builtins.groupBy",
};

const CONCAT_MAP: Reasons = Reasons {
    function: "while evaluating the first argument passed to builtins.concatMap",
    list: "while evaluating the second argument passed to builtins.concatMap",
    result: "while evaluating the return value of the function passed to builtins.concatMap",
};

#[inline(always)]
fn function_and_list(vm: &mut Vm, a: Args, why: &Reasons) -> Result<(Word, Word), Failed> {
    let mut f = vm.function_arg(a, 0, &mut [], why.function)?;
    let list = vm.list_arg(a, 1, &mut [&mut f], why.list)?;
    Ok((f, list))
}

fn any_or_all(vm: &mut Vm, a: Args, any: bool, why: &Reasons) -> Answer {
    let (f, list) = function_and_list(vm, a, why)?;
    vm.set_arg(a, 0, f);
    vm.set_arg(a, 1, list);
    for i in 0..vm.length(list) {
        safe_point!(vm, Caller::Builtin(a), [], []);
        let result = vm.opened(a, &mut [], |vm| vm.called(vm.arg(a, 0), &[vm.heap.item(vm.arg(a, 1), i)]))?;
        if vm.need(Vm::need_bool, result, why.result)? == any {
            return Ok(bool_word(any));
        }
    }
    Ok(bool_word(!any))
}

fn sort(vm: &mut Vm, a: Args) -> Answer {
    let mut list = vm.list_arg(a, 1, &mut [], "while evaluating the second argument passed to builtins.sort")?;
    if list == EMPTY_LIST {
        return Ok(list);
    }
    let why = "while evaluating the first argument passed to builtins.sort";
    let f = vm.function_arg(a, 0, &mut [&mut list], why)?;
    vm.set_arg(a, 0, f);
    vm.set_arg(a, 1, list);
    vm.offer_items(list, How::Value);
    let count = vm.length(list);
    for i in 0..count {
        safe_point!(vm, Caller::Builtin(a), [], []);
        vm.ready(Caller::Builtin(a), vm.heap.item(vm.arg(a, 1), i), &mut [])?;
    }
    let mut places: Vec<u32> = (0..count as u32).collect();
    if is_builtin(f) && BUILTINS[(f - FIRST_BUILTIN) as usize].name == "__lessThan" {
        peeksort(&mut places, |x, y| {
            vm.go_on_ahead()?;
            let [x, y] = [x, y].map(|place| vm.heap.item(vm.arg(a, 1), place as usize));
            let (x, y) = (vm.forced(x)?, vm.forced(y)?);
            let is_less = vm.less(x, y);
            vm.explain(is_less, "while evaluating the ordering function passed to builtins.sort")
        })?;
    } else {
        peeksort(&mut places, |x, y| {
            safe_point!(vm, Caller::Builtin(a), [], []);
            let items = [x, y].map(|place| vm.heap.item(vm.arg(a, 1), place as usize));
            let result = vm.opened(a, &mut [], |vm| vm.called(vm.arg(a, 0), &items))?;
            let why = "while evaluating the return value of the sorting function passed to builtins.sort";
            vm.need(Vm::need_bool, result, why)
        })?;
    }
    items_at(vm, vm.arg(a, 1), &places)
}

fn partition(vm: &mut Vm, a: Args) -> Answer {
    let (f, list) = function_and_list(vm, a, &PARTITION)?;
    let (mut right, mut wrong) = (vm.ops.words.take(), vm.ops.words.take());
    let mut calls = vm.calls(a, f, list);
    for i in 0..vm.length(list) {
        safe_point!(vm, Caller::Builtin(a), [], [calls]);
        let now = calls;
        vm.opened(a, &mut [&mut calls], |vm| vm.forced(vm.item_of(&now, i)))?;
        let now = calls;
        let result = vm.opened(a, &mut [&mut calls], |vm| vm.do_call(now, i))?;
        let is_right = vm.need(Vm::need_bool, result, PARTITION.result)?;
        if is_right { right.push(i as u32) } else { wrong.push(i as u32) }
    }
    let list = vm.arg(a, 1);
    let entries = [(sym::RIGHT, items_at(vm, list, &right)?), (sym::WRONG, items_at(vm, list, &wrong)?)];
    vm.ops.words.put(right);
    vm.ops.words.put(wrong);
    Ok(vm.set_from(&entries, 0))
}

fn group_by(vm: &mut Vm, a: Args) -> Answer {
    let (f, list) = function_and_list(vm, a, &GROUP_BY)?;
    let mut named = vm.ops.pairs.take();
    let mut calls = vm.calls(a, f, list);
    for i in 0..vm.length(list) {
        safe_point!(vm, Caller::Builtin(a), [], [named, calls]);
        let now = calls;
        let name = vm.opened(a, &mut [&mut named, &mut calls], |vm| vm.do_call(now, i))?;
        named.push((vm.need(Vm::need_name, name, GROUP_BY.result)?, vm.item_of(&calls, i)));
    }
    grouped(vm, named, |_, _, group| group)
}

/// The set that has for each name what `make` gives for the list of its items. `named` is a spare buffer.
pub(super) fn grouped(vm: &mut Vm, mut named: Vec<(Sym, Word)>, make: impl Fn(&mut Vm, Sym, Word) -> Word) -> Answer {
    vm.ask_names(named.len() as u32)?;
    named.sort_by_key(|entry| entry.0);
    let mut groups = vm.ops.pairs.take();
    for group in named.chunk_by(|x, y| x.0 == y.0) {
        let list = vm.heap.list_of(group.len(), |_, i| group[i].1);
        groups.push((group[0].0, make(vm, group[0].0, list)));
    }
    let set = vm.set_from(&groups, 0);
    vm.ops.pairs.put(named);
    vm.ops.pairs.put(groups);
    Ok(set)
}

/// The words of `generic_closure`.
struct Walk {
    operator: Word,
    /// The one that it looks at.
    element: Word,
    waiting: VecDeque<Word>,
    found: Vec<Word>,
    keys: Keys,
}

impl Held for Walk {
    fn places(&mut self, add: &mut dyn FnMut(*mut Word)) {
        add(&mut self.operator);
        add(&mut self.element);
        self.waiting.places(add);
        self.found.places(add);
        self.keys.places(add);
    }

    fn renewed(&mut self) {
        self.keys.renewed();
    }
}

fn generic_closure(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.genericClosure";
    let mut args = vm.set_from_arg(a, 0, &mut [], why)?;
    let start = vm.attr_for(args, sym::START_SET, "in the attrset passed as argument to builtins.genericClosure")?;
    let why = "while evaluating the 'startSet' attribute passed as argument to builtins.genericClosure";
    let start = vm.ready_value(Caller::Builtin(a), start, &mut [&mut args])?;
    let mut start = vm.list_for(start, why)?;
    if start == EMPTY_LIST {
        return Ok(start);
    }
    let f = vm.attr_for(args, sym::OPERATOR, "in the attrset passed as argument to builtins.genericClosure")?;
    let why = "while evaluating the 'operator' attribute passed as argument to builtins.genericClosure";
    let f = vm.ready_value(Caller::Builtin(a), f, &mut [&mut start]);
    let f = f.and_then(|f| vm.need_function(f));
    let operator = vm.explain(f, why)?;
    vm.ask_room(vm.length(start) * size_of::<Word>())?;
    let waiting = vm.heap.items(start).expect("a list").iter().copied().collect();
    let mut walk = Walk { operator, element: NULL, waiting, found: Vec::new(), keys: Keys::default() };
    let mut pace = Pace::default();
    while let Some(element) = walk.waiting.pop_front() {
        walk.element = element;
        safe_point!(vm, Caller::Builtin(a), [], [walk]);
        vm.go_at(&mut pace, 100, (walk.waiting.len() + 3 * walk.found.len()) * size_of::<Word>())?;
        let set = vm.ready_value(Caller::Builtin(a), walk.element, &mut [&mut walk]);
        let Ok(key) = set.and_then(|set| vm.need_set(set)).and_then(|set| vm.need_attr(set, sym::KEY)) else {
            return Err(about_element(vm, "in genericClosure element ", walk.element));
        };
        let key = vm.ready_value(Caller::Builtin(a), key, &mut [&mut walk])?;
        match walk.keys.add(vm, key) {
            Ok(true) => walk.found.push(walk.element),
            Ok(false) => continue,
            Err(Failed) => return Err(bad_key(vm, &walk.keys, key, walk.element, &walk.found)),
        }
        if add_next(vm, a, &mut walk).is_err() {
            return Err(about_element(
                vm,
                Msg::new("while calling ").shown("operator").text(" on genericClosure element "),
                walk.element,
            ));
        }
    }
    vm.ask_room(walk.found.len() * size_of::<Word>())?;
    Ok(vm.heap.list(&walk.found))
}

fn add_next(vm: &mut Vm, a: Args, walk: &mut Walk) -> Result<(), Failed> {
    let (operator, element) = (walk.operator, walk.element);
    let next = vm.opened(a, &mut [walk], |vm| vm.called(operator, &[element]))?;
    let why = "while evaluating the return value of the `operator` passed to builtins.genericClosure";
    let mut next = vm.list_for(next, why)?;
    for i in 0..vm.length(next) {
        let element = vm.ready(Caller::Builtin(a), vm.heap.item(next, i), &mut [&mut next, walk])?;
        vm.go_on_ahead()?;
        walk.waiting.push_back(element);
    }
    Ok(())
}

#[cold]
fn about_element(vm: &mut Vm, text: impl Into<Msg>, element: Word) -> Failed {
    let msg = text.into().plain(&vm.show(element));
    vm.trace(msg, None);
    Failed
}

/// Says which element has the key that `key` cannot be compared with.
#[cold]
fn bad_key(vm: &mut Vm, keys: &Keys, key: Word, element: Word, found: &[Word]) -> Failed {
    if vm.has_second_pass() {
        return Failed;
    }
    match vm.aside(|vm| keys.first_bad(vm, key)) {
        Some(other) => {
            about_element(vm, "with element ", found[other]);
            about_element(vm, "while comparing element ", element)
        }
        None => about_element(vm, "while checking key of element ", element),
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::{eval, eval_as_program, many};
    use crate::vm::Options;

    #[test]
    fn lists() {
        for (expression, expected) in [
            ("map (x: x + 1) [ 1 2 ]", "[ 2 3 ]"),
            ("builtins.genList (x: x * x) 4", "[ 0 1 4 9 ]"),
            ("builtins.filter (x: x > 1) [ 1 2 3 ]", "[ 2 3 ]"),
            ("builtins.elemAt [ 1 2 ] 2", "error: 'builtins.elemAt' called with index 2 on a list of size 2"),
            ("builtins.elem 2 [ 1 2 (throw \"x\") ]", "true"),
            ("builtins.foldl' (a: b: a + b) \"\" [ \"a\" \"b\" ]", "\"ab\""),
            ("builtins.foldl' (a: b: b) (throw \"unused\") [ 1 ]", "1"),
            ("builtins.concatMap (x: [ x x ]) [ 1 2 ]", "[ 1 1 2 2 ]"),
            ("builtins.concatLists [ [ 1 ] [ ] [ 2 3 ] ]", "[ 1 2 3 ]"),
            ("builtins.sort (a: b: true) [ 1 2 3 ]", "[ 3 2 1 ]"),
            ("builtins.sort builtins.lessThan [ 3 1 2 ]", "[ 1 2 3 ]"),
            ("builtins.partition (x: x > 1) [ 1 2 3 ]", "{ right = [ 2 3 ]; wrong = [ 1 ]; }"),
            ("builtins.groupBy (x: if x > 1 then \"b\" else \"a\") [ 1 2 3 ]", "{ a = [ 1 ]; b = [ 2 3 ]; }"),
            ("builtins.any (x: x == 1) [ 1 (throw \"x\") ]", "true"),
            ("builtins.all (x: x == 1) [ 1 2 (throw \"x\") ]", "false"),
            ("builtins.tail [ 1 2 3 ]", "[ 2 3 ]"),
            ("builtins.head [ ]", "error: 'builtins.head' called on an empty list"),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }

    /// The text that `elem` looks for gets a number while it evaluates the items before it.
    #[test]
    fn elem_of_a_new_name() {
        let shared = "let
              name = builtins.head (builtins.attrNames { ${\"qz\" + \"w\"} = 1; });
              xs = [ (if builtins.elem 5 ys then 1 else 2) name ] ++ builtins.genList (i: i + 6) 20;
              ys = builtins.tail xs;
            in builtins.elem (\"q\" + \"zw\") xs";
        let collected = "let
              work = k: builtins.foldl' (a: i: a + i) k (builtins.genList (i: i) 100);
              name = builtins.head (builtins.attrNames { ${\"qz\" + \"w\"} = 1; });
            in builtins.elem (\"q\" + \"zw\") [ (builtins.seq name (work 1)) (work 2) (work 3) (work 4) name 3 4 ]";
        for (program, threads, collect_stress) in
            [(shared, 1, 0), (shared, 8, 0), (shared, 1, 1), (collected, 1, 1), (collected, 8, 1), (collected, 1, 3)]
        {
            let options = Options { threads: many(threads), collect_stress, ..Options::default() };
            assert_eq!(eval_as_program(options, program, true), "true", "{threads} {collect_stress}");
        }
    }

    #[test]
    fn closure() {
        let closure = |start: &str, next: &str| {
            eval(&format!(
                "map (x: x.key) (builtins.genericClosure {{ startSet = map (key: {{ inherit key; }}) {start}; operator = x: \
                 map (key: {{ inherit key; }}) ({next}); }})"
            ))
        };
        assert_eq!(closure("[ 1 ]", "if x.key < 5 then [ (x.key + 1) (x.key * 2) ] else [ ]"), "[ 1 2 3 4 6 5 8 ]");
        assert_eq!(closure("[ \"a\" \"b\" \"a\" ]", "[ ]"), "[ \"a\" \"b\" ]");
        assert_eq!(closure("[ 1 2.5 1.0 0.5 2 ]", "[ ]"), "[ 1 2.5 0.5 2 ]");
        assert_eq!(closure("[ [ 1 ] [ 1 ] [ 0 ] ]", "[ ]"), "[ [ 1 ] [ 0 ] ]");
    }
}
