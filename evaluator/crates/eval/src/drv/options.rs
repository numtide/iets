//! The options for the builder. Nix reads them when it makes a derivation, and refuses the wrong ones.
//! The source is `derivationOptionsFromStructuredAttrs` in N/../libstore/derivation-options.cc.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::known::Inputs;
use super::{Draft, words};
use crate::collect::Caller;
use crate::ctx::Union;
use crate::error::{Class, Failed, Msg};
use crate::spath;
use crate::vm::Vm;
use crate::word::*;

/// The names of the options in structured attributes.
pub fn is_option(name: &[u8]) -> bool {
    matches!(
        name,
        b"outputChecks"
            | b"unsafeDiscardReferences"
            | b"exportReferencesGraph"
            | b"__sandboxProfile"
            | b"__noChroot"
            | b"__impureHostDeps"
            | b"impureEnvVars"
            | b"__darwinAllowLocalNetworking"
            | b"requiredSystemFeatures"
            | b"preferLocalBuild"
            | b"allowSubstitutes"
    )
}

fn is_file_name(name: &[u8]) -> bool {
    !name[0].is_ascii_digit()
        && !b".-".contains(&name[0])
        && name.iter().all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(c))
}

/// The options of one derivation. `values` is the set of them.
struct Reader<'v> {
    vm: &'v mut Vm,
    values: Word,
    inputs: &'v Inputs,
    on_warning: OnWarning,
}

#[derive(Clone, Copy, PartialEq)]
enum OnWarning {
    Say,
    Drop,
    /// A trial fails in place of a warning.
    Fail,
}

type Checked = Result<(), Failed>;

/// The system feature of a builder that submits its outputs.
pub const BUILDER_RPC: &[u8] = b"builder-rpc-v0";

impl Vm {
    /// The name in the JSON library of Nix for the type of a value.
    pub(super) fn json_type(&self, value: Word) -> &'static str {
        match self.type_name(value) {
            "null" => "null",
            "a Boolean" => "boolean",
            "an integer" | "a float" => "number",
            "a string" => "string",
            "a list" => "array",
            _ => "object",
        }
    }

    /// A derivation that is not in the store yet has its options read again, to write it.
    pub(super) fn check_written(&mut self, draft: &Draft, inputs: &Inputs, drv: Sym) -> Checked {
        if self.options.read_only || draft.options.is_empty() && draft.graph.is_none() || self.is_silent(draft, inputs)
        {
            return Ok(());
        }
        // The store of the host reads them too, and gives the warnings then.
        let (is_there, on_warning) = if native::host::is_there() {
            (self.is_stored(drv)?, OnWarning::Drop)
        } else {
            (Path::new(OsStr::from_bytes(self.syms.text(drv))).exists(), OnWarning::Say)
        };
        if !is_there && self.read_options(draft, inputs, on_warning).is_err() {
            let msg = Msg::new("while checking derivation '").bytes(self.syms.text(drv)).text("'");
            self.trace(msg, None);
            return Err(Failed);
        }
        Ok(())
    }

    /// Whether another reading of the options gives no message. Then nobody has to ask the store for the derivation.
    fn is_silent(&mut self, draft: &Draft, inputs: &Inputs) -> bool {
        let is_silent = self.read_options(draft, inputs, OnWarning::Fail).is_ok();
        if !is_silent {
            self.error.forget();
        }
        is_silent
    }

    pub(super) fn check_options(&mut self, draft: &Draft, inputs: &Inputs) -> Checked {
        if self.read_options(draft, inputs, OnWarning::Say)? {
            let msg = "derivation uses the 'builder-rpc-v0' feature, which may only be used with content-addressing \
                       derivations";
            return Err(self.failed(Class::Other, msg));
        }
        Ok(())
    }

    /// Whether the builder needs the feature `BUILDER_RPC`.
    fn read_options(&mut self, draft: &Draft, inputs: &Inputs, on_warning: OnWarning) -> Result<bool, Failed> {
        if draft.options.is_empty() {
            if let Some(graph) = &draft.graph {
                Reader { vm: self, values: EMPTY_SET, inputs, on_warning }.graph_of_words(graph)?;
            }
            return Ok(draft.needs_rpc);
        }
        let values = self.from_any_json(&draft.options);
        let mut reader = Reader { vm: self, values, inputs, on_warning };
        reader.check()?;
        Ok(reader.has_system_feature(BUILDER_RPC))
    }
}

impl Reader<'_> {
    fn check(&mut self) -> Checked {
        self.option("outputChecks", Reader::output_checks)?;
        self.option("unsafeDiscardReferences", |reader, value| {
            let read = reader.each_value(value, |reader, _, flag| reader.need("boolean", flag));
            reader.vm.explain(read, "while parsing attribute 'unsafeDiscardReferences'")
        })?;
        self.option("exportReferencesGraph", |reader, value| match reader.vm.json_type(value) {
            "object" => reader.each_value(value, |reader, _, paths| reader.graph_paths(paths)),
            _ if reader.on_warning == OnWarning::Fail => Err(Failed),
            _ if reader.on_warning == OnWarning::Drop => Ok(()),
            _ => {
                reader.vm.drafts.warnings += 1;
                reader.vm.warn("'exportReferencesGraph' in structured attrs is not a JSON object, ignoring");
                reader.vm.go_on()
            }
        })?;
        for (name, kind) in [
            ("__sandboxProfile", "string"),
            ("__noChroot", "boolean"),
            ("__impureHostDeps", "array"),
            ("impureEnvVars", "array"),
            ("__darwinAllowLocalNetworking", "boolean"),
            ("requiredSystemFeatures", "array"),
            ("preferLocalBuild", "boolean"),
            ("allowSubstitutes", "boolean"),
        ] {
            self.option(name, |reader, value| {
                let read = if kind == "array" { reader.texts(value) } else { reader.need(kind, value) };
                reader.vm.explain(read, &format!("while parsing attribute \"{name}\""))
            })?;
        }
        Ok(())
    }

    fn option(&mut self, name: &str, check: impl FnOnce(&mut Self, Word) -> Checked) -> Checked {
        self.member(self.values, name).map_or(Ok(()), |value| check(self, value))
    }

    fn member(&mut self, set: Word, name: &str) -> Option<Word> {
        self.vm.member_named(set, name)
    }

    fn has_system_feature(&mut self, feature: &[u8]) -> bool {
        let Some(features) = self.member(self.values, "requiredSystemFeatures") else { return false };
        (0..self.vm.length(features)).any(|i| self.vm.text_of(self.vm.heap.item(features, i)) == feature)
    }

    /// `ensureType` in json-utils.cc
    fn need(&mut self, kind: &str, value: Word) -> Checked {
        let found = self.vm.json_type(value);
        if found == kind {
            return Ok(());
        }
        let mut shown = Vec::new();
        self.vm.json(Caller::Any, value, false, &mut shown, &mut Union::default())?;
        let msg = format!("Expected JSON value to be of type '{kind}' but it is of type '{found}': ");
        Err(self.vm.failed(Class::Other, Msg::new(&msg).bytes(&shown)))
    }

    fn each_item(&mut self, list: Word, mut check: impl FnMut(&mut Self, Word) -> Checked) -> Checked {
        for i in 0..self.vm.length(list) {
            self.vm.go_on_ahead()?;
            let item = self.vm.heap.item(list, i);
            check(self, item)?;
        }
        Ok(())
    }

    /// Reads an object, in the order of the names.
    fn each_value(&mut self, set: Word, mut check: impl FnMut(&mut Self, Sym, Word) -> Checked) -> Checked {
        self.need("object", set)?;
        let mut entries = self.vm.entries(set);
        entries.sort_by_cached_key(|entry| self.vm.syms.text(entry.0).to_vec());
        for (name, value) in entries {
            check(self, name, value)?;
        }
        Ok(())
    }

    fn texts(&mut self, list: Word) -> Checked {
        self.need("array", list)?;
        self.each_item(list, |reader, text| reader.need("string", text))
    }

    fn output_checks(&mut self, checks: Word) -> Checked {
        self.each_value(checks, |reader, output, checks| {
            reader.need("object", checks)?;
            for name in ["maxSize", "maxClosureSize"] {
                let kind = reader.member(checks, name).map_or("number", |size| reader.vm.json_type(size));
                if kind != "number" {
                    let msg = format!("[json.exception.type_error.302] type must be number, but is {kind}");
                    return Err(reader.vm.failed(Class::Library, msg));
                }
            }
            for name in ["allowedReferences", "disallowedReferences", "allowedRequisites", "disallowedRequisites"] {
                let Some(list) = reader.member(checks, name) else { continue };
                if let Err(failed) = reader.texts(list) {
                    let msg = Msg::new("while parsing attribute 'outputChecks.\"").bytes(reader.vm.syms.text(output));
                    reader.vm.trace(msg.text("\".").text(name).text("'"), None);
                    return Err(failed);
                }
            }
            Ok(())
        })
    }

    fn graph_paths(&mut self, paths: Word) -> Checked {
        match self.vm.json_type(paths) {
            "array" => self.each_item(paths, Reader::graph_paths),
            "string" => self.store_object(&self.vm.text_of(paths).to_vec()),
            _ => Err(self.vm.failed(Class::Other, "'exportReferencesGraph' value is not an array or a string")),
        }
    }

    /// `exportReferencesGraph` without structured attributes: pairs of a file name and a store path.
    fn graph_of_words(&mut self, text: &[u8]) -> Checked {
        let words: Vec<&[u8]> = words(text).collect();
        if !words.len().is_multiple_of(2) {
            let msg = Msg::new("odd number of tokens in 'exportReferencesGraph': '").bytes(text).text("'");
            return Err(self.vm.failed(Class::Other, msg));
        }
        words.as_chunks::<2>().0.iter().try_for_each(|pair| {
            if !is_file_name(pair[0]) {
                let msg = Msg::new("invalid file name '").bytes(pair[0]).text("' in 'exportReferencesGraph'");
                return Err(self.vm.failed(Class::Other, msg));
            }
            self.store_object(pair[1])
        })
    }

    /// The path can go on below the store object. An input whose path is not known has a placeholder.
    fn store_object(&mut self, path: &[u8]) -> Checked {
        if self.vm.has_feature("ca-derivations") && self.is_placeholder(path) {
            return Ok(());
        }
        let object = spath::object_of(&self.vm.options.store_dir, path).map(drop);
        object.map_err(|error| self.vm.fail_name(error))
    }

    fn is_placeholder(&self, path: &[u8]) -> bool {
        let mut inputs =
            self.inputs.drvs.iter().flat_map(|input| input.outputs.iter().map(|&output| (input.drv, output)));
        inputs.any(|(drv, output)| {
            let rest = path.strip_prefix(&self.vm.downstream_placeholder(drv, output)[..]);
            rest.is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::eval;

    fn path_with(attrs: &str) -> String {
        eval(&format!("(derivation {{ name = \"a\"; builder = \"b\"; system = \"s\"; {attrs} }}).drvPath"))
    }

    fn check(cases: &[(&str, &str)], start: &str) {
        for (attrs, expected) in cases {
            let answer = path_with(&format!("{start} {attrs}"));
            let good = if expected.is_empty() { answer.ends_with("-a.drv\"") } else { answer.contains(expected) };
            assert!(good, "{attrs}: {answer}");
        }
    }

    #[test]
    fn structured_options() {
        let cases = [
            ("allowSubstitutes = 0;", "Expected JSON value to be of type 'boolean' but it is of type 'number': 0"),
            ("preferLocalBuild = \"x\";", "of type 'boolean' but it is of type 'string': \"x\""),
            ("__noChroot = null;", "of type 'boolean' but it is of type 'null': null"),
            ("__sandboxProfile = 1;", "of type 'string'"),
            ("impureEnvVars = 1;", "of type 'array'"),
            ("__impureHostDeps = [ 1 ];", "of type 'string'"),
            ("unsafeDiscardReferences = 1;", "of type 'object'"),
            ("unsafeDiscardReferences.out = 1;", "of type 'boolean'"),
            ("outputChecks = 1;", "of type 'object'"),
            ("outputChecks.out = 1;", "of type 'object'"),
            ("outputChecks.out.maxSize = \"x\";", "type must be number, but is string"),
            ("outputChecks.out.maxSize = true;", "type must be number, but is boolean"),
            ("outputChecks.out.allowedReferences = 1;", "of type 'array'"),
            ("exportReferencesGraph.a = 1;", "'exportReferencesGraph' value is not an array or a string"),
            ("exportReferencesGraph.a = [ \"/x\" ];", "path '/x' is not in the Nix store"),
            ("allowSubstitutes = false; __noChroot = true;", ""),
            ("exportReferencesGraph = 1;", ""),
            ("outputChecks.zz = {};", ""),
            ("outputChecks.out = { maxSize = 1.5; maxClosureSize = -1; ignoreSelfRefs = 1; };", ""),
            ("outputChecks.out.allowedReferences = [ \"zz\" \"/x\" ];", ""),
            ("allowedReferences = 1;", ""),
            ("allowSubstitutes = 0; outputHash = \"\"; outputHashAlgo = \"sha256\";", ""),
            ("requiredSystemFeatures = [ \"a\" \"builder-rpc-v0\" ];", "'builder-rpc-v0' feature, which may only be"),
        ];
        check(&cases, "__structuredAttrs = true;");
        check(&[("allowSubstitutes = 0; exportReferencesGraph = 1;", "odd number of tokens")], "");
        check(&[("requiredSystemFeatures = [ \"builder-rpc-v0\" ];", "'builder-rpc-v0' feature")], "");
        check(&[("__json = \"[ ]\";", "type must be object, but is array")], "");
        check(&[("", "of type 'boolean'")], "__json = ''{\"allowSubstitutes\":0}'';");
    }

    #[test]
    fn graph_without_structured_attributes() {
        let cases = [
            ("a", "odd number of tokens in 'exportReferencesGraph': 'a'"),
            ("1a /x", "invalid file name '1a' in 'exportReferencesGraph'"),
            ("a /x", "path '/x' is not in the Nix store"),
            ("a /nix/store/", "path '/nix/store/' is not in the Nix store"),
            ("a /nix/store/x-y", "'x-y' is too short to be a valid store path basename"),
            ("a /nix/store/ob9p07z77phvv2hf6gm9f28syp39f1ag-a", "contains illegal base-32 character 'o'"),
            ("a /nix/store/1b9p07z77phvv2hf6gm9f28syp39f1ag-a!", "contains illegal character '!'"),
            ("a /nix/store/1b9p07z77phvv2hf6gm9f28syp39f1ag-a/b", ""),
            ("", ""),
        ];
        for (graph, expected) in cases {
            check(&[(&format!("exportReferencesGraph = \"{graph}\";"), expected)], "");
        }
    }
}
