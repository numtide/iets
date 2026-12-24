//! Flakes with a lock file, without the network. The source in Nix is flake.cc.
//!
//! The root is a folder on the disk. An input is a store object that must be there already.

mod commits;
mod input;
mod lock;
mod reference;
mod schema;
mod trees;

use reference::{Attr, Attrs, Reference, parse, parse_absolute, text_attr, to_text, without_fragment};

use lock::Values;
use trees::is_locked;

use crate::builtins::internal_builtin;
use crate::error::{Class, Failed, Msg};
use crate::files::{joined, parent};
use crate::internal;
use crate::parse::canonical_path;
use crate::spath;
use crate::sym;
use crate::sys::{self, FileKind};
use crate::vm::Vm;
use crate::word::*;

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct Flakes {}

type Answer = Result<Word, Failed>;

/// The source tree of a flake.
struct Root {
    /// Its store path, or the folder of a flake in an object that is mounted already.
    store_path: Vec<u8>,
    /// What Nix calls the locked input.
    input: Attrs,
    /// The folder of the flake in the tree, or an empty text.
    dir: Vec<u8>,
    /// How Nix shows the flake.
    shown: String,
}

/// `parseAttrPath`: a dot separates, and quotes can hold one.
fn attribute_path(text: &str) -> Option<Vec<String>> {
    let (mut parts, mut part, mut is_quoted) = (Vec::new(), String::new(), false);
    for c in text.chars() {
        match c {
            '"' => is_quoted = !is_quoted,
            '.' if !is_quoted => parts.push(std::mem::take(&mut part)),
            _ => part.push(c),
        }
    }
    if !part.is_empty() {
        parts.push(part);
    }
    (!is_quoted).then_some(parts)
}

/// `getActualAttrPaths` of an installable: the paths to try, in this order.
fn output_paths(fragment: &str, system: &str) -> Vec<String> {
    if let Some(full) = fragment.strip_prefix('.') {
        return vec![full.to_string()];
    }
    let sets = if fragment.is_empty() { ["packages", "defaultPackage"] } else { ["packages", "legacyPackages"] };
    let mut paths = sets.map(|set| format!("{set}.{system}")).to_vec();
    if fragment.is_empty() {
        paths[0].push_str(".default");
    } else {
        paths.iter_mut().for_each(|path| *path = format!("{path}.{fragment}"));
        paths.push(fragment.to_string());
    }
    paths
}

/// `'a', 'b' or 'c'`
fn choices(names: &[String]) -> String {
    let names: Vec<String> = names.iter().map(|name| format!("'{name}'")).collect();
    match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => names.concat(),
    }
}

impl Vm {
    /// The value of `FLAKE#ATTRIBUTE` on the command line of `nix eval`.
    pub fn eval_installable(&mut self, installable: &str) -> Answer {
        let mut reference = parse(installable, true).map_err(|why| self.fail_reference(why))?;
        self.read_input(&mut reference.input)?;
        self.set_local_folder(installable, &mut reference)?;
        let flake = self.flake_of(&reference)?;
        let outputs = self.need_attr(flake, sym::OUTPUTS)?;
        let system = String::from_utf8_lossy(&self.options.system).into_owned();
        let paths = output_paths(&reference.fragment, &system);
        for path in &paths {
            let Some(names) = attribute_path(path) else {
                let msg = format!("missing closing quote in selection path '{path}'");
                return Err(self.failed(Class::Syntax, msg));
            };
            if let Some(cell) = self.find_along(outputs, &names)? {
                return self.forced(cell);
            }
        }
        let place = reference.text();
        let msg = format!("flake '{place}' does not provide attribute {}", choices(&paths));
        Err(self.failed(Class::Eval, msg))
    }

    /// Makes a path on the command line absolute. One without a scheme can also be a folder in a flake.
    fn set_local_folder(&mut self, installable: &str, reference: &mut Reference) -> Result<(), Failed> {
        let Some(path) = text_attr(&reference.input, "path") else { return Ok(()) };
        let here = sys::current_dir().unwrap_or_else(|_| b"/".to_vec());
        let mut path =
            if path.starts_with('/') { canonical_path(path.as_bytes()) } else { joined(&here, path.as_bytes()) };
        if reference.bare {
            let exists = |folder: &[u8], name: &[u8]| sys::stat(&joined(folder, name)).is_ok();
            while !exists(&path, b"flake.nix") {
                if path == b"/" {
                    return Err(self.failed(Class::Eval, "could not find a flake.nix file"));
                }
                path = parent(&path).to_vec();
            }
            let mut folder = &path[..];
            while folder != b"/" {
                if exists(folder, b".git") {
                    let dir = String::from_utf8_lossy(&path[folder.len()..]).into_owned();
                    let dir = Some(dir.trim_start_matches('/')).filter(|dir| !dir.is_empty());
                    if dir.is_some() && !reference.dir.is_empty() {
                        let msg = format!("flake URL '{installable}' has an inconsistent 'dir' parameter");
                        return Err(self.failed(Class::Eval, msg));
                    }
                    let dir = dir.unwrap_or(&reference.dir).to_string();
                    let is_shallow = exists(folder, b".git/shallow");
                    reference.set_repository(&String::from_utf8_lossy(folder), &dir, is_shallow);
                    return Ok(());
                }
                folder = parent(folder);
            }
        }
        let path = String::from_utf8_lossy(&path).into_owned();
        reference.input.insert("path".into(), Attr::Text(path));
        reference.take_parameters().map_err(|why| self.fail_reference(why))
    }

    /// The cell at the end of a path of attributes, or `None` if a step does not exist.
    fn find_along(&mut self, set: Word, names: &[String]) -> Result<Option<Word>, Failed> {
        let mut cell = set;
        for name in names {
            let value = self.forced(cell)?;
            if !self.is_set(value) {
                return Ok(None);
            }
            let name = self.name_of(name.as_bytes());
            let Some(next) = self.get(value, name) else { return Ok(None) };
            cell = next;
        }
        Ok(Some(cell))
    }

    /// `builtins.getFlake`
    pub(crate) fn get_flake(&mut self, cell: Word) -> Answer {
        let value = self.forced(cell)?;
        if let Some(path) = self.heap.as_path(value) {
            let path = path.to_vec();
            let path = self.resolved(&path, true)?;
            return self.flake_in_store(&path, b"");
        }
        let text = self.need_plain_text(value);
        let text = self.explain(text, "while evaluating the argument passed to builtins.getFlake")?;
        let text = String::from_utf8_lossy(&text).into_owned();
        let reference = self.absolute_reference(&text)?;
        self.text_of_input(reference.input.clone())?;
        if self.options.pure && !is_locked(&reference.input) {
            let msg = format!(
                "cannot call 'getFlake' on unlocked flake reference '{text}', at «none»:0 (use --impure to override)"
            );
            return Err(self.failed(Class::Eval, msg));
        }
        if let Some(path) = text_attr(&reference.input, "path")
            && self.is_mounted(path.as_bytes())
        {
            return self.flake_in_store(path.as_bytes(), reference.dir.as_bytes());
        }
        self.flake_of(&reference)
    }

    /// A flake in a store object. Nix knows nothing about its source tree. `call_flake` fails for any other folder.
    fn flake_in_store(&mut self, path: &[u8], dir: &[u8]) -> Answer {
        let path = joined(path, dir);
        let (object, rest) = spath::split(&self.options.store_dir, &path).unwrap_or((&path, b""));
        let dir = rest.strip_prefix(b"/").unwrap_or(rest).to_vec();
        self.call_flake(Root { store_path: object.to_vec(), input: Attrs::new(), dir, shown: "flake:get-flake".into() })
    }

    fn flake_of(&mut self, reference: &Reference) -> Answer {
        if !matches!(text_attr(&reference.input, "type"), Some("path" | "git")) {
            let shown = to_text(reference.input.clone()).unwrap_or_default();
            if text_attr(&reference.input, "type") == Some("tarball") {
                self.check_local_archive(&shown)?;
            }
            self.need_feature("flakes", "")?;
            return Err(self.unsupported(&format!("the flake '{shown}', because it is not a local folder")));
        }
        self.need_folder(&reference.input)?;
        let (store_path, input) = self.source_tree(&reference.input)?;
        let dir = canonical_path(format!("/{}", reference.dir).as_bytes())[1..].to_vec();
        let file = joined(&[b"/", &dir[..]].concat(), b"flake.nix");
        self.need_tracked(&reference.input, &input, &store_path, &String::from_utf8_lossy(&file[1..]))?;
        self.call_flake(Root { store_path, input, dir, shown: reference.text() })
    }

    /// The source tree with the attributes of `inputs.self`, if it does not have them. `applySelfAttrs`
    fn fetched_again(&mut self, root: &Root, own: Attrs) -> Result<Option<Root>, Failed> {
        let is_git = text_attr(&root.input, "type") == Some("git");
        if !is_git || own.iter().all(|(name, value)| root.input.get(name) == Some(value)) {
            return Ok(None);
        }
        let mut input = root.input.clone();
        input.extend(own);
        for name in ["narHash", "dirtyRev", "dirtyShortRev"] {
            input.remove(name);
        }
        let (store_path, input) = self.source_tree(&input)?;
        Ok(Some(Root { store_path, input, dir: root.dir.clone(), shown: root.shown.clone() }))
    }

    /// `callFlake`
    fn call_flake(&mut self, root: Root) -> Answer {
        let folder = joined(&root.store_path, &root.dir);
        let file = joined(&folder, b"flake.nix");
        let cell = self.import(&file);
        if cell == ERR {
            return Err(Failed);
        }
        let schema = self.read_flake(&file, cell, &root.shown)?;
        let flake = self.need_set(cell)?;
        if let Some(name) = schema.own.keys().find(|name| !["submodules", "lfs"].contains(&&***name)) {
            return Err(self.failed(Class::Eval, format!("flake 'self' attribute '{name}' is not supported")));
        }
        if let Some(root) = self.fetched_again(&root, schema.own)? {
            return self.call_flake(root);
        }
        // Nix, too, needs the feature only now.
        self.need_feature("flakes", "")?;
        let lock_file = joined(&folder, b"flake.lock");
        let text = match self.file_kind(&lock_file, true)? {
            Some(FileKind::Regular { .. }) => self.file_text(&lock_file)?,
            _ => lock::EMPTY.into(),
        };
        let lock = self.read_lock(&text, &lock_file).map_err(|_| self.trace_lock(&root))?;
        if spath::split(&self.options.store_dir, &folder).is_none() {
            let msg = Msg::new("path '").path(&folder).text("' is not in the Nix store");
            return Err(self.failed(Class::Eval, msg));
        }
        self.check_inputs(&lock, schema.inputs)?;
        let outputs = self.need_attr(flake, sym::OUTPUTS)?;
        let outputs = self.need_function(outputs)?;
        self.check_arguments(&lock, outputs)?;

        let source_info_name = self.name_of(b"sourceInfo");
        let store_path = self.syms.intern(&root.store_path);
        let mut source_info = self.tree_entries(store_path, &root.input);
        if text_attr(&root.input, "type") == Some("git") {
            self.add_count(&root.input, &mut source_info);
        }
        let source_info = self.tree_set(&mut source_info);
        let dir_name = self.name_of(b"dir");
        let dir = self.heap.string(&root.dir, 0);
        let root_override = self.set_of(&mut [(source_info_name, source_info), (dir_name, dir)], 0);
        self.ranks.note(lock.root);
        let overrides = self.single(lock.root, root_override, 0);
        let text = self.heap.string(&text, 0);
        let function = self.import(internal::CALL_FLAKE);
        let fetch = internal_builtin("fetchFinalTree");
        self.called(function, &[text, overrides, fetch])
    }

    #[cold]
    fn trace_lock(&mut self, root: &Root) -> Failed {
        let mut input = root.input.clone();
        input.insert("dir".into(), Attr::Text(String::from_utf8_lossy(&root.dir).into_owned()));
        let shown = to_text(input).unwrap_or_else(|_| root.shown.clone());
        self.trace(format!("while updating the lock file of flake '{shown}'"), None);
        Failed
    }

    /// `builtins.parseFlakeRef`
    pub(crate) fn parse_flake_ref(&mut self, cell: Word) -> Answer {
        let text = self.need_plain_text(cell);
        let text = self.explain(text, "while evaluating the argument passed to builtins.parseFlakeRef")?;
        let reference = self.absolute_reference(&String::from_utf8_lossy(&text))?;
        let mut attrs = reference.input;
        if !reference.dir.is_empty() {
            attrs.insert("dir".into(), Attr::Text(reference.dir));
        }
        let mut entries = Vec::new();
        for (name, value) in attrs {
            let value = match value {
                Attr::Text(text) => self.heap.string(text.as_bytes(), 0),
                Attr::Int(number) => self.heap.int(number as i64),
                Attr::Flag(flag) => bool_word(flag),
            };
            entries.push((self.name_of(name.as_bytes()), value));
        }
        Ok(self.set_of(&mut entries, 0))
    }

    fn absolute_reference(&mut self, text: &str) -> Result<Reference, Failed> {
        let mut reference = parse_absolute(text).map_err(|why| self.fail_reference(why))?;
        self.need_input_feature(&reference.input)?;
        self.read_input(&mut reference.input)?;
        without_fragment(text, reference).map_err(|why| self.fail_reference(why))
    }

    /// `builtins.flakeRefToString`
    pub(crate) fn flake_ref_to_string(&mut self, cell: Word) -> Answer {
        let set = self.set_for(cell, "while evaluating the argument passed to builtins.flakeRefToString")?;
        let mut attrs = match self.attrs_of(set, Values::NoPaths)? {
            Ok(attrs) => attrs,
            Err(name) => return Err(self.bad_flake_ref_attribute(set, &name)),
        };
        let dir = attrs.remove("dir");
        self.check_input(&mut attrs)?;
        attrs.extend(dir.map(|dir| ("dir".into(), dir)));
        let text = self.text_of_input(attrs)?;
        Ok(self.heap.string(text.as_bytes(), 0))
    }

    #[cold]
    fn bad_flake_ref_attribute(&mut self, set: Word, name: &str) -> Failed {
        let name = self.syms.intern(name.as_bytes());
        let shown = self.quoted_name(name);
        let value = self.get(set, name).unwrap_or(NULL);
        let value = self.force(value);
        if let Some(number) = self.heap.as_int(value) {
            let msg = Msg::new("negative value given for flake ref attr ").bytes(&shown);
            return self.failed(Class::Eval, msg.text(&format!(": {number}")));
        }
        let msg = Msg::new(
            "flake reference attribute sets may only contain integers, Booleans, and strings, but attribute '",
        );
        let msg = msg.bytes(&shown).text("' is ").bytes(&self.type_text(value));
        self.failed(Class::Eval, msg)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::testing::vm_with;
    use crate::vm::Options;

    const FLAKE: &str = r#"{
      inputs.a.url = "path:./a";
      inputs.a.inputs.b.follows = "b";
      inputs.b.url = "path:./b?dir=inner";
      inputs.data = { url = "path:./data"; flake = false; };
      inputs.again.follows = "a/b";
      outputs = { self, a, b, data, again }: {
        value = [ a.value again.value (builtins.readFile "${data}/text") ];
        names = builtins.attrNames self;
        folder = self.sourceInfo.outPath == self.outPath && again == b;
        packages.x86_64-linux = { "with.dot" = 7; default = 9; };
        legacyPackages.x86_64-linux.old = 8;
      };
    }"#;

    /// As `nix flake lock` writes it.
    const LOCK: &str = r#"{
  "nodes": {
    "a": {
      "inputs": {
        "b": [
          "b"
        ]
      },
      "locked": {
        "path": "./a",
        "type": "path"
      },
      "original": {
        "path": "./a",
        "type": "path"
      },
      "parent": []
    },
    "b": {
      "locked": {
        "dir": "inner",
        "path": "./b",
        "type": "path"
      },
      "original": {
        "dir": "inner",
        "path": "./b",
        "type": "path"
      },
      "parent": []
    },
    "data": {
      "flake": false,
      "locked": {
        "path": "./data",
        "type": "path"
      },
      "original": {
        "path": "./data",
        "type": "path"
      },
      "parent": []
    },
    "root": {
      "inputs": {
        "a": "a",
        "again": [
          "a",
          "b"
        ],
        "b": "b",
        "data": "data"
      }
    }
  },
  "root": "root",
  "version": 7
}"#;

    /// A new folder that goes away with its value.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str, flake: &str, lock: &str) -> Folder {
            let folder = Folder(std::env::temp_dir().join(format!("nixeval-{name}-{}", std::process::id())));
            let files = [
                ("flake.nix", flake),
                ("flake.lock", lock),
                (
                    "a/flake.nix",
                    r#"{ inputs.b.url = "path:../b"; outputs = { self, b }: { value = "a with ${b.value}"; }; }"#,
                ),
                ("b/inner/flake.nix", "{ outputs = _: { value = import ../text.nix; }; }"),
                ("b/text.nix", "\"b\""),
                ("data/text", "data"),
            ];
            for (file, text) in files {
                let path = folder.0.join(file);
                fs::create_dir_all(path.parent().unwrap_or(Path::new("/"))).expect("a folder");
                fs::write(path, text).expect("a file");
            }
            folder
        }

        fn eval(&self, attribute: &str) -> String {
            let features = vec!["flakes".to_string()];
            let (_lock, mut vm) = vm_with(Options { pure: true, features, ..Options::default() });
            let mut out = Vec::new();
            let value = vm.eval_installable(&format!("path:{}#{attribute}", self.0.display()));
            let printed = value.and_then(|value| vm.deep(value).and_then(|()| vm.print(value, &mut out)));
            if printed.is_err() {
                out.clear();
                vm.report(&mut out, false);
            }
            String::from_utf8_lossy(&out).trim_end().to_string()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn inputs_and_outputs() {
        let folder = Folder::new("flake", FLAKE, LOCK);
        for (attribute, expected) in [
            ("value", r#"[ "a with b" "b" "data" ]"#),
            ("folder", "true"),
            (
                "names",
                r#"[ "_type" "folder" "inputs" "lastModified" "lastModifiedDate" "legacyPackages" "names" "narHash" "outPath" "outputs" "packages" "sourceInfo" "value" ]"#,
            ),
            (r#""with.dot""#, "7"),
            ("old", "8"),
            (".legacyPackages.x86_64-linux.old", "8"),
            ("", "9"),
        ] {
            assert_eq!(folder.eval(attribute), expected, "{attribute}");
        }
        let error = folder.eval("nope");
        let expected =
            "does not provide attribute 'packages.x86_64-linux.nope', 'legacyPackages.x86_64-linux.nope' or 'nope'";
        assert!(error.contains(expected), "{error}");
    }

    #[test]
    fn incomplete_lock_files() {
        let changed = [
            (
                FLAKE.replace("path:./b?", "path:./c?"),
                LOCK.to_string(),
                "input 'b' is 'path:./c?dir=inner' in flake.nix",
            ),
            (FLAKE.replace("\"a/b\"", "\"b\""), LOCK.to_string(), "input 'again' follows 'b' in flake.nix"),
            (
                FLAKE.replace("data, again", "data, again, more"),
                LOCK.to_string(),
                "the argument 'more' of 'outputs' is not in it",
            ),
            (FLAKE.to_string(), LOCK.replace("\"a\": \"a\",", ""), "it has no input 'a' for a 'follows'"),
            (FLAKE.to_string(), LOCK.replace("\"path\": \"./b\"", "\"path\": \"/b\""), "node 'b' has no 'narHash'"),
        ];
        for (flake, lock, expected) in changed {
            let error = Folder::new("lock", &flake, &lock).eval("value");
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    /// The messages come from Nix 2.36.0.
    #[test]
    fn values_that_nix_does_not_evaluate() {
        let outputs = "outputs = _: { value = 1; };";
        for (rest, expected) in [
            ("let a = 1; in { OUT }", "must be an attribute set"),
            ("{ description = \"a\" + \"b\"; OUT }", "expected a string but got a thunk at"),
            ("rec { description = outputs2; outputs2 = \"a\"; OUT }", "expected a string but got a thunk at"),
            ("{ inputs.x.url = 1; OUT }", "expected a string or a path but got an integer at"),
            ("{ inputs.x.flake = !true; OUT }", "expected a Boolean but got a thunk at"),
            ("{ inputs.x.follows = \"a b\"; OUT }", "invalid flake input attribute path element 'a b'"),
            ("{ inputs.x = { url = \"path:/a\"; foo = 1; }; OUT }", "unexpected flake input attribute 'foo', at"),
            ("{ inputs.x = { type = \"git\"; url = \"a\"; }; OUT }", "'a' doesn't have a scheme"),
            ("{ inputs.x.url = \"./a?foo=1\"; OUT }", "path URL 'path:./a?foo=1' has unsupported parameter 'foo'"),
            ("{ inputs.self.foo = 1; OUT }", "flake 'self' attribute 'foo' is not supported"),
            ("{ nixConfig.a = \"a\" + \"b\"; OUT }", "flake configuration setting 'a' is a thunk"),
            ("{ foo = 1; OUT }", "has an unsupported attribute 'foo', at"),
            ("{ }", "lacks attribute 'outputs'"),
        ] {
            let error = Folder::new("schema", &rest.replace("OUT", outputs), "").eval("value");
            assert!(error.contains(expected), "{expected}: {error}");
        }
        let flake =
            "{ ${\"desc\" + \"ription\"} = 1; nixConfig = { a = [ \"b\" ]; }; inputs.self.submodules = true; OUT }";
        assert_eq!(Folder::new("names", &flake.replace("OUT", outputs), EMPTY_LOCK).eval("value"), "1");
    }

    const EMPTY_LOCK: &str = "{\"nodes\": {\"root\": {}}, \"root\": \"root\", \"version\": 7}";

    #[test]
    fn dates() {
        for (seconds, expected) in
            [(0, "19700101000000"), (951_782_400, "20000229000000"), (1_797_996_209, "20261223032329")]
        {
            assert_eq!(trees::date_text(seconds), expected);
        }
    }
}
