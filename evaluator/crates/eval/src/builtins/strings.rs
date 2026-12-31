//! Strings and the formats that are strings.

use super::{Answer, Args, builtins};
use crate::ahead::Pace;
use crate::collect::Caller;
use crate::ctx::Union;
use crate::error::{Class, Failed, Msg};
use crate::lanes_text::append;
use crate::ops::{Coerce, Line};
use crate::par::How;
use crate::regex::{self, Regex};
use crate::safe_point;
use crate::sym;
use crate::version;
use crate::vm::Vm;
use crate::word::*;
use std::ops::Range;
use std::rc::Rc;

builtins! {
    "toString" 1 Value to_string;
    "__substring" 3 Cell substring;
    "__stringLength" 1 Value string_length;
    "__concatStringsSep" 2 Cell concat_strings_sep;
    "__replaceStrings" 3 Cell replace_strings;
    "__match" 2 Cell match_;
    "__split" 2 Cell split;
    "__parseDrvName" 1 Value parse_drv_name;
    "__compareVersions" 2 Cell compare_versions;
    "__splitVersion" 1 Value split_version;
    "__toXML" 1 Value to_xml;
    "__toJSON" 1 Value to_json;
    "__fromJSON" 1 Value from_json;
    "fromTOML" 1 Value from_toml;
}

/// A result of this size becomes a symbol, because such strings repeat often and are used as names.
const SYMBOL_SIZE: usize = 32;

/// A part of a string that is a value.
fn part_of(vm: &mut Vm, text: Word, range: Range<usize>) -> Word {
    if range.len() > SYMBOL_SIZE {
        return vm.heap.slice(&vm.syms, text, range, 0);
    }
    let mut bytes = [0; SYMBOL_SIZE];
    let part = &mut bytes[..range.len()];
    part.copy_from_slice(&vm.text_of(text)[range]);
    match vm.syms.intern_part(part) {
        Some(symbol) => sym_word(symbol),
        None => vm.heap.string(part, 0),
    }
}

fn to_string(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.toString";
    vm.text_arg(a, 0, Coerce::MORE, why)
}

fn substring(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument (the start offset) passed to builtins.substring";
    let start = vm.need_arg(a, 0, &mut [], Vm::need_int, why)?;
    if start < 0 {
        return Err(vm.failed(Class::Eval, "negative start position in 'substring'"));
    }
    let why = "while evaluating the second argument (the substring length) passed to builtins.substring";
    let len = vm.need_arg(a, 1, &mut [], Vm::need_int, why)?;
    let why = "while evaluating the third argument (the string) passed to builtins.substring";
    let text = vm.text_arg(a, 2, Coerce::COPY, why)?;
    let size = vm.text_of(text).len();
    let start = (start as usize).min(size);
    // A negative length takes the rest.
    let len = usize::try_from(len).unwrap_or(usize::MAX).min(size - start);
    let context = vm.heap.context(text);
    if context == 0 {
        return Ok(part_of(vm, text, start..start + len));
    }
    Ok(vm.heap.slice(&vm.syms, text, start..start + len, context))
}

fn string_length(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the argument passed to builtins.stringLength";
    let text = vm.text_arg(a, 0, Coerce::COPY, why)?;
    let n = vm.text_of(text).len();
    Ok(vm.heap.int(n as i64))
}

fn concat_strings_sep(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument (the separator string) passed to builtins.concatStringsSep";
    let mut separator = vm.need_arg(a, 0, &mut [], Vm::need_string, why)?;
    let why =
        "while evaluating the second argument (the list of strings to concat) passed to builtins.concatStringsSep";
    let list = vm.list_arg(a, 1, &mut [&mut separator], why)?;
    let places = Places { separator: vm.keep(separator), list: vm.keep(list), long: vm.keep(NULL) };
    let made = joined(vm, a, &places);
    vm.forget(places.separator);
    made
}

/// The words of `concatStringsSep`: see `Vm::keep`.
struct Places {
    separator: usize,
    list: usize,
    /// See `Joined::has_long`.
    long: usize,
}

fn joined(vm: &mut Vm, a: Args, places: &Places) -> Answer {
    let (separator, list) = (vm.kept(places.separator), vm.kept(places.list));
    let mut contexts = Union::default();
    contexts.add(vm.heap.context(separator));
    let mut text = Joined::default();
    let mut end = 0;
    vm.offer_items(list, How::Text);
    let mut pace = Pace::default();
    vm.ask_room(vm.text_of(separator).len().saturating_mul(vm.length(list)))?;
    for i in 0..vm.length(list) {
        safe_point!(vm, Caller::Builtin(a), [], []);
        vm.go_at(&mut pace, 20 + text.after.len().abs_diff(end) / 8, text.before.len() + text.after.len())?;
        end = text.after.len();
        if i > 0 {
            append(vm.text_of(vm.kept(places.separator)), &mut text.after);
        }
        let cell = vm.heap.item(vm.kept(places.list), i);
        if i < FEW_ITEMS && text.add_long(vm, cell, places.long, &mut contexts) {
            continue;
        }
        end = text.after.len();
        let why = "while evaluating one element of the list of strings to concat passed to builtins.concatStringsSep";
        let line = Line::of_value(Caller::Builtin(a), why);
        vm.coerce_with(cell, Coerce::COPY, line, &mut text.after, &mut contexts)?;
        if text.after.len() - end >= LONG {
            let copy = text.after.split_off(end);
            let cell = vm.heap.item(vm.kept(places.list), i);
            if !text.add_long(vm, cell, places.long, &mut contexts) {
                text.after.extend(copy);
            }
        }
    }
    let long = text.has_long.then(|| vm.kept(places.long));
    vm.ask_room(text.before.len() + long.map_or(0, |long| vm.text_of(long).len()) + text.after.len())?;
    let context = vm.ctxs.union(&contexts);
    Ok(match long {
        Some(long) => vm.heap.surround(&vm.syms, &text.before, long, &text.after, context),
        None => vm.heap.string(&text.after, context),
    })
}

/// From this size on, an item of `concatStringsSep` can be a text that a loop makes longer.
const LONG: usize = 1024;
/// Only so many items are looked at before they are copied: a loop that makes a text longer has short lists.
const FEW_ITEMS: usize = 8;

/// The text of `concatStringsSep`. If one string is longer than all before it, it stays where it is, so that the heap can add to it.
#[derive(Default)]
struct Joined {
    before: Vec<u8>,
    /// Such a string is in `Places::long`.
    has_long: bool,
    after: Vec<u8>,
}

impl Joined {
    /// Adds the value of a cell if it is known and is such a string.
    fn add_long(&mut self, vm: &mut Vm, cell: Word, place: usize, contexts: &mut Union) -> bool {
        let Some(new) = vm.known_now(cell).filter(|&value| vm.heap.is_string(value)) else { return false };
        let size = vm.text_of(new).len();
        if size < LONG {
            return false;
        }
        let long = if self.has_long { vm.text_of(vm.kept(place)) } else { &[] };
        if size <= self.before.len() + long.len() + self.after.len() {
            return false;
        }
        self.before.extend_from_slice(long);
        self.before.append(&mut self.after);
        self.has_long = true;
        vm.keep_other(place, new);
        contexts.add(vm.heap.context(new));
        true
    }
}

/// `replaceStrings` copies parts of this size, so that a helper can ask between them.
const PLAIN_PART: usize = 1 << 16;

fn replace_strings(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.replaceStrings";
    let mut from = vm.list_arg(a, 0, &mut [], why)?;
    let why = "while evaluating the second argument passed to builtins.replaceStrings";
    let mut to = vm.list_arg(a, 1, &mut [&mut from], why)?;
    let n = vm.length(from);
    if n != vm.length(to) {
        let msg = "'from' and 'to' arguments passed to builtins.replaceStrings have different lengths";
        return Err(vm.failed(Class::Eval, msg));
    }
    // Each step looks at all patterns.
    let step_cost = 20 + 4 * n;
    vm.ask_time(step_cost)?;
    let mut patterns = Vec::with_capacity(n);
    for i in 0..n {
        vm.go_on_ahead()?;
        let why = "while evaluating one of the strings to replace passed to builtins.replaceStrings";
        let pattern = vm.ready(Caller::Builtin(a), vm.heap.item(from, i), &mut [&mut from, &mut to]);
        let pattern = pattern.and_then(|pattern| vm.need_string(pattern));
        let pattern = vm.explain(pattern, why)?;
        patterns.push(vm.text_of(pattern).to_vec());
    }
    let mut can_start = [false; 256];
    for pattern in &patterns {
        match pattern.first() {
            Some(&byte) => can_start[byte as usize] = true,
            None => can_start = [true; 256],
        }
    }
    let why = "while evaluating the third argument passed to builtins.replaceStrings";
    let text = vm.need_arg(a, 2, &mut [&mut to], Vm::need_string, why)?;
    let mut contexts = Union::default();
    contexts.add(vm.heap.context(text));
    vm.ask_room(vm.text_of(text).len())?;
    let source = vm.text_of(text).to_vec();
    let mut pace = Pace::default();
    let mut used = vec![false; n];
    let mut out = Vec::with_capacity(source.len());
    let mut at = 0;
    // An empty pattern matches at the end, too.
    while at <= source.len() {
        let rest = &source[at..source.len().min(at + PLAIN_PART)];
        let plain = rest.iter().position(|&byte| can_start[byte as usize]).unwrap_or(rest.len());
        out.extend_from_slice(&rest[..plain]);
        at += plain;
        let found = patterns.iter().position(|pattern| source[at..].starts_with(pattern));
        let mut step = 0;
        if let Some(i) = found {
            let why = "while evaluating one of the replacement strings passed to builtins.replaceStrings";
            let new = vm.ready(Caller::Builtin(a), vm.heap.item(to, i), &mut [&mut to]);
            let new = new.and_then(|new| vm.need_string(new));
            let new = vm.explain(new, why)?;
            if !used[i] {
                contexts.add(vm.heap.context(new));
                used[i] = true;
            }
            let size = vm.text_of(new).len();
            if size > PLAIN_PART {
                vm.ask_room(out.len() + size)?;
            }
            append(vm.text_of(new), &mut out);
            step = patterns[i].len();
            vm.go_at(&mut pace, size / 8, out.len())?;
        }
        if step == 0 {
            out.extend_from_slice(&source[at..(at + 1).min(source.len())]);
            step = 1;
        }
        at += step;
        vm.go_at(&mut pace, step_cost + plain / 2, out.len())?;
    }
    Ok(vm.heap.string(&out, vm.ctxs.union(&contexts)))
}

/// The regular expression that is the first argument.
fn compiled(vm: &mut Vm, a: Args, why: &str) -> Result<Rc<Regex>, Failed> {
    let name = vm.need_arg(a, 0, &mut [], Vm::need_symbol, why)?;
    vm.ask_time(20 * vm.syms.text(name).len())?;
    vm.regexes.get(name, vm.syms.text(name)).map_err(|error| fail_regex(vm, name, error))
}

fn fail_regex(vm: &mut Vm, name: Sym, error: regex::Error) -> Failed {
    let start = match error {
        regex::Error::Invalid => "invalid regular expression '",
        regex::Error::TooLarge => "memory limit exceeded by regular expression '",
    };
    vm.failed(Class::Eval, Msg::new(start).bytes(vm.syms.text(name)).text("'"))
}

/// After a run of the matcher without a match.
fn check_matcher(vm: &mut Vm, expression: Word) -> Result<(), Failed> {
    let Some(error) = vm.regexes.matcher.failure() else { return Ok(()) };
    let name = vm.need(Vm::need_symbol, expression, "")?;
    Err(fail_regex(vm, name, error))
}

/// The texts of the groups of the last match. A group without a match gives null.
fn group_texts(vm: &mut Vm, regex: &Regex, text: Word) -> Word {
    let mut texts = vm.ops.words.take();
    for i in 0..regex.groups() {
        let group = vm.regexes.matcher.group(i);
        texts.push(group.map_or(NULL, |(start, end)| part_of(vm, text, start..end)));
    }
    let made = vm.heap.list(&texts);
    vm.ops.words.put(texts);
    made
}

fn match_(vm: &mut Vm, a: Args) -> Answer {
    let regex = compiled(vm, a, "while evaluating the first argument passed to builtins.match")?;
    let why = "while evaluating the second argument passed to builtins.match";
    let text = vm.need_arg(a, 1, &mut [], Vm::need_string, why)?;
    vm.ask_time(regex.time_for(vm.text_of(text).len()))?;
    if vm.regexes.matcher.match_all(&regex, vm.heap.text_of(&vm.syms, text)) {
        return Ok(group_texts(vm, &regex, text));
    }
    check_matcher(vm, vm.arg(a, 0))?;
    Ok(NULL)
}

fn split(vm: &mut Vm, a: Args) -> Answer {
    let regex = compiled(vm, a, "while evaluating the first argument passed to builtins.split")?;
    let why = "while evaluating the second argument passed to builtins.split";
    let text = vm.need_arg(a, 1, &mut [], Vm::need_string, why)?;
    vm.ask_time(regex.time_for(vm.text_of(text).len()))?;
    let (mut items, mut last, mut was_empty) = (Vec::new(), 0, false);
    let mut pace = Pace::default();
    while vm.regexes.matcher.find(&regex, vm.heap.text_of(&vm.syms, text), last, was_empty) {
        vm.go_at(&mut pace, 100, items.len() * size_of::<Word>())?;
        let (start, end) = (vm.regexes.matcher.start, vm.regexes.matcher.end());
        items.push(part_of(vm, text, last..start));
        items.push(group_texts(vm, &regex, text));
        last = end;
        was_empty = start == end;
    }
    if items.is_empty() {
        check_matcher(vm, vm.arg(a, 0))?;
        return Ok(vm.heap.list(&[vm.arg(a, 1)]));
    }
    let size = vm.text_of(text).len();
    items.push(part_of(vm, text, last..size));
    Ok(vm.heap.list(&items))
}

fn parse_drv_name(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.parseDrvName";
    let text = vm.need_arg(a, 0, &mut [], Vm::need_plain_text, why)?;
    let (name, version) = version::split_name(&text);
    let (name, version) = (vm.heap.string(name, 0), vm.heap.string(version, 0));
    let mut entries = [(sym::NAME, name), (vm.name_of(b"version"), version)];
    Ok(vm.set_of(&mut entries, 0))
}

fn compare_versions(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.compareVersions";
    let mut first = vm.need_arg(a, 0, &mut [], Vm::need_plain_string, why)?;
    let why = "while evaluating the second argument passed to builtins.compareVersions";
    let second = vm.need_arg(a, 1, &mut [&mut first], Vm::need_plain_string, why)?;
    vm.ask_time(4 * (vm.text_of(first).len() + vm.text_of(second).len()))?;
    let order = version::compare(vm.text_of(first), vm.text_of(second));
    Ok(vm.heap.int(order))
}

fn split_version(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.splitVersion";
    let text = vm.need_arg(a, 0, &mut [], Vm::need_plain_text, why)?;
    vm.ask_time(20 * text.len())?;
    let parts: Vec<Word> = version::components(&text).iter().map(|part| sym_word(vm.syms.intern(part))).collect();
    Ok(vm.heap.list(&parts))
}

type Writer = fn(&mut Vm, Caller, Word, &mut Vec<u8>, &mut Union) -> Result<(), Failed>;

fn written(vm: &mut Vm, a: Args, write: Writer) -> Answer {
    let (mut text, mut contexts) = (Vec::new(), Union::default());
    write(vm, Caller::Builtin(a), vm.arg(a, 0), &mut text, &mut contexts)?;
    Ok(vm.heap.string(&text, vm.ctxs.union(&contexts)))
}

fn to_json(vm: &mut Vm, a: Args) -> Answer {
    written(vm, a, |vm, caller, value, text, context| vm.json(caller, value, true, text, context))
}

fn to_xml(vm: &mut Vm, a: Args) -> Answer {
    written(vm, a, |vm, _, value, text, context| vm.xml(value, text, context))
}

fn from_json(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.fromJSON";
    let text = vm.need_arg(a, 0, &mut [], Vm::need_plain_text, why)?;
    result(vm.from_json(&text))
}

fn from_toml(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the argument passed to builtins.fromTOML";
    let text = vm.need_arg(a, 0, &mut [], Vm::need_plain_text, why)?;
    result(vm.from_toml(&text))
}

pub(super) fn result(word: Word) -> Answer {
    if word == ERR { Err(Failed) } else { Ok(word) }
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn strings() {
        for (expression, expected) in [
            ("builtins.substring 1 2 \"abcd\"", "\"bc\""),
            ("builtins.substring 1 (-1) \"abcd\"", "\"bcd\""),
            ("builtins.substring 9 1 \"abcd\"", "\"\""),
            ("builtins.stringLength \"abcd\"", "4"),
            ("builtins.concatStringsSep \", \" [ \"a\" \"b\" ]", "\"a, b\""),
            ("builtins.replaceStrings [ \"a\" \"\" ] [ \"b\" \"-\" ] \"xay\"", "\"-xb-y-\""),
            ("builtins.match \"a(b)?(c)\" \"ac\"", "[ null \"c\" ]"),
            ("builtins.match \"a\" \"b\"", "null"),
            ("builtins.split \"(b)\" \"abc\"", "[ \"a\" [ \"b\" ] \"c\" ]"),
            ("builtins.split \"b*\" \"ab\"", "[ \"\" [ ] \"a\" [ ] \"\" [ ] \"\" ]"),
            ("builtins.split \"x\" \"ab\"", "[ \"ab\" ]"),
            ("builtins.parseDrvName \"nix-0.12pre\"", "{ name = \"nix\"; version = \"0.12pre\"; }"),
            ("builtins.compareVersions \"1.10\" \"1.9\"", "1"),
            ("builtins.splitVersion \"1.2-a\"", "[ \"1\" \"2\" \"a\" ]"),
            ("builtins.match \"(\" \"b\"", "error: invalid regular expression '('"),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }
}
