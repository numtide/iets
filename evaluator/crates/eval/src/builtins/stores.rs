//! Derivations, hashes, contexts and sources from other places.

use super::{Answer, Args, builtins};
use crate::ctx::{Elem, tag};
use crate::error::{Class, Failed, Msg, Place};
use crate::files::base_name;
use crate::hash;
use crate::ops::Coerce;
use crate::spath::{self, Method};
use crate::sym;
use crate::vm::Vm;
use crate::word::*;

builtins! {
    "derivationStrict" 1 Value derivation_strict;
    "placeholder" 1 Value placeholder;
    "__hashString" 2 Cell hash_string;
    "__hashFile" 2 Cell hash_file;
    "__convertHash" 1 Value convert_hash;
    "__outputOf" 2 Cell |vm: &mut Vm, _| Err(vm.unsupported("builtins.outputOf"));
    "__unsafeDiscardStringContext" 1 Value discard_context;
    "__hasContext" 1 Value has_context;
    "__getContext" 1 Value get_context;
    "__appendContext" 2 Cell append_context;
    "__unsafeDiscardOutputDependency" 1 Value discard_output_dependency;
    "__addDrvOutputDependencies" 1 Value add_output_dependencies;
    "__fetchurl" 1 Value |vm: &mut Vm, a| { vm.need_main()?; vm.fetch_file(vm.arg(a, 0), Method::Flat) };
    "fetchTarball" 1 Value |vm: &mut Vm, a| { vm.need_main()?; vm.fetch_file(vm.arg(a, 0), Method::Nar) };
    "fetchGit" 1 Value |vm: &mut Vm, a| { vm.need_main()?; vm.fetch_git(vm.arg(a, 0)) };
    "fetchTree" 1 Value |vm: &mut Vm, a| { vm.need_main()?; vm.fetch_tree(vm.arg(a, 0)) };
    "unknownTreeAttribute" 1 Value |vm: &mut Vm, a| { vm.need_main()?; vm.unknown_tree_attribute(vm.arg(a, 0)) };
    "countRevisions" 2 Cell |vm: &mut Vm, a| { vm.need_main()?; vm.count_revisions(vm.arg(a, 0), vm.arg(a, 1)) };
    "fetchFinalTree" 1 Value |vm: &mut Vm, a| { vm.need_main()?; vm.fetch_final_tree(vm.arg(a, 0)) };
    "fetchMercurial" 1 Value |vm: &mut Vm, _| Err(vm.unsupported("fetchMercurial"));
    "__fetchClosure" 1 Value |vm: &mut Vm, _| Err(vm.unsupported("builtins.fetchClosure"));
    "__getFlake" 1 Cell |vm: &mut Vm, a| { vm.need_main()?; vm.get_flake(vm.arg(a, 0)) };
    "__parseFlakeRef" 1 Cell |vm: &mut Vm, a| { vm.need_main()?; vm.parse_flake_ref(vm.arg(a, 0)) };
    "__flakeRefToString" 1 Cell |vm: &mut Vm, a| { vm.need_main()?; vm.flake_ref_to_string(vm.arg(a, 0)) };
}

fn derivation_strict(vm: &mut Vm, a: Args) -> Answer {
    super::strings::result(vm.derivation_strict(vm.arg(a, 0)))
}

fn placeholder(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.placeholder";
    let output = vm.need(Vm::need_plain_text, vm.arg(a, 0), why)?;
    Ok(vm.heap.string(&spath::placeholder(&output), 0))
}

fn hash_string(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.hashString";
    let algo = vm.need(Vm::need_plain_text, vm.arg(a, 0), why)?;
    let algo = vm.need_algo(&algo)?;
    let why = "while evaluating the second argument passed to builtins.hashString";
    let text = vm.need(Vm::need_string, vm.arg(a, 1), why)?;
    vm.ask_room(vm.text_of(text).len())?;
    let digest = hash::hash(algo, vm.text_of(text));
    Ok(vm.heap.string(digest.base16().as_bytes(), 0))
}

fn hash_file(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.hashFile";
    let algo = vm.need(Vm::need_plain_text, vm.arg(a, 0), why)?;
    let algo = vm.need_algo(&algo)?;
    let path = vm.need_file_path(vm.arg(a, 1))?;
    let digest = vm
        .file_digest(&path, algo)
        .map_err(|_| vm.fail_text_by_host(&path, "hashFile", &[vm.arg(a, 0), vm.arg(a, 1)]))?;
    Ok(vm.heap.string(digest.base16().as_bytes(), 0))
}

fn convert_hash(vm: &mut Vm, a: Args) -> Answer {
    let args = vm.set_for(vm.arg(a, 0), "while evaluating the first argument passed to builtins.convertHash")?;
    let [hash, algo, format] = [&b"hash"[..], b"hashAlgo", b"toHashFormat"].map(|name| vm.name_of(name));
    let hash = vm.attr_for(args, hash, "while locating the attribute 'hash'")?;
    let hash = vm.need(Vm::need_plain_text, hash, "while evaluating the attribute 'hash'")?;
    let algo = match vm.get(args, algo) {
        Some(algo) => {
            let algo = vm.need(Vm::need_plain_text, algo, "while evaluating the attribute 'hashAlgo'")?;
            Some(vm.need_algo(&algo)?)
        }
        None => None,
    };
    let format = vm.attr_for(args, format, "while locating the attribute 'toHashFormat'")?;
    let format = vm.need(Vm::need_plain_text, format, "while evaluating the attribute 'toHashFormat'")?;
    let format = vm.need_hash_format(&format)?;
    let digest = vm.parse_hash(&hash, algo)?;
    Ok(vm.heap.string(digest.text(format).as_bytes(), 0))
}

/// The argument as a string, and its context.
fn text_and_context(vm: &mut Vm, a: Args, why: &'static str) -> Result<(Word, Vec<Elem>), Failed> {
    let text = vm.coerced_for(vm.arg(a, 0), Coerce::COPY, why)?;
    Ok((text, vm.ctxs.elems(vm.heap.context(text)).to_vec()))
}

fn with_context(vm: &mut Vm, text: Word, elems: Vec<Elem>) -> Word {
    let context = vm.ctxs.from_elems(elems);
    let len = vm.text_of(text).len();
    vm.heap.slice(&vm.syms, text, 0..len, context)
}

fn discard_context(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the argument passed to builtins.unsafeDiscardStringContext";
    let (text, elems) = text_and_context(vm, a, why)?;
    Ok(if elems.is_empty() { text } else { with_context(vm, text, Vec::new()) })
}

fn has_context(vm: &mut Vm, a: Args) -> Answer {
    let text = vm.need(Vm::need_string, vm.arg(a, 0), "while evaluating the argument passed to builtins.hasContext")?;
    Ok(bool_word(vm.heap.context(text) != 0))
}

fn discard_output_dependency(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the argument passed to builtins.unsafeDiscardOutputDependency";
    let (text, mut elems) = text_and_context(vm, a, why)?;
    for elem in &mut elems {
        if elem.tag == tag::WHOLE {
            elem.tag = tag::PATH;
        }
    }
    Ok(with_context(vm, text, elems))
}

fn add_output_dependencies(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the argument passed to builtins.addDrvOutputDependencies";
    let (text, elems) = text_and_context(vm, a, why)?;
    let &[elem] = &elems[..] else {
        let msg = Msg::new("context of string '").bytes(vm.text_of(text));
        let msg = msg.text("' must have exactly one element, but has ").shown(elems.len());
        return Err(vm.failed(Class::Eval, msg));
    };
    let path = vm.syms.text(elem.item);
    if elem.tag & 3 == tag::OUTPUT {
        let msg = "`addDrvOutputDependencies` can only act on derivations, not on a derivation output such as '";
        let msg = Msg::new(msg).bytes(vm.syms.text(elem.tag >> 2)).text("'");
        return Err(vm.failed(Class::Eval, msg));
    }
    if !path.ends_with(b".drv") {
        let msg = Msg::new("path '").bytes(path).text("' is not a derivation");
        return Err(vm.failed(Class::Eval, msg));
    }
    Ok(with_context(vm, text, vec![Elem { item: elem.item, tag: tag::WHOLE }]))
}

fn get_context(vm: &mut Vm, a: Args) -> Answer {
    let text = vm.need(Vm::need_string, vm.arg(a, 0), "while evaluating the argument passed to builtins.getContext")?;
    let elems = vm.ctxs.elems(vm.heap.context(text)).to_vec();
    if elems.iter().any(|&elem| vm.is_nested(elem)) {
        return vm.host_builtin("getContext", &[text]);
    }
    let all_outputs = vm.name_of(b"allOutputs");
    let mut entries = Vec::new();
    // The elements are in the order of the paths, so those of one path lie together.
    for elems in elems.chunk_by(|x, y| x.item == y.item) {
        let has = |tag| elems.iter().any(|elem| elem.tag == tag);
        let mut info = Vec::new();
        if has(tag::PATH) {
            info.push((sym::PATH, TRUE));
        }
        if has(tag::WHOLE) {
            info.push((all_outputs, TRUE));
        }
        let mut outputs: Vec<Sym> =
            elems.iter().filter(|elem| elem.tag & 3 == tag::OUTPUT).map(|elem| elem.tag >> 2).collect();
        if !outputs.is_empty() {
            outputs.sort_unstable_by(|&x, &y| vm.syms.text(x).cmp(vm.syms.text(y)));
            let outputs = vm.heap.list_of(outputs.len(), |_, i| sym_word(outputs[i]));
            info.push((sym::OUTPUTS, outputs));
        }
        vm.ranks.note(elems[0].item);
        entries.push((elems[0].item, vm.set_of(&mut info, 0)));
    }
    Ok(vm.set_of(&mut entries, 0))
}

fn append_context(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.appendContext";
    let text = vm.need(Vm::need_string, vm.arg(a, 0), why)?;
    let more =
        vm.whole_set_for(vm.arg(a, 1), "while evaluating the second argument passed to builtins.appendContext")?;
    for (path, _) in vm.entries(more) {
        let is_object = spath::is_store_path(&vm.options.store_dir, vm.syms.text(path));
        if is_object && (vm.is_missing_object(path)? || vm.is_only_shown(path)) {
            return vm.host_builtin("appendContext", &[text, more]);
        }
    }
    let mut elems = vm.ctxs.elems(vm.heap.context(text)).to_vec();
    vm.name_of(b"allOutputs");
    vm.see_in_order(more, |vm, path, info| {
        let at = Place::Attribute(vm.origin_of(more), path);
        add_elems(vm, path, info, at, &mut elems)
    })?;
    Ok(with_context(vm, text, elems))
}

/// Adds what one entry of `getContext` says about a path.
fn add_elems(vm: &mut Vm, path: Sym, info: Word, at: Place, elems: &mut Vec<Elem>) -> Result<(), Failed> {
    let text = vm.syms.text(path);
    let is_drv = text.ends_with(b".drv");
    if !spath::is_store_path(&vm.options.store_dir, text) {
        let msg = Msg::new("context key '").bytes(&vm.quoted_name(path)).text("' is not a store path");
        let failed = vm.failed(Class::Eval, msg);
        vm.error.set_place(at);
        return Err(failed);
    }
    let cell = info;
    let info = vm.forced(info)?;
    if !vm.is_set(info) {
        vm.fail_cell_type("a set", cell);
        vm.trace_at("while evaluating the value of a string context", at);
        return Err(Failed);
    }
    if has_flag(vm, info, sym::PATH)? {
        elems.push(Elem { item: path, tag: tag::PATH });
    }
    let all_outputs = vm.name_of(b"allOutputs");
    if has_flag(vm, info, all_outputs)? {
        if !is_drv {
            return Err(not_a_derivation(vm, "all-outputs", path, at));
        }
        elems.push(Elem { item: path, tag: tag::WHOLE });
    }
    if let Some(outputs) = vm.get(info, sym::OUTPUTS) {
        let of_outputs = Place::Attribute(vm.origin_of(info), sym::OUTPUTS);
        let cell = outputs;
        let outputs = vm.forced(outputs)?;
        if !vm.heap.is_list(outputs) {
            vm.fail_cell_type("a list", cell);
            vm.trace_at("while evaluating the `outputs` attribute of a string context", of_outputs);
            return Err(Failed);
        }
        if outputs != EMPTY_LIST && !is_drv {
            return Err(not_a_derivation(vm, "derivation output", path, at));
        }
        vm.ask_time(50 * vm.length(outputs))?;
        for i in 0..vm.length(outputs) {
            let output = vm.need_symbol(vm.heap.item(outputs, i));
            let why = "while evaluating an output name within a string context";
            let output = vm.explain_attribute(output, why, of_outputs)?;
            elems.push(Elem { item: path, tag: tag::OUTPUT | output << 2 });
        }
    }
    Ok(())
}

fn has_flag(vm: &mut Vm, info: Word, name: Sym) -> Result<bool, Failed> {
    let Some(flag) = vm.get(info, name) else { return Ok(false) };
    let flag = vm.need_bool(flag);
    let why = format!("while evaluating the `{}` attribute of a string context", vm.syms.show(name));
    vm.explain_attribute(flag, &why, Place::Attribute(vm.origin_of(info), name))
}

fn not_a_derivation(vm: &mut Vm, what: &str, path: Sym, at: Place) -> Failed {
    let msg = Msg::new("tried to add ").text(what).text(" context of ").bytes(&vm.quoted_name(path));
    let failed = vm.failed(Class::Eval, msg.text(", which is not a derivation, to a string"));
    vm.error.set_place(at);
    failed
}

impl Vm {
    /// The elements of a context in the order of Nix: paths, whole derivations, outputs.
    pub(crate) fn sorted_context(&mut self, context: CtxId) -> Vec<Elem> {
        let mut elems = self.ctxs.elems(context).to_vec();
        elems.sort_by_cached_key(|&elem| {
            let kind = elem.tag & 3;
            let output = if kind == tag::OUTPUT { self.syms.text(elem.tag >> 2) } else { b"" };
            (kind, self.is_nested(elem), self.syms.text(elem.item), output)
        });
        elems
    }

    /// Whether it is an output of a derivation that is itself an output. Its `item` is that output as `encoded_elem` has it.
    /// Only a host gives such an element, and only the host can do more with it than to keep it.
    pub(crate) fn is_nested(&self, elem: Elem) -> bool {
        self.syms.text(elem.item).starts_with(b"!")
    }

    /// `NixStringContextElem::to_string` of Nix
    pub(crate) fn encoded_elem(&self, elem: Elem) -> Vec<u8> {
        let name = base_name(self.syms.text(elem.item));
        match elem.tag & 3 {
            tag::OUTPUT => [b"!", self.syms.text(elem.tag >> 2), b"!", name].concat(),
            tag::WHOLE => [b"=", name].concat(),
            _ => name.to_vec(),
        }
    }

    /// `!b!!a!x.drv` is `STORE/x.drv^a^b`.
    fn show_item(&self, item: &[u8]) -> Vec<u8> {
        match item.strip_prefix(b"!").and_then(|rest| Some(rest.split_at(rest.iter().position(|&c| c == b'!')?))) {
            Some((output, rest)) => [&self.show_item(&rest[1..])[..], b"^", output].concat(),
            None if item.starts_with(b"/") => item.to_vec(),
            None => [&self.options.store_dir[..], b"/", item].concat(),
        }
    }

    /// An element of a context as an error message shows it.
    pub fn show_context_elem(&self, elem: Elem) -> Vec<u8> {
        let path = self.show_item(self.syms.text(elem.item));
        let path = &path[..];
        match elem.tag & 3 {
            tag::OUTPUT => [path, b"^", self.syms.text(elem.tag >> 2)].concat(),
            tag::WHOLE => [path, b" (deep)"].concat(),
            _ => path.to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn contexts() {
        let context =
            "{ \"/nix/store/00000000000000000000000000000000-a.drv\" = { outputs = [ \"b\" \"a\" ]; path = true; }; }";
        let text = format!("(builtins.appendContext \"x\" {context})");
        for (expression, expected) in [
            (
                format!("builtins.getContext \"${{{text}}}y\""),
                "{ \"/nix/store/00000000000000000000000000000000-a.drv\" = { outputs = [ \"a\" \"b\" ]; path = true; }; }",
            ),
            (format!("builtins.hasContext {text}"), "true"),
            (format!("builtins.hasContext (builtins.unsafeDiscardStringContext {text})"), "false"),
            (format!("builtins.getContext (builtins.substring 0 0 {text}) == {context}"), "false"),
            (
                "builtins.getContext (builtins.addDrvOutputDependencies (builtins.appendContext \"\" { \
                 \"/nix/store/00000000000000000000000000000000-a.drv\".path = true; }))"
                    .to_string(),
                "{ \"/nix/store/00000000000000000000000000000000-a.drv\" = { allOutputs = true; }; }",
            ),
            (format!("{{ ${{{text}}} = 1; }}"), "error: the string 'x' is not allowed to refer to a store path"),
        ] {
            let found = eval(&expression);
            assert!(found.starts_with(expected), "{expression}: {found}");
        }
    }
}
