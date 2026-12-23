//! Attribute paths, and calls of functions with the arguments of the command line.

use crate::cli::evaluation::FirstPass;
use nixeval::error::{Class, Failed, Msg, Place};
use nixeval::origin::OriginEntry;
use nixeval::sym;
use nixeval::vm::Vm;
use nixeval::word::{BodyId, NONE, Sym, Word};

/// `parseAttrPath` in N/attr-path.cc.
fn parts(path: &[u8]) -> Result<Vec<Vec<u8>>, Msg> {
    let (mut parts, mut part) = (Vec::new(), Vec::new());
    let mut rest = path.iter();
    while let Some(&c) = rest.next() {
        match c {
            b'.' => parts.push(std::mem::take(&mut part)),
            b'"' => loop {
                match rest.next() {
                    Some(b'"') => break,
                    Some(&c) => part.push(c),
                    None => return Err(Msg::new("missing closing quote in selection path '").bytes(path).text("'")),
                }
            },
            _ => part.push(c),
        }
    }
    if !part.is_empty() {
        parts.push(part);
    }
    Ok(parts)
}

/// The value at a path. `args` is a set, for each function on the way. `findAlongAttrPath` in N/attr-path.cc.
pub fn select(vm: &mut Vm, first: &mut FirstPass, root: Word, path: &[u8], args: Word) -> Result<Word, Failed> {
    let parts = parts(path).map_err(|msg| vm.failed(Class::Syntax, msg))?;
    let (mut value, mut at) = (root, vm.place_of_value(root));
    for part in &parts {
        value = auto_call(vm, first, value, at, args)?;
        let index = std::str::from_utf8(part).ok().and_then(|digits| digits.parse::<u32>().ok());
        let cell = match index {
            Some(index) => element(vm, value, index, path)?,
            None => attribute(vm, value, part, path)?,
        };
        at = vm.place_of_call(cell);
        value = vm.forced_at(cell, at)?;
    }
    Ok(value)
}

fn wrong_type(vm: &mut Vm, path: &[u8], expected: &str, value: Word) -> Failed {
    let start = Msg::new("the expression selected by the selection path '").bytes(path);
    let msg = start.text(&format!("' should be {expected} but is ")).bytes(&vm.type_text(value));
    vm.failed(Class::Type, msg)
}

fn element(vm: &mut Vm, list: Word, index: u32, path: &[u8]) -> Result<Word, Failed> {
    if !vm.heap.is_list(list) {
        return Err(wrong_type(vm, path, "a list", list));
    }
    if index as usize >= vm.length(list) {
        let msg = Msg::from(format!("list index {index} in selection path '")).bytes(path).text("' is out of range");
        return Err(vm.failed(Class::Eval, msg));
    }
    Ok(vm.heap.item(list, index as usize))
}

fn attribute(vm: &mut Vm, set: Word, name: &[u8], path: &[u8]) -> Result<Word, Failed> {
    if !vm.is_set(set) {
        return Err(wrong_type(vm, path, "a set", set));
    }
    if name.is_empty() {
        let msg = Msg::new("empty attribute name in selection path '").bytes(path).text("'");
        return Err(vm.failed(Class::Eval, msg));
    }
    let symbol = vm.name_of(name);
    if let Some(cell) = vm.get(set, symbol) {
        return Ok(cell);
    }
    let shape = vm.shape_of(set);
    let near = near_names(name, vm.shapes.names(shape).iter().map(|&other| vm.syms.text(other)));
    let msg = Msg::new("attribute '").bytes(name).text("' in selection path '").bytes(path).text("' not found");
    let msg = msg.bytes(&did_you_mean(&near));
    Err(vm.failed(Class::Eval, msg))
}

/// At most five names within two changes, the best one first. `Suggestions` in N/../libutil/suggestions.cc.
fn near_names<'n>(name: &[u8], all: impl Iterator<Item = &'n [u8]>) -> Vec<&'n [u8]> {
    const FAR: usize = 3;
    let is_near = |other: &&[u8]| other.len().abs_diff(name.len()) < FAR;
    let mut near: Vec<(usize, &[u8])> = all.filter(is_near).map(|other| (distance(name, other), other)).collect();
    near.retain(|entry| entry.0 < FAR);
    near.sort_unstable();
    near.truncate(5);
    near.into_iter().map(|entry| entry.1).collect()
}

/// The Levenshtein distance.
fn distance(a: &[u8], b: &[u8]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut corner = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (above + 1).min(row[j] + 1).min(corner + (x != y) as usize);
            corner = above;
        }
    }
    row[b.len()]
}

fn did_you_mean(names: &[&[u8]]) -> Vec<u8> {
    let Some((last, others)) = names.split_last() else { return Vec::new() };
    let mut text = b"\nDid you mean ".to_vec();
    if !others.is_empty() {
        text.extend_from_slice(b"one of ");
        text.extend_from_slice(&others.join(&b", "[..]));
        text.extend_from_slice(b" or ");
    }
    text.extend_from_slice(last);
    text.push(b'?');
    text
}

/// Calls a function that takes a set pattern. `autoCallFunction` in N/eval.cc.
///
/// `at` is the place of the call: the place of the function, if Nix has evaluated it before.
pub fn auto_call(vm: &mut Vm, first: &mut FirstPass, function: Word, at: Place, args: Word) -> Result<Word, Failed> {
    let (mut function, mut at) = (function, at);
    while vm.is_set(function) {
        let Some(functor) = vm.get(function, sym::FUNCTOR) else { return Ok(function) };
        function = first.again_or(vm, |vm| vm.called_at(functor, &[function], at))?;
        at = vm.place_of_value(function);
    }
    let Some((body, _)) = vm.heap.lambda(function) else { return Ok(function) };
    let form = vm.code.body(body).form;
    if form == NONE {
        return Ok(function);
    }
    let argument = if vm.code.forms[form as usize].ellipsis { args } else { accepted(vm, body, args)? };
    first.again_or(vm, |vm| vm.called_at(function, &[argument], at))
}

/// The arguments that a function without `...` can take.
fn accepted(vm: &mut Vm, body: BodyId, args: Word) -> Result<Word, Failed> {
    let form = vm.code.forms[vm.code.body(body).form as usize].clone();
    let (mut taken, mut missing): (Vec<(Sym, Word)>, Vec<Sym>) = Default::default();
    for (&name, &default) in form.names.iter().zip(&form.defaults) {
        match vm.get(args, name) {
            Some(cell) => taken.push((name, cell)),
            None if default != NONE => {}
            None => missing.push(name),
        }
    }
    if let Some(name) = vm.first_made(&missing) {
        return Err(missing_argument(vm, body, name));
    }
    Ok(vm.set_from(&taken, 0))
}

fn missing_argument(vm: &mut Vm, body: BodyId, name: Sym) -> Failed {
    let start = Msg::new("cannot evaluate a function that has an argument without a value ('");
    let msg = start.bytes(vm.syms.text(name)).text(
        "')
Nix attempted to evaluate a function as a top level expression; in
this case it must have its arguments supplied either by default
values, or passed explicitly with '--arg' or '--argstr'. See
https://nix.dev/manual/nix/stable/language/syntax.html#functions.",
    );
    let failed = vm.failed(Class::MissingArg, msg);
    let origin = vm.origin(OriginEntry::Formals(body));
    vm.error.current.at = vm.attr_place(origin, name).map_or(Place::Unknown, Place::Source);
    failed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(path: &str) -> Vec<String> {
        let parts = parts(path.as_bytes()).expect("a path");
        parts.into_iter().map(|part| String::from_utf8(part).unwrap()).collect()
    }

    #[test]
    fn attribute_paths() {
        assert_eq!(split("a.b"), ["a", "b"]);
        assert_eq!(split("a.\"b.c\"d.1"), ["a", "b.cd", "1"]);
        assert_eq!(split("a."), ["a"]);
        assert_eq!(split(".a..b"), ["", "a", "", "b"]);
        assert_eq!(split(""), [""; 0]);
        assert!(parts(b"\"a").is_err());
    }

    #[test]
    fn suggestions() {
        let all: [&[u8]; 4] = [b"abc", b"a", b"abcdefg", b"ab"];
        let near = near_names(b"abd", all.into_iter());
        assert_eq!(near, [&b"ab"[..], b"abc", b"a"]);
        assert_eq!(did_you_mean(&near), b"\nDid you mean one of ab, abc or a?");
        assert_eq!(did_you_mean(&near[..1]), b"\nDid you mean ab?");
        assert_eq!(did_you_mean(&[]), b"");
    }
}
