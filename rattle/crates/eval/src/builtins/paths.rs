//! Files and paths.

use super::strings::result;
use super::{Answer, Args, builtins};
use crate::error::{Class, Failed, Msg};
use crate::files::{base_name, joined, parent};
use crate::ops::Coerce;
use crate::parse::canonical_path;
use crate::spath::stand_in;
use crate::sym;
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
    "__storePath" 1 Value store_path;
    "__getEnv" 1 Value get_env;
}

impl Vm {
    /// `coerceToPath` in N/eval.cc.
    ///
    /// STAND-IN (team F): a path in the context that is not built yet is an error for Nix only if somebody needs its files.
    pub fn need_path(&mut self, cell: Word) -> Result<(Vec<u8>, CtxId), Failed> {
        let (mut text, mut context) = (Vec::new(), 0);
        self.coerce(cell, Coerce::PLAIN, &mut text, &mut context)?;
        if text.first() != Some(&b'/') {
            let msg = Msg::new("string '").bytes(&text).text("' doesn't represent an absolute path");
            return Err(self.failed(Class::Eval, msg));
        }
        Ok((canonical_path(&text), context))
    }
}

fn import(vm: &mut Vm, a: Args) -> Answer {
    let (path, _) = vm.need_path(vm.arg(a, 0))?;
    result(vm.import(&path))
}

fn scoped_import(vm: &mut Vm, a: Args) -> Answer {
    let (path, _) = vm.need_path(vm.arg(a, 1))?;
    let scope = vm.need_set(vm.arg(a, 0))?;
    vm.import_with(scope, &path)
}

fn find_file(vm: &mut Vm, a: Args) -> Answer {
    let search = vm.need_list(vm.arg(a, 0))?;
    let name = vm.need_plain_text(vm.arg(a, 1))?;
    result(vm.find_file(search, &name))
}

fn path_exists(vm: &mut Vm, a: Args) -> Answer {
    let value = vm.arg(a, 0);
    let ends_as_folder = |text: &[u8]| text.ends_with(b"/") || text.ends_with(b"/.");
    let must_be_folder = vm.heap.is_string(value) && ends_as_folder(vm.text_of(value));
    let (path, _) = vm.need_path(value)?;
    let exists = if must_be_folder {
        sys::stat(&path).is_ok_and(|kind| kind == FileKind::Dir)
    } else {
        sys::lstat(&path).is_ok()
    };
    Ok(bool_word(exists))
}

/// STAND-IN (team F): the text of a store file has no context here.
fn read_file(vm: &mut Vm, a: Args) -> Answer {
    let (path, _) = vm.need_path(vm.arg(a, 0))?;
    let text = match sys::read_file(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(vm.fail_no_path(&path)),
        Err(error) => return Err(vm.fail_io("reading file", &path, error)),
    };
    if text.contains(&0) {
        let msg = Msg::new("the contents of the file '").bytes(&path).text("' cannot be represented as a Nix string");
        return Err(vm.failed(Class::Eval, msg));
    }
    Ok(vm.heap.string(&text, 0))
}

/// Gives the string for a kind of file.
fn kind_words(vm: &mut Vm) -> impl Fn(FileKind) -> Word + use<> {
    let names: [&[u8]; 4] = [b"regular", b"directory", b"symlink", b"unknown"];
    let words = names.map(|name| sym_word(vm.syms.intern(name)));
    move |kind| match kind {
        FileKind::Regular { .. } => words[0],
        FileKind::Dir => words[1],
        FileKind::Link => words[2],
        FileKind::Other => words[3],
    }
}

fn read_file_type(vm: &mut Vm, a: Args) -> Answer {
    let (path, _) = vm.need_path(vm.arg(a, 0))?;
    match sys::lstat(&path) {
        Ok(kind) => Ok(kind_words(vm)(kind)),
        Err(_) => Err(vm.fail_no_path(&path)),
    }
}

fn read_dir(vm: &mut Vm, a: Args) -> Answer {
    let (path, _) = vm.need_path(vm.arg(a, 0))?;
    let files = match sys::read_dir(&path) {
        Ok(files) => files,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(vm.fail_no_path(&path)),
        Err(error) => return Err(vm.fail_io("reading directory", &path, error)),
    };
    let word_of_kind = kind_words(vm);
    let mut entries = Vec::with_capacity(files.len());
    for (name, kind) in files {
        entries.push((vm.syms.intern(&name), word_of_kind(kind)));
    }
    Ok(vm.set_of(&mut entries, 0))
}

fn base_name_of(vm: &mut Vm, a: Args) -> Answer {
    let (mut text, mut context) = (Vec::new(), 0);
    vm.coerce(vm.arg(a, 0), Coerce::PLAIN, &mut text, &mut context)?;
    if text.len() > 1 && text.ends_with(b"/") {
        text.pop();
    }
    Ok(vm.heap.string(base_name(&text), context))
}

fn dir_of(vm: &mut Vm, a: Args) -> Answer {
    let value = vm.arg(a, 0);
    if let Some(path) = vm.heap.as_path(value) {
        let folder = parent(path).to_vec();
        return Ok(vm.heap.path(&folder));
    }
    let (mut text, mut context) = (Vec::new(), 0);
    vm.coerce(value, Coerce::PLAIN, &mut text, &mut context)?;
    let folder = if text.contains(&b'/') { parent(&text) } else { b"." };
    Ok(vm.heap.string(folder, context))
}

fn to_path(vm: &mut Vm, a: Args) -> Answer {
    let (path, context) = vm.need_path(vm.arg(a, 0))?;
    Ok(vm.heap.string(&path, context))
}

/// STAND-IN (team F): it reads `path` and `name`, and neither calls `filter` nor looks at `recursive` and `sha256`.
fn path(vm: &mut Vm, a: Args) -> Answer {
    let args = vm.need_set(vm.arg(a, 0))?;
    let path = vm.need_attr(args, sym::PATH)?;
    let (path, _) = vm.need_path(path)?;
    let name = match vm.get(args, sym::NAME) {
        Some(name) => vm.need_plain_text(name)?,
        None => base_name(&path).to_vec(),
    };
    Ok(vm.heap.string(&stand_in(&name, &path), 0))
}

/// STAND-IN (team F): it does not call the filter.
fn filter_source(vm: &mut Vm, a: Args) -> Answer {
    let (path, _) = vm.need_path(vm.arg(a, 1))?;
    vm.need_function(vm.arg(a, 0))?;
    Ok(vm.heap.string(&stand_in(base_name(&path), &path), 0))
}

/// STAND-IN (team F): it writes nothing, and the path is not the real one.
fn to_file(vm: &mut Vm, a: Args) -> Answer {
    let name = vm.need_plain_text(vm.arg(a, 0))?;
    let text = vm.need_string(vm.arg(a, 1))?;
    let path = stand_in(&name, vm.text_of(text));
    Ok(vm.heap.string(&path, 0))
}

/// STAND-IN (team F): it checks nothing.
fn store_path(vm: &mut Vm, a: Args) -> Answer {
    let (path, context) = vm.need_path(vm.arg(a, 0))?;
    Ok(vm.heap.string(&joined(&path, b""), context))
}

fn get_env(vm: &mut Vm, a: Args) -> Answer {
    let name = vm.need_plain_text(vm.arg(a, 0))?;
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
            ("builtins.pathExists \"/proc/\"", "true"),
            ("builtins.readFileType /proc", "\"directory\""),
            ("import /no/such/file.nix", "error: path '/no/such/file.nix' does not exist"),
            ("builtins.isFunction (import <nix/fetchurl.nix>)", "true"),
            ("(builtins.tryEval <no-such-name>).success", "false"),
        ] {
            assert_eq!(eval(expression), expected, "{expression}");
        }
    }
}
