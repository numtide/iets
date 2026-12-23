//! Derivations, hashes, contexts and sources from other places.

use super::{Answer, Args, builtins};
use crate::ctx::{Elem, tag};
use crate::error::{Class, Failed, Msg};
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
    "__fetchurl" 1 Value |vm: &mut Vm, a| vm.fetch_file(vm.arg(a, 0), Method::Flat);
    "fetchTarball" 1 Value |vm: &mut Vm, a| vm.fetch_file(vm.arg(a, 0), Method::Nar);
    "fetchGit" 1 Value |vm: &mut Vm, a| vm.fetch_git(vm.arg(a, 0));
    "fetchTree" 1 Value |vm: &mut Vm, a| vm.fetch_tree(vm.arg(a, 0));
    "unknownTreeAttribute" 1 Value |vm: &mut Vm, a| vm.unknown_tree_attribute(vm.arg(a, 0));
    "countRevisions" 2 Cell |vm: &mut Vm, a| vm.count_revisions(vm.arg(a, 0), vm.arg(a, 1));
    "fetchFinalTree" 1 Value |vm: &mut Vm, a| vm.fetch_final_tree(vm.arg(a, 0));
    "fetchMercurial" 1 Value |vm: &mut Vm, _| Err(vm.unsupported("fetchMercurial"));
    "__fetchClosure" 1 Value |vm: &mut Vm, _| Err(vm.unsupported("builtins.fetchClosure"));
    "__getFlake" 1 Cell |vm: &mut Vm, a| vm.get_flake(vm.arg(a, 0));
    "__parseFlakeRef" 1 Cell |vm: &mut Vm, a| vm.parse_flake_ref(vm.arg(a, 0));
    "__flakeRefToString" 1 Cell |vm: &mut Vm, a| vm.flake_ref_to_string(vm.arg(a, 0));
}

fn derivation_strict(vm: &mut Vm, a: Args) -> Answer {
    super::strings::result(vm.derivation_strict(vm.arg(a, 0)))
}

fn placeholder(vm: &mut Vm, a: Args) -> Answer {
    let output = vm.need_plain_text(vm.arg(a, 0))?;
    Ok(vm.heap.string(&spath::placeholder(&output), 0))
}

fn hash_string(vm: &mut Vm, a: Args) -> Answer {
    let algo = vm.need_plain_text(vm.arg(a, 0))?;
    let algo = vm.need_algo(&algo)?;
    let text = vm.need_string(vm.arg(a, 1))?;
    let digest = hash::hash(algo, vm.text_of(text));
    Ok(vm.heap.string(digest.base16().as_bytes(), 0))
}

fn hash_file(vm: &mut Vm, a: Args) -> Answer {
    let algo = vm.need_plain_text(vm.arg(a, 0))?;
    let algo = vm.need_algo(&algo)?;
    let path = vm.need_file_path(vm.arg(a, 1))?;
    let digest = hash::hash(algo, &vm.file_text(&path)?);
    Ok(vm.heap.string(digest.base16().as_bytes(), 0))
}

fn convert_hash(vm: &mut Vm, a: Args) -> Answer {
    let args = vm.need_set(vm.arg(a, 0))?;
    let [hash, algo, format] = [&b"hash"[..], b"hashAlgo", b"toHashFormat"].map(|name| vm.syms.intern(name));
    let hash = vm.need_attr(args, hash)?;
    let hash = vm.need_plain_text(hash)?;
    let algo = match vm.get(args, algo) {
        Some(algo) => {
            let algo = vm.need_plain_text(algo)?;
            Some(vm.need_algo(&algo)?)
        }
        None => None,
    };
    let format = vm.need_attr(args, format)?;
    let format = vm.need_plain_text(format)?;
    let format = vm.need_hash_format(&format)?;
    let digest = vm.parse_hash(&hash, algo)?;
    Ok(vm.heap.string(digest.text(format).as_bytes(), 0))
}

/// The argument as a string, and its context.
fn text_and_context(vm: &mut Vm, a: Args) -> Result<(Word, Vec<Elem>), Failed> {
    let text = vm.coerced(vm.arg(a, 0), Coerce::COPY)?;
    Ok((text, vm.ctxs.elems(vm.heap.context(text)).to_vec()))
}

fn with_context(vm: &mut Vm, text: Word, elems: Vec<Elem>) -> Word {
    let context = vm.ctxs.from_elems(elems);
    let len = vm.text_of(text).len();
    vm.heap.slice(&vm.syms, text, 0..len, context)
}

fn discard_context(vm: &mut Vm, a: Args) -> Answer {
    let (text, elems) = text_and_context(vm, a)?;
    Ok(if elems.is_empty() { text } else { with_context(vm, text, Vec::new()) })
}

fn has_context(vm: &mut Vm, a: Args) -> Answer {
    let text = vm.need_string(vm.arg(a, 0))?;
    Ok(bool_word(vm.heap.context(text) != 0))
}

fn discard_output_dependency(vm: &mut Vm, a: Args) -> Answer {
    let (text, mut elems) = text_and_context(vm, a)?;
    for elem in &mut elems {
        if elem.tag == tag::WHOLE {
            elem.tag = tag::PATH;
        }
    }
    Ok(with_context(vm, text, elems))
}

fn add_output_dependencies(vm: &mut Vm, a: Args) -> Answer {
    let (text, elems) = text_and_context(vm, a)?;
    let &[elem] = &elems[..] else {
        let msg = Msg::new("context of string '").bytes(vm.text_of(text));
        let msg = msg.text(&format!("' must have exactly one element, but has {}", elems.len()));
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
    let text = vm.need_string(vm.arg(a, 0))?;
    let elems = vm.ctxs.elems(vm.heap.context(text)).to_vec();
    let all_outputs = vm.syms.intern(b"allOutputs");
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
        entries.push((elems[0].item, vm.set_of(&mut info, 0)));
    }
    Ok(vm.set_of(&mut entries, 0))
}

fn append_context(vm: &mut Vm, a: Args) -> Answer {
    let text = vm.need_string(vm.arg(a, 0))?;
    let more = vm.need_set(vm.arg(a, 1))?;
    let mut elems = vm.ctxs.elems(vm.heap.context(text)).to_vec();
    let shape = vm.shape_of(more);
    for i in 0..vm.set_size(more) {
        let path = vm.shapes.names(shape)[i as usize];
        let info = vm.slot(more, i);
        add_elems(vm, path, info, &mut elems)?;
    }
    Ok(with_context(vm, text, elems))
}

/// Adds what one entry of `getContext` says about a path.
fn add_elems(vm: &mut Vm, path: Sym, info: Word, elems: &mut Vec<Elem>) -> Result<(), Failed> {
    let text = vm.syms.text(path);
    let is_drv = text.ends_with(b".drv");
    if !spath::is_store_path(&vm.options.store_dir, text) {
        let msg = Msg::new("context key '").bytes(text).text("' is not a store path");
        return Err(vm.failed(Class::Eval, msg));
    }
    let info = vm.need_set(info)?;
    if let Some(flag) = vm.get(info, sym::PATH)
        && vm.need_bool(flag)?
    {
        elems.push(Elem { item: path, tag: tag::PATH });
    }
    let all_outputs = vm.syms.intern(b"allOutputs");
    if let Some(flag) = vm.get(info, all_outputs)
        && vm.need_bool(flag)?
    {
        if !is_drv {
            return Err(not_a_derivation(vm, "all-outputs", path));
        }
        elems.push(Elem { item: path, tag: tag::WHOLE });
    }
    if let Some(outputs) = vm.get(info, sym::OUTPUTS) {
        let outputs = vm.need_list(outputs)?;
        if outputs != EMPTY_LIST && !is_drv {
            return Err(not_a_derivation(vm, "derivation output", path));
        }
        for i in 0..vm.length(outputs) {
            let output = vm.need_name(vm.heap.item(outputs, i))?;
            elems.push(Elem { item: path, tag: tag::OUTPUT | output << 2 });
        }
    }
    Ok(())
}

fn not_a_derivation(vm: &mut Vm, what: &str, path: Sym) -> Failed {
    let msg = Msg::new(&format!("tried to add {what} context of ")).bytes(vm.syms.text(path));
    vm.failed(Class::Eval, msg.text(", which is not a derivation, to a string"))
}

impl Vm {
    /// An element of a context as an error message shows it.
    pub fn show_context_elem(&self, elem: Elem) -> Vec<u8> {
        let path = self.syms.text(elem.item);
        match elem.tag & 3 {
            tag::OUTPUT => [path, b"^", self.syms.text(elem.tag >> 2)].concat(),
            tag::WHOLE => [path, b"^*"].concat(),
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
