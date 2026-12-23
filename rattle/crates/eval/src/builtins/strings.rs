//! Strings and the formats that are strings.

use super::{Answer, Args, builtins};
use crate::error::{Class, Failed, Msg};
use crate::ops::Coerce;
use crate::regex::{Groups, Regex};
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
    sym_word(vm.syms.intern(part))
}

fn to_string(vm: &mut Vm, a: Args) -> Answer {
    vm.coerced(vm.arg(a, 0), Coerce::MORE)
}

fn substring(vm: &mut Vm, a: Args) -> Answer {
    let start = vm.need_int(vm.arg(a, 0))?;
    if start < 0 {
        return Err(vm.failed(Class::Eval, "negative start position in 'substring'"));
    }
    let len = vm.need_int(vm.arg(a, 1))?;
    let text = vm.coerced(vm.arg(a, 2), Coerce::COPY)?;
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
    let text = vm.coerced(vm.arg(a, 0), Coerce::COPY)?;
    let n = vm.text_of(text).len();
    Ok(vm.heap.int(n as i64))
}

fn concat_strings_sep(vm: &mut Vm, a: Args) -> Answer {
    let separator = vm.need_string(vm.arg(a, 0))?;
    let list = vm.need_list(vm.arg(a, 1))?;
    let mut context = vm.heap.context(separator);
    let mut text = Vec::new();
    for i in 0..vm.length(list) {
        if i > 0 {
            text.extend_from_slice(vm.text_of(separator));
        }
        vm.coerce(vm.heap.item(list, i), Coerce::COPY, &mut text, &mut context)?;
    }
    Ok(vm.heap.string(&text, context))
}

fn replace_strings(vm: &mut Vm, a: Args) -> Answer {
    let from = vm.need_list(vm.arg(a, 0))?;
    let to = vm.need_list(vm.arg(a, 1))?;
    let n = vm.length(from);
    if n != vm.length(to) {
        let msg = "'from' and 'to' arguments passed to builtins.replaceStrings have different lengths";
        return Err(vm.failed(Class::Eval, msg));
    }
    let mut patterns = Vec::with_capacity(n);
    for i in 0..n {
        let pattern = vm.need_string(vm.heap.item(from, i))?;
        patterns.push(vm.text_of(pattern).to_vec());
    }
    let text = vm.need_string(vm.arg(a, 2))?;
    let mut context = vm.heap.context(text);
    let source = vm.text_of(text).to_vec();
    let mut used = vec![false; n];
    let mut out = Vec::with_capacity(source.len());
    let mut at = 0;
    // An empty pattern matches at the end, too.
    while at <= source.len() {
        let found = patterns.iter().position(|pattern| source[at..].starts_with(pattern));
        let mut step = 0;
        if let Some(i) = found {
            let new = vm.need_string(vm.heap.item(to, i))?;
            if !used[i] {
                context = vm.ctxs.join(context, vm.heap.context(new));
                used[i] = true;
            }
            out.extend_from_slice(vm.text_of(new));
            step = patterns[i].len();
        }
        if step == 0 {
            out.extend_from_slice(&source[at..(at + 1).min(source.len())]);
            step = 1;
        }
        at += step;
    }
    Ok(vm.heap.string(&out, context))
}

fn compiled(vm: &mut Vm, expression: Word) -> Result<Rc<Regex>, Failed> {
    let name = vm.need_name(expression)?;
    match vm.regexes.get(name, vm.syms.text(name)) {
        Some(regex) => Ok(regex),
        None => {
            let msg = Msg::new("invalid regular expression '").bytes(vm.syms.text(name)).text("'");
            Err(vm.failed(Class::Eval, msg))
        }
    }
}

/// The texts of the groups. A group without a match gives null.
fn group_texts(vm: &mut Vm, text: Word, groups: &Groups) -> Word {
    let texts: Vec<Word> =
        groups[1..].iter().map(|group| group.map_or(NULL, |(start, end)| part_of(vm, text, start..end))).collect();
    vm.heap.list(&texts)
}

fn match_(vm: &mut Vm, a: Args) -> Answer {
    let regex = compiled(vm, vm.arg(a, 0))?;
    let text = vm.need_string(vm.arg(a, 1))?;
    let groups = regex.match_all(vm.text_of(text));
    Ok(groups.map_or(NULL, |groups| group_texts(vm, text, &groups)))
}

fn split(vm: &mut Vm, a: Args) -> Answer {
    let regex = compiled(vm, vm.arg(a, 0))?;
    let text = vm.need_string(vm.arg(a, 1))?;
    let size = vm.text_of(text).len();
    let (mut items, mut last, mut from) = (Vec::new(), 0, 0);
    while let Some(groups) = regex.find(vm.text_of(text), from) {
        let (start, end) = groups[0].expect("the whole match");
        items.push(part_of(vm, text, last..start));
        items.push(group_texts(vm, text, &groups));
        last = end;
        from = if end == start { end + 1 } else { end };
        if from > size {
            break;
        }
    }
    if items.is_empty() {
        return Ok(vm.heap.list(&[vm.arg(a, 1)]));
    }
    items.push(part_of(vm, text, last..size));
    Ok(vm.heap.list(&items))
}

fn parse_drv_name(vm: &mut Vm, a: Args) -> Answer {
    let text = vm.need_plain_text(vm.arg(a, 0))?;
    let (name, version) = version::split_name(&text);
    let (name, version) = (vm.heap.string(name, 0), vm.heap.string(version, 0));
    let mut entries = [(sym::NAME, name), (vm.syms.intern(b"version"), version)];
    Ok(vm.set_of(&mut entries, 0))
}

fn compare_versions(vm: &mut Vm, a: Args) -> Answer {
    let first = vm.need_plain_string(vm.arg(a, 0))?;
    let second = vm.need_plain_string(vm.arg(a, 1))?;
    let order = version::compare(vm.text_of(first), vm.text_of(second));
    Ok(vm.heap.int(order))
}

fn split_version(vm: &mut Vm, a: Args) -> Answer {
    let text = vm.need_plain_text(vm.arg(a, 0))?;
    let parts: Vec<Word> = version::components(&text).iter().map(|part| sym_word(vm.syms.intern(part))).collect();
    Ok(vm.heap.list(&parts))
}

type Writer = fn(&mut Vm, Word, &mut Vec<u8>, &mut CtxId) -> Result<(), Failed>;

fn written(vm: &mut Vm, a: Args, write: Writer) -> Answer {
    let (mut text, mut context) = (Vec::new(), 0);
    write(vm, vm.arg(a, 0), &mut text, &mut context)?;
    Ok(vm.heap.string(&text, context))
}

fn to_json(vm: &mut Vm, a: Args) -> Answer {
    written(vm, a, |vm, value, text, context| vm.json(value, true, text, context))
}

fn to_xml(vm: &mut Vm, a: Args) -> Answer {
    written(vm, a, Vm::xml)
}

fn from_json(vm: &mut Vm, a: Args) -> Answer {
    let text = vm.need_plain_text(vm.arg(a, 0))?;
    result(vm.from_json(&text))
}

fn from_toml(vm: &mut Vm, a: Args) -> Answer {
    let text = vm.need_plain_text(vm.arg(a, 0))?;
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
            ("builtins.split \"\" \"ab\"", "[ \"\" [ ] \"a\" [ ] \"b\" [ ] \"\" ]"),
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
