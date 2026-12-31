//! Sets.

use super::lists::grouped;
use super::{Answer, Args, BUILTINS, builtins};
use crate::collect::Caller;
use crate::error::{Failed, Place};
use crate::host::HOST_FILE;
use crate::origin::OriginEntry;
use crate::par::How;
use crate::safe_point;
use crate::sym;
use crate::table::pair;
use crate::vm::Vm;
use crate::word::*;

builtins! {
    "__attrNames" 1 Value attr_names;
    "__attrValues" 1 Value attr_values;
    "__getAttr" 2 Cell get_attr;
    "__unsafeGetAttrPos" 2 Cell unsafe_get_attr_pos;
    "__lineOfPosition" 2 Cell line_of_position;
    "__columnOfPosition" 2 Cell column_of_position;
    "__hasAttr" 2 Cell has_attr;
    "removeAttrs" 2 Cell remove_attrs;
    "__listToAttrs" 1 Value list_to_attrs;
    "__intersectAttrs" 2 Cell intersect_attrs;
    "__catAttrs" 2 Cell cat_attrs;
    "__mapAttrs" 2 Value map_attrs;
    "__zipAttrsWith" 2 Cell zip_attrs_with;
}

fn attr_names(vm: &mut Vm, a: Args) -> Answer {
    let set = vm.whole_set_from_arg(a, 0, "while evaluating the argument passed to builtins.attrNames")?;
    Ok(vm.names_by_name(set))
}

fn attr_values(vm: &mut Vm, a: Args) -> Answer {
    let set = vm.whole_set_from_arg(a, 0, "while evaluating the argument passed to builtins.attrValues")?;
    Ok(vm.values_by_name(set))
}

fn name_and_set(vm: &mut Vm, a: Args, why: [&str; 2]) -> Result<(Sym, Word), Failed> {
    let name = vm.need_arg(a, 0, &mut [], Vm::need_name, why[0])?;
    Ok((name, vm.set_from_arg(a, 1, &mut [], why[1])?))
}

fn get_attr(vm: &mut Vm, a: Args) -> Answer {
    let why = [
        "while evaluating the first argument passed to builtins.getAttr",
        "while evaluating the second argument passed to builtins.getAttr",
    ];
    let (name, set) = name_and_set(vm, a, why)?;
    vm.attr_for(set, name, "in the attribute set under consideration")
}

fn has_attr(vm: &mut Vm, a: Args) -> Answer {
    let why = [
        "while evaluating the first argument passed to builtins.hasAttr",
        "while evaluating the second argument passed to builtins.hasAttr",
    ];
    let (name, set) = name_and_set(vm, a, why)?;
    Ok(bool_word(vm.get(set, name).is_some()))
}

fn unsafe_get_attr_pos(vm: &mut Vm, a: Args) -> Answer {
    let why = [
        "while evaluating the first argument passed to builtins.unsafeGetAttrPos",
        "while evaluating the second argument passed to builtins.unsafeGetAttrPos",
    ];
    let (name, set) = name_and_set(vm, a, why)?;
    if vm.get(set, name).is_none() {
        return Ok(NULL);
    }
    // Nix makes the numbers when somebody reads them, too. To find them, the text is compiled again.
    let origin = vm.origin_of(set);
    let Some(file) = vm.attr_file(origin, name) else { return Ok(NULL) };
    if file == HOST_FILE {
        let at = vm.attr_place(origin, name).expect("a place");
        let Some((path, line, column)) = vm.host_place(at) else {
            vm.go_on()?;
            return Ok(NULL);
        };
        let (file, line, column) = (vm.heap.string(&path, 0), vm.heap.int(line as i64), vm.heap.int(column as i64));
        return Ok(vm.set_from(&[(sym::FILE, file), (sym::LINE, line), (sym::COLUMN, column)], 0));
    }
    let args = [vm.heap.int(origin as i64), sym_word(name)];
    let line = vm.heap.app(builtin_word("__lineOfPosition"), &args);
    let column = vm.heap.app(builtin_word("__columnOfPosition"), &args);
    let file = vm.heap.string(vm.files.file(file).path, 0);
    Ok(vm.set_from(&[(sym::FILE, file), (sym::LINE, line), (sym::COLUMN, column)], 0))
}

fn builtin_word(name: &str) -> Word {
    let index = BUILTINS.iter().position(|builtin| builtin.name == name).expect("a builtin");
    FIRST_BUILTIN + index as u32
}

/// The arguments are an origin and a name that has a position there.
fn line_and_column(vm: &mut Vm, a: Args) -> (u32, u32) {
    let origin = small_int(vm.arg(a, 0)) as OriginId;
    let pos = vm.attr_pos(origin, word_sym(vm.arg(a, 1))).expect("a position");
    vm.line_col(pos)
}

fn line_of_position(vm: &mut Vm, a: Args) -> Answer {
    let (line, _) = line_and_column(vm, a);
    Ok(vm.heap.int(line as i64))
}

fn column_of_position(vm: &mut Vm, a: Args) -> Answer {
    let (_, column) = line_and_column(vm, a);
    Ok(vm.heap.int(column as i64))
}

fn remove_attrs(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.removeAttrs";
    let mut set = vm.set_from_arg(a, 0, &mut [], why)?;
    vm.ask_names_of(set)?;
    let why = "while evaluating the second argument passed to builtins.removeAttrs";
    let mut names = vm.list_arg(a, 1, &mut [&mut set], why)?;
    if let Some(made) = vm.without_again(set, names)
        && (vm.is_sequential() || vm.notes_removed(set, names))
    {
        return Ok(made);
    }
    vm.ask_time(20 * vm.length(names))?;
    let shape = vm.shape_of(set);
    let mut removed = vm.ops.words.take();
    for i in 0..vm.length(names) {
        let why = "while evaluating the values of the second argument passed to builtins.removeAttrs";
        let name = vm.ready_value(Caller::Builtin(a), vm.heap.item(names, i), &mut [&mut set, &mut names]);
        let name = name.and_then(|name| vm.need_symbol(name));
        let name = vm.explain(name, why)?;
        match vm.shapes.find(shape, name) {
            Some(slot) => removed.push(slot),
            None => _ = vm.note_name(name),
        }
    }
    removed.sort_unstable();
    removed.dedup();
    let made = vm.without(set, names, &removed);
    vm.ops.words.put(removed);
    Ok(made)
}

impl Vm {
    /// Notes the names of a list that a set does not have, as `removeAttrs` does. False if a name has no value yet.
    fn notes_removed(&mut self, set: Word, names: Word) -> bool {
        let shape = self.shape_of(set);
        (0..self.length(names)).all(|i| {
            let name = self.heap.settled(self.heap.item(names, i));
            let Some(name) = name.filter(|&name| is_symbol(name)).map(word_sym) else { return false };
            if self.shapes.find(shape, name).is_none() {
                self.note_name(name);
            }
            true
        })
    }
}

fn intersect_attrs(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.intersectAttrs";
    let mut left = vm.set_from_arg(a, 0, &mut [], why)?;
    vm.ask_names_of(left)?;
    let why = "while evaluating the second argument passed to builtins.intersectAttrs";
    let right = vm.set_from_arg(a, 1, &mut [&mut left], why)?;
    vm.ask_names_of(right)?;
    let shape = vm.shape_of(left);
    let mut entries = vm.ops.pairs.take();
    if vm.set_size(left) < vm.set_size(right) {
        for i in 0..vm.set_size(left) {
            let name = vm.shapes.names(shape)[i as usize];
            entries.extend(vm.get(right, name).map(|cell| (name, cell)));
        }
    } else {
        let right_shape = vm.shape_of(right);
        for i in 0..vm.set_size(right) {
            let name = vm.shapes.names(right_shape)[i as usize];
            if vm.shapes.find(shape, name).is_some() {
                entries.push((name, vm.slot(right, i)));
            }
        }
    }
    if entries.is_empty() && vm.set_size(left).min(vm.set_size(right)) > 0 {
        return Ok(vm.new_empty_set());
    }
    let made = vm.set_from(&entries, vm.origin_of(right));
    vm.ops.pairs.put(entries);
    Ok(made)
}

fn cat_attrs(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.catAttrs";
    let name = vm.need_arg(a, 0, &mut [], Vm::need_name, why)?;
    let why = "while evaluating the second argument passed to builtins.catAttrs";
    let mut list = vm.list_arg(a, 1, &mut [], why)?;
    let mut found = vm.ops.words.take();
    vm.offer_items(list, How::Value);
    for i in 0..vm.length(list) {
        safe_point!(vm, Caller::Builtin(a), [list], [found]);
        let why = "while evaluating an element in the list passed as second argument to builtins.catAttrs";
        let set = vm.set_at(a, vm.heap.item(list, i), &mut [&mut list, &mut found], why)?;
        found.extend(vm.get(set, name));
    }
    vm.ask_room(size_of_val(&found[..]))?;
    let made = vm.heap.list(&found);
    vm.ops.words.put(found);
    Ok(made)
}

fn map_attrs(vm: &mut Vm, a: Args) -> Answer {
    let set = vm.whole_set_from_arg(a, 1, "while evaluating the second argument passed to builtins.mapAttrs")?;
    Ok(vm.mapped(vm.arg(a, 0), set))
}

const PAIR: &str = "in a {name=...; value=...;} pair";

fn list_to_attrs(vm: &mut Vm, a: Args) -> Answer {
    let mut list = vm.list_arg(a, 0, &mut [], "while evaluating the argument passed to builtins.listToAttrs")?;
    let mut named = Vec::with_capacity(vm.length(list));
    let mut origins = None;
    vm.offer_items(list, How::Value);
    for i in 0..vm.length(list) {
        safe_point!(vm, Caller::Builtin(a), [list], [named]);
        let why = "while evaluating an element of the list passed to builtins.listToAttrs";
        let mut entry = vm.set_at(a, vm.heap.item(list, i), &mut [&mut list, &mut named], why)?;
        let name = vm.attr_for(entry, sym::NAME, PAIR)?;
        let why = "while evaluating the `name` attribute of an element of the list passed to builtins.listToAttrs";
        let name = vm.ready_value(Caller::Builtin(a), name, &mut [&mut list, &mut named, &mut entry]);
        let name = name.and_then(|name| vm.need_name(name));
        let name = vm.explain_attribute(name, why, Place::Attribute(vm.origin_of(entry), sym::NAME))?;
        named.push((name, i as u32, vm.get(entry, sym::VALUE).unwrap_or(HOLE)));
        let origin = vm.origin_of(entry);
        origins = Some(if origins.is_none_or(|known| known == origin) { origin } else { NONE });
    }
    vm.ask_names(named.len() as u32)?;
    named.sort_unstable_by_key(|&(name, i, _)| pair(name, i));
    named.dedup_by_key(|entry| entry.0);
    // Of a double name, only the first entry needs a value.
    if named.iter().any(|entry| entry.2 == HOLE) {
        let failed = vm.missing_attribute(sym::VALUE);
        return vm.explain(Err(failed), PAIR);
    }
    let origin = match origins {
        None | Some(0) => 0,
        Some(NONE) => vm.origin(OriginEntry::Each(list)),
        Some(origin) => vm.origin(OriginEntry::Value(origin)),
    };
    let mut entries = vm.ops.pairs.take();
    entries.extend(named.iter().map(|&(name, _, cell)| (name, cell)));
    let made = vm.set_from(&entries, origin);
    vm.ops.pairs.put(entries);
    Ok(made)
}

fn zip_attrs_with(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.zipAttrsWith";
    let mut f = vm.function_arg(a, 0, &mut [], why)?;
    let why = "while evaluating the second argument passed to builtins.zipAttrsWith";
    let mut list = vm.list_arg(a, 1, &mut [&mut f], why)?;
    let mut named = vm.ops.pairs.take();
    vm.offer_items(list, How::Value);
    for i in 0..vm.length(list) {
        safe_point!(vm, Caller::Builtin(a), [f, list], [named]);
        let why = "while evaluating a value of the list passed as second argument to builtins.zipAttrsWith";
        let set = vm.set_at(a, vm.heap.item(list, i), &mut [&mut f, &mut list, &mut named], why)?;
        vm.ask_names_of(set)?;
        let shape = vm.shape_of(set);
        let first = named.len();
        vm.ask_names(first as u32)?;
        named.extend(vm.shapes.names(shape).iter().map(|&name| (name, NULL)));
        for (entry, &cell) in named[first..].iter_mut().zip(vm.slots(set)) {
            entry.1 = cell;
        }
    }
    grouped(vm, named, |vm, name, cells| vm.heap.app(f, &[sym_word(name), cells]))
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn sets() {
        for (expression, expected) in [
            ("builtins.attrNames { b = 1; a = 2; }", "[ \"a\" \"b\" ]"),
            ("builtins.attrValues { b = 1; a = 2; }", "[ 2 1 ]"),
            ("builtins.getAttr \"a\" { }", "error: attribute 'a' missing"),
            ("builtins.hasAttr \"a\" { a = throw \"x\"; }", "true"),
            ("removeAttrs { a = 1; b = 2; c = 3; } [ \"c\" \"x\" \"a\" \"c\" ]", "{ b = 2; }"),
            ("builtins.intersectAttrs { a = 1; b = 2; } { b = 3; c = 4; d = 5; }", "{ b = 3; }"),
            ("builtins.intersectAttrs { a = 1; b = 2; c = 3; } { b = 3; }", "{ b = 3; }"),
            ("builtins.catAttrs \"a\" [ { a = 1; } { } { a = 2; } ]", "[ 1 2 ]"),
            ("builtins.mapAttrs (n: v: n + v) { a = \"1\"; b = \"2\"; }", "{ a = \"a1\"; b = \"b2\"; }"),
            (
                "builtins.listToAttrs [ { name = \"a\"; value = 1; } { name = \"a\"; } { name = \"b\"; value = 2; } ]",
                "{ a = 1; b = 2; }",
            ),
            ("builtins.zipAttrsWith (n: vs: vs) [ { a = 1; } { b = 2; a = 3; } ]", "{ a = [ 1 3 ]; b = [ 2 ]; }"),
            ("let s = { a = 1; }; in [ s (removeAttrs s [ ]) ]", "[ { a = 1; } { a = 1; } ]"),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }
}
