//! Makes a program smaller while the evaluators still disagree in the same way.

use crate::tree::*;

/// All programs that are one step smaller.
pub fn smaller(tree: &Tree) -> Vec<Tree> {
    let mut found = Vec::new();
    let mut count = 0;
    visit(&mut tree.clone(), &mut |_| {
        count += 1;
        false
    });
    for at in 0..count {
        let mut edits = Vec::new();
        let mut index = 0;
        visit(&mut tree.clone(), &mut |part| {
            if index == at {
                edits = edits_of(part);
            }
            index += 1;
            index > at
        });
        for edit in edits {
            let mut changed = tree.clone();
            let mut index = 0;
            visit(&mut changed, &mut |part| {
                if index == at {
                    *part = edit.clone();
                }
                index += 1;
                index > at
            });
            found.push(changed);
        }
    }
    found.sort_by_key(size);
    found
}

pub fn size(tree: &Tree) -> usize {
    to_text(tree, None).len()
}

/// Calls `f` for each part, the outer ones first, until it returns true.
fn visit(tree: &mut Tree, f: &mut dyn FnMut(&mut Tree) -> bool) -> bool {
    f(tree) || parts_of(tree).into_iter().any(|part| visit(part, f))
}

fn parts_of(tree: &mut Tree) -> Vec<&mut Tree> {
    fn in_names(names: &mut [Name]) -> Vec<&mut Tree> {
        names.iter_mut().filter_map(|name| if let Name::Value(value) = name { Some(value) } else { None }).collect()
    }
    fn in_bindings(bindings: &mut [Binding]) -> Vec<&mut Tree> {
        let mut found = Vec::new();
        for binding in bindings {
            match binding {
                Binding::Value(names, value) => {
                    found.extend(in_names(names));
                    found.push(value);
                }
                Binding::Inherit(_) => {}
                Binding::InheritFrom(from, _) => found.push(from),
            }
        }
        found
    }
    match tree {
        Tree::Word(_) => vec![],
        Tree::Text(parts) | Tree::Indented(parts) | Tree::Path(parts) => {
            parts.iter_mut().filter_map(|part| if let Part::Value(value) = part { Some(value) } else { None }).collect()
        }
        Tree::List(items) | Tree::Call(items) => items.iter_mut().collect(),
        Tree::Set { bindings, .. } => in_bindings(bindings),
        Tree::Let(bindings, body) => {
            let mut found = in_bindings(bindings);
            found.push(body);
            found
        }
        Tree::With(a, b) | Tree::Assert(a, b) => vec![a, b],
        Tree::If(parts) => parts.iter_mut().collect(),
        Tree::Function(param, body) => {
            let mut found = Vec::new();
            if let Param::Pattern { names, .. } = param {
                found.extend(names.iter_mut().filter_map(|(_, default)| default.as_mut()));
            }
            found.push(body);
            found
        }
        Tree::Select(from, names, default) => {
            let mut found = vec![&mut **from];
            found.extend(in_names(names));
            found.extend(default.as_deref_mut());
            found
        }
        Tree::Has(from, names) => {
            let mut found = vec![&mut **from];
            found.extend(in_names(names));
            found
        }
        Tree::Unary(_, operand) => vec![operand],
        Tree::Binary(_, sides) => sides.iter_mut().collect(),
    }
}

fn without<T: Clone>(items: &[T], i: usize) -> Vec<T> {
    let mut items = items.to_vec();
    items.remove(i);
    items
}

fn fewer_bindings(bindings: &[Binding]) -> Vec<Vec<Binding>> {
    let mut found: Vec<Vec<Binding>> = (0..bindings.len()).map(|i| without(bindings, i)).collect();
    for (i, binding) in bindings.iter().enumerate() {
        let mut changed = bindings.to_vec();
        match binding {
            Binding::Value(names, value) if names.len() > 1 => {
                changed[i] = Binding::Value(names[1..].to_vec(), value.clone());
                found.push(changed.clone());
                changed[i] = Binding::Value(names[..1].to_vec(), value.clone());
            }
            Binding::Value(names, value) => {
                let [Name::Value(Tree::Text(parts))] = &names[..] else {
                    continue;
                };
                let [Part::Raw(name)] = &parts[..] else {
                    continue;
                };
                changed[i] = Binding::Value(vec![plain(name)], value.clone());
            }
            Binding::InheritFrom(from, names) if names.len() == 1 => {
                changed[i] = bind(&names[0], select(from.clone(), &names[0]));
            }
            Binding::InheritFrom(from, names) if !names.is_empty() => {
                changed[i] = Binding::InheritFrom(from.clone(), names[1..].to_vec());
            }
            Binding::InheritFrom(..) | Binding::Inherit(_) => continue,
        }
        found.push(changed);
    }
    found
}

fn edits_of(tree: &mut Tree) -> Vec<Tree> {
    let mut edits: Vec<Tree> = match tree {
        Tree::Word(text) if text.len() < 6 => vec![],
        _ => ["1", "null", "{ }", "[ ]", "\"a\"", "true", "x: x", "throw \"x\"", "derivation"].map(word).to_vec(),
    };
    edits.extend(parts_of(tree).into_iter().map(|part| part.clone()));
    match &*tree {
        Tree::List(items) => edits.extend((0..items.len()).map(|i| Tree::List(without(items, i)))),
        Tree::Call(items) if items.len() > 2 => edits.extend((1..items.len()).map(|i| Tree::Call(without(items, i)))),
        Tree::Text(parts) if parts.len() > 1 => edits.extend((0..parts.len()).map(|i| Tree::Text(without(parts, i)))),
        Tree::Indented(parts) if parts.len() > 1 => {
            edits.extend((0..parts.len()).map(|i| Tree::Indented(without(parts, i))));
        }
        Tree::Set { rec, bindings } => {
            edits.extend(fewer_bindings(bindings).into_iter().map(|bindings| Tree::Set { rec: *rec, bindings }));
            if *rec {
                edits.push(Tree::Set { rec: false, bindings: bindings.clone() });
            }
        }
        Tree::Let(bindings, body) => {
            edits.extend(fewer_bindings(bindings).into_iter().map(|bindings| Tree::Let(bindings, body.clone())));
        }
        Tree::Select(from, names, default) => {
            if default.is_some() {
                edits.push(Tree::Select(from.clone(), names.clone(), None));
            }
            if names.len() > 1 {
                edits.extend((0..names.len()).map(|i| Tree::Select(from.clone(), without(names, i), default.clone())));
            }
        }
        Tree::Has(from, names) if names.len() > 1 => {
            edits.extend((0..names.len()).map(|i| Tree::Has(from.clone(), without(names, i))));
        }
        Tree::Function(Param::Pattern { all, names, open }, body) => {
            let pattern = |all: &Option<(String, bool)>, names: Vec<(String, Option<Tree>)>, open| {
                Tree::Function(Param::Pattern { all: all.clone(), names, open }, body.clone())
            };
            edits.extend((0..names.len()).map(|i| pattern(all, without(names, i), *open)));
            if all.is_some() {
                edits.push(pattern(&None, names.clone(), *open));
            }
            if *open {
                edits.push(pattern(all, names.clone(), false));
            }
            for (i, (name, default)) in names.iter().enumerate() {
                if default.is_some() {
                    let mut names = names.clone();
                    names[i] = (name.clone(), None);
                    edits.push(pattern(all, names, *open));
                }
            }
        }
        _ => {}
    }
    edits
}
