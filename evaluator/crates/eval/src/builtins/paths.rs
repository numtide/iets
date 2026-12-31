//! Files and paths.

use std::borrow::Cow;

use super::strings::result;
use super::{Answer, Args, builtins};
use crate::added::Adding;
use crate::collect::Caller;
use crate::ctx::{Elem, Union, tag};
use crate::error::{Class, Failed, Msg, Place};
use crate::files::{base_name, parent, store_name};
use crate::hash::{Algo, Digest};
use crate::internal::{self, inner_path, path_in_tree, plain_path};
use crate::ops::{Coerce, Line};
use crate::parse::canonical_path;
use crate::spath::{self, Method};
use crate::sys::{self, FileKind};
use crate::vm::Vm;
use crate::word::*;

builtins! {
    "import" 1 Value import;
    "scopedImport" 2 Cell scoped_import;
    "__findFile" 2 Cell find_file;
    "__pathExists" 1 Value path_exists;
    "__readFile" 1 Value read_file;
    "__readFileType" 1 Value read_file_type;
    "__readDir" 1 Value read_dir;
    "baseNameOf" 1 Value base_name_of;
    "dirOf" 1 Value dir_of;
    "__toPath" 1 Value to_path;
    "__path" 1 Value path;
    "__filterSource" 2 Value filter_source;
    "__toFile" 2 Cell to_file;
    "__storePath" 1 Cell store_path;
    "__getEnv" 1 Value get_env;
}

impl Vm {
    pub fn need_path(&mut self, cell: Word, text: &'static str) -> Result<(Vec<u8>, CtxId), Failed> {
        self.need_path_at(cell, Line { text, at: Place::Unknown, cell: 0, caller: Caller::Any })
    }

    /// `coerceToPath` in N/eval.cc.
    fn need_path_at(&mut self, cell: Word, why: Line) -> Result<(Vec<u8>, CtxId), Failed> {
        let Ok(value) = self.forced(cell) else {
            self.place_call_at(why.at);
            return Err(Failed);
        };
        self.peeled(Caller::Any, value, why.at, &mut |vm, peeled| vm.path_of_value(peeled.value, why))
    }

    fn path_of_value(&mut self, value: Word, why: Line) -> Result<(Vec<u8>, CtxId), Failed> {
        if let Some(path) = self.heap.as_path(value) {
            return Ok((canonical_path(path), 0));
        }
        let (mut text, mut contexts) = (Vec::new(), Union::default());
        self.coerce_with(value, Coerce::PLAIN, why, &mut text, &mut contexts)?;
        self.ask_time(20 * text.len())?;
        if text.first() != Some(&b'/') {
            let msg = Msg::new("string '").bytes(&text).text("' doesn't represent an absolute path");
            let failed = self.failed(Class::Eval, msg);
            self.trace_at(why.text, why.at);
            return Err(failed);
        }
        Ok((canonical_path(&text), self.ctxs.union(&contexts)))
    }
}

impl Vm {
    /// A path whose file the caller will read. `realisePath` in N/primops.cc.
    pub fn need_file_path(&mut self, cell: Word) -> Result<Vec<u8>, Failed> {
        let (path, context) = self.need_path(cell, "while realising the context of a path")?;
        if context == 0 {
            return Ok(path);
        }
        let realised = self.realised_path(path.clone(), context);
        realised.inspect_err(|_| {
            self.trace(Msg::new("while realising the context of path '").bytes(&path).text("'"), None);
        })
    }

    /// The error of an operation with files. In a message, Nix names a file of a tree by the place of the tree, which only the
    /// host knows. So a host runs the builtin that failed again. This must be before any effect of the builtin.
    pub(crate) fn fail_read_by_host(&mut self, name: &str, args: &[Word]) -> Failed {
        // The second pass asks. A pipe gives its text only one time.
        let is_first = self.has_second_pass();
        if is_first
            || !native::host::is_there()
            || !(self.error.current.class.is_of_file() || self.error.current.class == Class::Host)
        {
            return Failed;
        }
        let waiting = self.error.set_aside();
        match self.host_builtin(name, args) {
            Ok(_) => self.error.resume(waiting),
            Err(Failed) => self.error.drop_waiting(waiting),
        }
        Failed
    }

    /// The same for the text of a file. Another open of a pipe can wait for ever, and no tree has a pipe.
    pub(crate) fn fail_text_by_host(&mut self, path: &[u8], name: &str, args: &[Word]) -> Failed {
        if matches!(self.kind_after_error(path), Ok(Some(FileKind::Other))) {
            Failed
        } else {
            self.fail_read_by_host(name, args)
        }
    }

    /// The same for a copy to the store. If there is a file, a filter has run perhaps.
    pub(crate) fn fail_add_by_host(&mut self, path: &[u8], name: &str, args: &[Word]) -> Failed {
        if self.is_unresolved(path) { self.fail_read_by_host(name, args) } else { Failed }
    }

    /// Whether an operation has failed because there is no such file.
    fn is_unresolved(&mut self, path: &[u8]) -> bool {
        native::host::is_there() && !matches!(self.kind_after_error(path), Ok(Some(_)))
    }

    fn kind_after_error(&mut self, path: &[u8]) -> Result<Option<FileKind>, Failed> {
        let waiting = self.error.set_aside();
        let kind = self.file_kind(path, true);
        self.error.resume(waiting);
        kind
    }

    /// The kind of a file for `readFileType`, which follows no links at all.
    fn kind_without_links(&mut self, path: &[u8]) -> Result<FileKind, Failed> {
        if let Some(link) = self.link_above(path)? {
            // On Linux, Nix opens the whole path at once, and it does not know which part is the link.
            let shown = if cfg!(target_os = "macos") { &link } else { parent(path) };
            let msg = Msg::new("path '").bytes(shown).text("' (or its ancestor) is a symlink");
            return Err(self.failed(Class::Io, msg));
        }
        match self.file_kind(path, false)? {
            Some(kind) => Ok(kind),
            None => Err(self.fail_no_path(path)),
        }
    }

    /// The last folder of a path that is a link.
    fn link_above(&mut self, path: &[u8]) -> Result<Option<Vec<u8>>, Failed> {
        let mut folder = parent(path);
        while folder != b"/" {
            if self.file_kind(folder, false)? == Some(FileKind::Link) {
                return Ok(Some(folder.to_vec()));
            }
            folder = parent(folder);
        }
        Ok(None)
    }

    /// The path with its store objects there.
    fn realised_path(&mut self, path: Vec<u8>, context: CtxId) -> Result<Vec<u8>, Failed> {
        match self.realise(path, context)? {
            Ok(path) => Ok(canonical_path(&path)),
            Err(missing) => {
                Err(self.failed(Class::InvalidPath, Msg::new("path '").bytes(&missing).text("' is not valid")))
            }
        }
    }

    /// The derivation of a path that is the file of one.
    fn drv_at(&mut self, path: &[u8]) -> Result<Option<Sym>, Failed> {
        if !path.ends_with(b".drv") || !spath::is_store_path(&self.options.store_dir, path) {
            return Ok(None);
        }
        let drv = self.syms.intern(path);
        let is_made = !self.options.read_only && self.is_made(drv);
        Ok((is_made || !self.is_added(drv) && self.is_stored(drv)?).then_some(drv))
    }

    fn import_drv(&mut self, drv: Sym) -> Answer {
        let set = self.imported_drv(drv)?;
        let to_derivation = self.import(internal::TO_DERIVATION);
        self.called(to_derivation, &[set])
    }
}

fn import(vm: &mut Vm, a: Args) -> Answer {
    let path = vm.need_file_path(vm.arg(a, 0))?;
    if let Some(drv) = vm.drv_at(&path)? {
        return vm.import_drv(drv);
    }
    match vm.import(&path) {
        ERR if vm.is_unresolved(&path) => Err(vm.fail_read_by_host("import", &[vm.arg(a, 0)])),
        cell => result(cell),
    }
}

fn scoped_import(vm: &mut Vm, a: Args) -> Answer {
    let path = vm.need_file_path(vm.arg(a, 1))?;
    if let Some(drv) = vm.drv_at(&path)? {
        return vm.import_drv(drv);
    }
    let scope = vm.set_for(vm.arg(a, 0), "while evaluating the first argument passed to builtins.scopedImport")?;
    match vm.import_with(scope, &path) {
        Err(Failed) if vm.is_unresolved(&path) => {
            Err(vm.fail_read_by_host("scopedImport", &[vm.arg(a, 0), vm.arg(a, 1)]))
        }
        result => result,
    }
}

fn find_file(vm: &mut Vm, a: Args) -> Answer {
    let search = vm.list_for(vm.arg(a, 0), "while evaluating the first argument passed to builtins.findFile")?;
    let entries = vm.search_entries(search)?;
    let why = "while evaluating the second argument passed to builtins.findFile";
    let name = vm.need(Vm::need_plain_text, vm.arg(a, 1), why)?;
    vm.find_file_in(&entries, &name)
}

fn path_exists(vm: &mut Vm, a: Args) -> Answer {
    let value = vm.arg(a, 0);
    let ends_as_folder = |text: &[u8]| text.ends_with(b"/") || text.ends_with(b"/.");
    let must_be_folder = vm.heap.is_string(value) && ends_as_folder(vm.text_of(value));
    let path = vm.need_file_path(value)?;
    match vm.resolved(&path, must_be_folder) {
        Ok(path) if vm.is_allowed(&path) => {}
        Err(Failed) if vm.error.current.class != Class::Forbidden => return Err(Failed),
        _ => return Ok(FALSE),
    }
    let kind = vm.file_kind(&path, must_be_folder)?;
    Ok(bool_word(kind.is_some_and(|kind| !must_be_folder || kind == FileKind::Dir)))
}

fn read_file(vm: &mut Vm, a: Args) -> Answer {
    let path = vm.need_file_path(vm.arg(a, 0))?;
    let text = vm.file_text(&path).map_err(|_| vm.fail_text_by_host(&path, "readFile", &[vm.arg(a, 0)]))?;
    if text.contains(&0) {
        let path = vm.resolved(&path, true)?;
        let msg = Msg::new("the contents of the file '").path(&path).text("' cannot be represented as a Nix string");
        return Err(vm.failed(Class::Eval, msg));
    }
    let context = vm.context_of_text(&path, &text)?;
    Ok(vm.heap.string(&text, context))
}

fn read_file_type(vm: &mut Vm, a: Args) -> Answer {
    let path = vm.need_file_path(vm.arg(a, 0))?;
    let kind = vm.kind_without_links(&path).map_err(|_| vm.fail_read_by_host("readFileType", &[vm.arg(a, 0)]))?;
    Ok(vm.word_of_kind(kind))
}

fn read_dir(vm: &mut Vm, a: Args) -> Answer {
    let path = vm.need_file_path(vm.arg(a, 0))?;
    let files = vm.folder_files(&path).map_err(|_| vm.fail_read_by_host("readDir", &[vm.arg(a, 0)]))?;
    let mut entries = Vec::with_capacity(files.len());
    for (name, kind) in files {
        let kind = vm.word_of_kind(kind);
        entries.push((vm.syms.intern(&name), kind));
    }
    let mut names: Box<[Sym]> = entries.iter().map(|entry| entry.0).collect();
    names.sort_unstable_by(|&a, &b| vm.syms.text(a).cmp(vm.syms.text(b)));
    vm.note_folder(names);
    Ok(vm.set_of(&mut entries, 0))
}

fn base_name_of(vm: &mut Vm, a: Args) -> Answer {
    let (mut text, mut contexts) = (Vec::new(), Union::default());
    let why = "while evaluating the first argument passed to builtins.baseNameOf";
    vm.coerce_for(vm.arg(a, 0), Coerce::PLAIN, why, &mut text, &mut contexts)?;
    if text.len() > 1 && text.ends_with(b"/") {
        text.pop();
    }
    Ok(vm.heap.string(base_name(&text), vm.ctxs.union(&contexts)))
}

fn dir_of(vm: &mut Vm, a: Args) -> Answer {
    let value = vm.arg(a, 0);
    if let Some(path) = vm.heap.as_path(value) {
        let folder = parent(plain_path(path));
        let folder = if inner_path(path).is_some() { path_in_tree(folder) } else { folder.to_vec() };
        return Ok(vm.heap.path(&folder));
    }
    let (mut text, mut contexts) = (Vec::new(), Union::default());
    let why = "while evaluating the first argument passed to 'builtins.dirOf'";
    vm.coerce_for(value, Coerce::PLAIN, why, &mut text, &mut contexts)?;
    let folder = if text.contains(&b'/') { parent(&text) } else { b"." };
    Ok(vm.heap.string(folder, vm.ctxs.union(&contexts)))
}

fn to_path(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.toPath";
    let (path, context) = vm.need_path(vm.arg(a, 0), why)?;
    Ok(vm.heap.string(plain_path(&path), context))
}

/// The arguments of `builtins.path`.
struct PathArgs {
    path: Option<Vec<u8>>,
    context: CtxId,
    name: Vec<u8>,
    filter: Word,
    method: Method,
    expected: Option<Digest>,
}

fn path(vm: &mut Vm, a: Args) -> Answer {
    let args = vm.set_for(vm.arg(a, 0), "while evaluating the argument passed to 'builtins.path'")?;
    let mut read =
        PathArgs { path: None, context: 0, name: Vec::new(), filter: NONE, method: Method::Nar, expected: None };
    vm.see_in_order(args, |vm, name, cell| {
        let at = Place::Attribute(vm.origin_of(args), name);
        read_path_arg(vm, name, cell, at, &mut read)
    })?;
    let Some(path) = &read.path else {
        let msg = "missing required 'path' attribute in the first argument to 'builtins.path'";
        return Err(vm.failed(Class::Eval, msg));
    };
    if read.name.is_empty() {
        read.name = store_name(path).to_vec();
    }
    let path = path.clone();
    let added = vm.add_path(&path, &read);
    added.map_err(|_| vm.fail_add_by_host(&path, "path", &[vm.arg(a, 0)]))
}

fn read_path_arg(vm: &mut Vm, name: Sym, cell: Word, at: Place, args: &mut PathArgs) -> Result<(), Failed> {
    match vm.syms.text(name) {
        b"path" => {
            let text = "while evaluating the 'path' attribute passed to 'builtins.path'";
            let (path, context) = vm.need_path_at(cell, Line { text, at, cell: 0, caller: Caller::Any })?;
            (args.path, args.context) = (Some(path), context);
        }
        b"name" => {
            let name = vm.need_plain_text(cell);
            args.name = vm.explain_attribute(name, &of_path("`name` attribute"), at)?;
        }
        b"filter" => {
            let filter = vm.need_function(cell);
            args.filter = vm.explain_attribute(filter, &of_path("`filter` parameter"), at)?;
        }
        b"recursive" => {
            let is_tree = vm.need_bool(cell);
            let is_tree = vm.explain_attribute(is_tree, &of_path("`recursive` attribute"), at)?;
            args.method = if is_tree { Method::Nar } else { Method::Flat };
        }
        b"sha256" => {
            let hash = vm.need_plain_text(cell);
            let hash = vm.explain_attribute(hash, &of_path("`sha256` attribute"), at)?;
            args.expected = Some(vm.parse_hash_or_empty(&hash, Some(Algo::Sha256))?);
        }
        _ => {
            let msg = Msg::new("unsupported argument '").bytes(&vm.quoted_name(name)).text("' to 'builtins.path'");
            let failed = vm.failed(Class::Eval, msg);
            vm.error.set_place(at);
            return Err(failed);
        }
    }
    Ok(())
}

fn of_path(what: &str) -> String {
    format!("while evaluating the {what} passed to builtins.path")
}

impl Vm {
    /// `addPath` in N/primops.cc
    fn add_path(&mut self, path: &[u8], args: &PathArgs) -> Answer {
        match self.added_path(path, args) {
            Ok(added) => Ok(self.string_of_path(added)),
            Err(Failed) => {
                self.trace(Msg::new("while adding path '").path(path).text("'"), None);
                Err(Failed)
            }
        }
    }

    fn added_path(&mut self, path: &[u8], args: &PathArgs) -> Result<Sym, Failed> {
        let (mut path, mut references) = (Cow::Borrowed(path), 0);
        if args.context != 0 && spath::split(&self.options.store_dir, &path).is_some() {
            path = self.realised_path(path.into_owned(), args.context)?.into();
            if let Some((object, _)) = spath::split(&self.options.store_dir, &path) {
                references = self.references_for_reading(object)?;
            }
        }
        let mut expected = None;
        if let Some(digest) = &args.expected {
            let found = self.fixed_path(&args.name, args.method, digest, references)?;
            let item = self.syms.intern(&found);
            if !self.options.read_only && self.is_added(item) || self.is_stored(item)? {
                self.show_stored_source(item, &path, args.method, references)?;
                self.allow(&found);
                return Ok(item);
            }
            expected = Some(item);
        }
        let resolved = self.resolved(&path, true)?;
        let adding = Adding { name: &args.name, method: args.method, filter: args.filter, references };
        let added = self.add_tree(&resolved, adding)?;
        if expected.is_some_and(|expected| expected != added) {
            let msg = Msg::new("store path mismatch in (possibly filtered) path added from '").path(&path).text("'");
            return Err(self.failed(Class::Eval, msg));
        }
        Ok(added)
    }

    fn string_of_path(&mut self, path: Sym) -> Word {
        let context = self.ctxs.one(Elem { item: path, tag: tag::PATH });
        self.heap.slice(&self.syms, sym_word(path), 0..self.syms.text(path).len(), context)
    }
}

fn filter_source(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the second argument (the path to filter) passed to 'builtins.filterSource'";
    let (path, context) = vm.need_path(vm.arg(a, 1), why)?;
    let why = "while evaluating the first argument passed to builtins.filterSource";
    let filter = vm.need(Vm::need_function, vm.arg(a, 0), why)?;
    let name = store_name(&path).to_vec();
    let args = PathArgs { path: None, context, name, filter, method: Method::Nar, expected: None };
    vm.add_path(&path, &args).map_err(|_| vm.fail_add_by_host(&path, "filterSource", &[vm.arg(a, 0), vm.arg(a, 1)]))
}

fn to_file(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.toFile";
    let name = vm.need(Vm::need_plain_text, vm.arg(a, 0), why)?;
    let text =
        vm.need(Vm::need_string, vm.arg(a, 1), "while evaluating the second argument passed to builtins.toFile")?;
    let references = vm.heap.context(text);
    if let Some(&elem) = vm.sorted_context(references).iter().find(|elem| elem.tag != tag::PATH) {
        let msg = Msg::new("files created by ").shown("builtins.toFile");
        let msg = msg.text(" may not reference derivations, but ").bytes(&name);
        let msg = msg.text(" references ").bytes(&vm.encoded_elem(elem));
        return Err(vm.failed(Class::Eval, msg));
    }
    let path = vm.add_text(&name, &vm.text_of(text).to_vec(), references)?;
    Ok(vm.string_of_path(path))
}

fn store_path(vm: &mut Vm, a: Args) -> Answer {
    if vm.options.pure {
        return Err(vm.failed(Class::Eval, "'builtins.storePath' is not allowed in pure evaluation mode"));
    }
    let why = "while evaluating the first argument passed to 'builtins.storePath'";
    let (mut path, context) = vm.need_path(vm.arg(a, 0), why)?;
    let dir = vm.options.store_dir.clone();
    if !spath::is_store_path(&dir, &path) {
        path = vm.resolved(&path, true)?;
    }
    if path.strip_prefix(&dir[..]).is_none_or(|rest| !rest.starts_with(b"/")) {
        return Err(vm.failed(Class::Eval, Msg::new("path '").path(&path).text("' is not in the Nix store")));
    }
    let object = spath::object_of(&dir, &path).map_err(|error| vm.fail_name(error))?;
    let item = vm.syms.intern(object);
    if vm.is_missing_object(item)? {
        return vm.host_builtin("storePath", &[vm.arg(a, 0)]);
    }
    let own = vm.ctxs.one(Elem { item, tag: tag::PATH });
    let context = vm.ctxs.join(context, own);
    Ok(vm.heap.string(&path, context))
}

fn get_env(vm: &mut Vm, a: Args) -> Answer {
    let why = "while evaluating the first argument passed to builtins.getEnv";
    let name = vm.need(Vm::need_plain_text, vm.arg(a, 0), why)?;
    let value = if vm.options.pure { None } else { sys::env(&name) };
    Ok(vm.heap.string(&value.unwrap_or_default(), 0))
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    #[test]
    fn paths() {
        for (expression, expected) in [
            ("baseNameOf \"/a/b/\"", "\"b\""),
            ("baseNameOf /a/b", "\"b\""),
            ("dirOf /a/b", "/a"),
            ("dirOf \"a/b/c\"", "\"a/b\""),
            ("dirOf \"a\"", "\".\""),
            ("dirOf \"/a\"", "\"/\""),
            ("builtins.toPath \"/a/../b\"", "\"/b\""),
            ("builtins.toPath \"a\"", "error: string 'a' doesn't represent an absolute path"),
            ("builtins.pathExists /no/such/file", "false"),
            ("builtins.pathExists \"/dev/\"", "true"),
            ("builtins.readFileType /dev", "\"directory\""),
            ("import /no/such/file.nix", "error: path '/no/such/file.nix' does not exist"),
            ("builtins.isFunction (import <nix/fetchurl.nix>)", "true"),
            ("(builtins.tryEval <no-such-name>).success", "false"),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }
}
