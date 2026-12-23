//! Lists.

use std::collections::{HashSet, VecDeque};

use super::peeksort::peeksort;
use super::{Answer, Args, BUILTINS, builtins};
use crate::error::{Class, Failed};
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
    "__any" 2 Cell |vm: &mut Vm, a| any_or_all(vm, a, true);
    "__all" 2 Cell |vm: &mut Vm, a| any_or_all(vm, a, false);
    "__genList" 2 Value gen_list;
    "__sort" 2 Value sort;
    "__partition" 2 Cell partition;
    "__groupBy" 2 Cell group_by;
    "__concatMap" 2 Cell concat_map;
}

fn elem_at(vm: &mut Vm, a: Args) -> Answer {
    let index = vm.need_int(vm.arg(a, 1))?;
    let list = vm.need_list(vm.arg(a, 0))?;
    match vm.heap.items(list).and_then(|items| items.get(usize::try_from(index).ok()?)) {
        Some(&item) => Ok(item),
        None => {
            let n = vm.length(list);
            let msg = format!("'builtins.elemAt' called with index {index} on a list of size {n}");
            Err(vm.failed(Class::Eval, msg))
        }
    }
}

fn head(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.need_list(vm.arg(a, 0))?;
    if list == EMPTY_LIST {
        return Err(vm.failed(Class::Eval, "'builtins.head' called on an empty list"));
    }
    Ok(vm.heap.item(list, 0))
}

fn tail(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.need_list(vm.arg(a, 0))?;
    if list == EMPTY_LIST {
        return Err(vm.failed(Class::Eval, "'builtins.tail' called on an empty list"));
    }
    Ok(vm.heap.list_of(vm.length(list) - 1, |heap, i| heap.item(list, i + 1)))
}

fn length(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.need_list(vm.arg(a, 0))?;
    Ok(vm.heap.int(vm.length(list) as i64))
}

fn map(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.need_list(vm.arg(a, 1))?;
    if list == EMPTY_LIST {
        return Ok(list);
    }
    let f = vm.need_function(vm.arg(a, 0))?;
    Ok(vm.heap.list_of(vm.length(list), |heap, i| heap.app(f, &[heap.item(list, i)])))
}

fn gen_list(vm: &mut Vm, a: Args) -> Answer {
    let n = vm.need_int(vm.arg(a, 1))?;
    let Ok(n) = usize::try_from(n) else {
        return Err(vm.failed(Class::Eval, format!("cannot create list of size {n}")));
    };
    let f = vm.need_function(vm.arg(a, 0))?;
    Ok(vm.heap.list_of(n, |heap, i| {
        let index = heap.int(i as i64);
        heap.app(f, &[index])
    }))
}

fn filter(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.need_list(vm.arg(a, 1))?;
    if list == EMPTY_LIST {
        return Ok(list);
    }
    let f = vm.need_function(vm.arg(a, 0))?;
    let n = vm.length(list);
    let mut kept = Vec::with_capacity(n);
    for i in 0..n {
        let item = vm.heap.item(list, i);
        let result = vm.called(f, &[item])?;
        if vm.need_bool(result)? {
            kept.push(item);
        }
    }
    Ok(if kept.len() == n { list } else { vm.heap.list(&kept) })
}

fn elem(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.need_list(vm.arg(a, 1))?;
    let wanted = vm.arg(a, 0);
    for i in 0..vm.length(list) {
        if vm.cell_eq(wanted, vm.heap.item(list, i))? {
            return Ok(TRUE);
        }
    }
    Ok(FALSE)
}

fn concat_lists(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.need_list(vm.arg(a, 0))?;
    let mut lists = Vec::with_capacity(vm.length(list));
    for i in 0..vm.length(list) {
        lists.push(vm.need_list(vm.heap.item(list, i))?);
    }
    Ok(joined(vm, &lists))
}

/// One list that is not empty stays the same value.
fn joined(vm: &mut Vm, lists: &[Word]) -> Word {
    let mut filled = lists.iter().filter(|&&list| list != EMPTY_LIST);
    match (filled.next(), filled.next()) {
        (None, _) => EMPTY_LIST,
        (Some(&list), None) => list,
        _ => vm.heap.join_lists(lists),
    }
}

fn concat_map(vm: &mut Vm, a: Args) -> Answer {
    let f = vm.need_function(vm.arg(a, 0))?;
    let list = vm.need_list(vm.arg(a, 1))?;
    let mut lists = Vec::with_capacity(vm.length(list));
    for i in 0..vm.length(list) {
        let result = vm.called(f, &[vm.heap.item(list, i)])?;
        lists.push(vm.need_list(result)?);
    }
    Ok(joined(vm, &lists))
}

fn foldl_strict(vm: &mut Vm, a: Args) -> Answer {
    let f = vm.need_function(vm.arg(a, 0))?;
    let list = vm.need_list(vm.arg(a, 2))?;
    let mut result = vm.arg(a, 1);
    for i in 0..vm.length(list) {
        result = vm.called(f, &[result, vm.heap.item(list, i)])?;
    }
    Ok(result)
}

fn any_or_all(vm: &mut Vm, a: Args, any: bool) -> Answer {
    let f = vm.need_function(vm.arg(a, 0))?;
    let list = vm.need_list(vm.arg(a, 1))?;
    for i in 0..vm.length(list) {
        let result = vm.called(f, &[vm.heap.item(list, i)])?;
        if vm.need_bool(result)? == any {
            return Ok(bool_word(any));
        }
    }
    Ok(bool_word(!any))
}

fn sort(vm: &mut Vm, a: Args) -> Answer {
    let list = vm.need_list(vm.arg(a, 1))?;
    if list == EMPTY_LIST {
        return Ok(list);
    }
    let f = vm.need_function(vm.arg(a, 0))?;
    for i in 0..vm.length(list) {
        vm.forced(vm.heap.item(list, i))?;
    }
    let mut items = vm.heap.items(list).expect("a list").to_vec();
    if is_builtin(f) && BUILTINS[(f - FIRST_BUILTIN) as usize].name == "__lessThan" {
        peeksort(&mut items, |x, y| {
            let (x, y) = (vm.forced(x)?, vm.forced(y)?);
            vm.less(x, y)
        })?;
    } else {
        peeksort(&mut items, |x, y| {
            let result = vm.called(f, &[x, y])?;
            vm.need_bool(result)
        })?;
    }
    Ok(vm.heap.list(&items))
}

fn partition(vm: &mut Vm, a: Args) -> Answer {
    let f = vm.need_function(vm.arg(a, 0))?;
    let list = vm.need_list(vm.arg(a, 1))?;
    let (mut right, mut wrong) = (Vec::new(), Vec::new());
    for i in 0..vm.length(list) {
        let item = vm.heap.item(list, i);
        vm.forced(item)?;
        let result = vm.called(f, &[item])?;
        if vm.need_bool(result)? { right.push(item) } else { wrong.push(item) }
    }
    let entries = [(sym::RIGHT, vm.heap.list(&right)), (sym::WRONG, vm.heap.list(&wrong))];
    Ok(vm.set_from(&entries, 0))
}

fn group_by(vm: &mut Vm, a: Args) -> Answer {
    let f = vm.need_function(vm.arg(a, 0))?;
    let list = vm.need_list(vm.arg(a, 1))?;
    let mut named = Vec::with_capacity(vm.length(list));
    for i in 0..vm.length(list) {
        let item = vm.heap.item(list, i);
        let name = vm.called(f, &[item])?;
        named.push((vm.need_name(name)?, item));
    }
    let groups = grouped(vm, named, |_, _, group| group);
    Ok(vm.set_from(&groups, 0))
}

/// For each name, what `make` gives for the list of its items, in the order of the names.
pub(super) fn grouped(
    vm: &mut Vm,
    mut named: Vec<(Sym, Word)>,
    make: impl Fn(&mut Vm, Sym, Word) -> Word,
) -> Vec<(Sym, Word)> {
    named.sort_by_key(|entry| entry.0);
    let mut groups = Vec::new();
    for group in named.chunk_by(|x, y| x.0 == y.0) {
        let list = vm.heap.list_of(group.len(), |_, i| group[i].1);
        groups.push((group[0].0, make(vm, group[0].0, list)));
    }
    groups
}

/// The keys that `genericClosure` has seen. The first key decides the type of all others.
enum Seen {
    Nothing,
    Strings(HashSet<Vec<u8>>),
    Ints(HashSet<i64>),
    /// In order.
    Others(Vec<Word>),
}

impl Seen {
    /// Whether the key is new. A key of another type is an error, because Nix compares keys with `<`.
    fn add(&mut self, vm: &mut Vm, key: Word) -> Result<bool, Failed> {
        if let Seen::Nothing = self {
            *self = if vm.heap.is_string(key) {
                Seen::Strings(HashSet::new())
            } else if vm.heap.as_int(key).is_some() {
                Seen::Ints(HashSet::new())
            } else {
                Seen::Others(Vec::new())
            };
        }
        match self {
            Seen::Strings(known) if vm.heap.is_string(key) => Ok(known.insert(vm.text_of(key).to_vec())),
            Seen::Ints(known) if let Some(i) = vm.heap.as_int(key) => Ok(known.insert(i)),
            Seen::Others(known) => add_in_order(vm, known, key),
            Seen::Ints(known) => {
                let mut others: Vec<i64> = known.iter().copied().collect();
                others.sort_unstable();
                let mut others: Vec<Word> = others.into_iter().map(|i| vm.heap.int(i)).collect();
                let is_new = add_in_order(vm, &mut others, key);
                *self = Seen::Others(others);
                is_new
            }
            Seen::Strings(known) => {
                let text = vm.heap.string(known.iter().min().map_or(b"", |text| text), 0);
                vm.less(key, text).map(|_| false)
            }
            Seen::Nothing => unreachable!(),
        }
    }
}

fn add_in_order(vm: &mut Vm, known: &mut Vec<Word>, key: Word) -> Result<bool, Failed> {
    let (mut low, mut high) = (0, known.len());
    while low < high {
        let middle = (low + high) / 2;
        // Nix compares the new key with an old one first. The message shows this.
        if vm.less(key, known[middle])? { high = middle } else { low = middle + 1 }
    }
    let is_new = low == 0 || vm.less(known[low - 1], key)?;
    if is_new {
        known.insert(low, key);
    }
    Ok(is_new)
}

fn generic_closure(vm: &mut Vm, a: Args) -> Answer {
    let args = vm.need_set(vm.arg(a, 0))?;
    let start = vm.need_attr(args, sym::START_SET)?;
    let start = vm.need_list(start)?;
    if start == EMPTY_LIST {
        return Ok(start);
    }
    let f = vm.need_attr(args, sym::OPERATOR)?;
    let f = vm.need_function(f)?;
    let mut waiting: VecDeque<Word> = vm.heap.items(start).expect("a list").iter().copied().collect();
    let (mut found, mut seen) = (Vec::new(), Seen::Nothing);
    while let Some(element) = waiting.pop_front() {
        let set = vm.need_set(element)?;
        let key = vm.need_attr(set, sym::KEY)?;
        let key = vm.forced(key)?;
        if !seen.add(vm, key)? {
            continue;
        }
        found.push(element);
        let next = vm.called(f, &[element])?;
        let next = vm.need_list(next)?;
        for i in 0..vm.length(next) {
            let element = vm.heap.item(next, i);
            vm.forced(element)?;
            waiting.push_back(element);
        }
    }
    Ok(vm.heap.list(&found))
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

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
