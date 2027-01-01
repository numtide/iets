use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::{error, fmt, fs, str};

use serde_core::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};

use crate::bytescan::Escapes;
use crate::sys::fx::FxHashMap;

use super::hash::{
    Hash, HashAlgo, HashError, HashFormat, base16_encode_into, base16_encode_into_bytes, hash_bytes,
};
use super::json::{check_structured_attrs_owned, document_of, members};
use super::path::{
    DRV_EXTENSION, IngestionMethod, StorePath, StorePathError, make_fixed_output_path,
    make_output_path, make_text_path_sorted, output_path_name, store_dir,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrvError(pub String);

impl fmt::Display for DrvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl error::Error for DrvError {}

impl From<StorePathError> for DrvError {
    fn from(e: StorePathError) -> DrvError {
        DrvError(e.0)
    }
}

impl From<HashError> for DrvError {
    fn from(e: HashError) -> DrvError {
        DrvError(e.0)
    }
}

/// Mirrors derivations.hh:DerivationOutput (Impure is not supported).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DerivationOutput {
    InputAddressed(StorePath),
    Fixed {
        method: IngestionMethod,
        hash: Hash,
    },
    Deferred,
    CaFloating {
        method: IngestionMethod,
        algo: HashAlgo,
    },
}

/// The env var that carries structured attrs (parsed-derivations.hh:StructuredAttrs::envVarName).
pub const STRUCTURED_ATTRS_ENV: &str = "__json";

/// Mirrors `derived-path-map.hh:DerivedPathMap<StringSet>::ChildNode`, the value of
/// `input_drvs`. `outputs` are the outputs of that `.drv` this derivation uses.
/// `children` names the outputs that are themselves `.drv`s, and what is used of
/// them: a dependency on the output of a dynamic derivation. It is empty for every
/// derivation that has none, and an empty one writes the traditional `Derive(` ATerm.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputNode {
    pub outputs: BTreeSet<String>,
    pub children: BTreeMap<String, InputNode>,
}

impl InputNode {
    pub fn of(outputs: BTreeSet<String>) -> InputNode {
        InputNode {
            outputs,
            children: BTreeMap::new(),
        }
    }

    fn is_dynamic(&self) -> bool {
        !self.children.is_empty()
    }

    /// Drops every branch that names no output. Returns false when nothing
    /// is left.
    fn prune(&mut self) -> bool {
        self.children.retain(|_, child| child.prune());
        !self.outputs.is_empty() || !self.children.is_empty()
    }
}

/// Mirrors derivations.hh:Derivation. `env` must be sorted by key, bytewise, without duplicates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Derivation {
    pub name: String,
    pub outputs: BTreeMap<String, DerivationOutput>,
    pub input_srcs: BTreeSet<StorePath>,
    pub input_drvs: BTreeMap<StorePath, InputNode>,
    pub platform: String,
    pub builder: String,
    pub args: Vec<Vec<u8>>,
    pub env: Vec<(String, Vec<u8>)>,
    pub structured_attrs: Option<String>,
}

/// Scheduling subset of Nix's `DerivationOptions`, extracted in one pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchedulingOptions {
    pub required_system_features: BTreeSet<String>,
    pub allow_substitutes: bool,
    pub prefer_local_build: bool,
}

fn json_string_set(value: serde_json::Value) -> BTreeSet<String> {
    let serde_json::Value::Array(items) = value else {
        return BTreeSet::new();
    };
    items
        .into_iter()
        .filter_map(|v| match v {
            serde_json::Value::String(s) => Some(s),
            _ => None,
        })
        .collect()
}

/// Streams a `__json` object with `serde_json`, skipping unrelated values via
/// `IgnoredAny` so no DOM is built. Duplicate keys follow last-key-wins.
fn parse_scheduling_json(doc: &str) -> Option<(bool, bool, BTreeSet<String>)> {
    enum Field {
        AllowSubstitutes,
        PreferLocalBuild,
        RequiredSystemFeatures,
        Other,
    }

    impl<'de> Deserialize<'de> for Field {
        fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            struct FieldVisitor;
            impl Visitor<'_> for FieldVisitor {
                type Value = Field;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a JSON object key")
                }
                fn visit_str<E>(self, v: &str) -> Result<Field, E> {
                    Ok(match v {
                        "allowSubstitutes" => Field::AllowSubstitutes,
                        "preferLocalBuild" => Field::PreferLocalBuild,
                        "requiredSystemFeatures" => Field::RequiredSystemFeatures,
                        _ => Field::Other,
                    })
                }
            }
            de.deserialize_identifier(FieldVisitor)
        }
    }

    struct SchedulingVisitor;

    impl<'de> Visitor<'de> for SchedulingVisitor {
        type Value = (bool, bool, BTreeSet<String>);

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut allow = true;
            let mut local = false;
            let mut features = BTreeSet::new();
            while let Some(key) = map.next_key::<Field>()? {
                match key {
                    Field::AllowSubstitutes => {
                        allow = map.next_value::<serde_json::Value>()?.as_bool() == Some(true);
                    }
                    Field::PreferLocalBuild => {
                        local = map.next_value::<serde_json::Value>()?.as_bool() == Some(true);
                    }
                    Field::RequiredSystemFeatures => {
                        features = json_string_set(map.next_value::<serde_json::Value>()?);
                    }
                    Field::Other => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok((allow, local, features))
        }
    }

    let mut de = serde_json::Deserializer::from_str(doc);
    let out = de.deserialize_map(SchedulingVisitor).ok()?;
    de.end().ok()?;
    Some(out)
}

/// Mirrors derivations.hh:DrvHash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrvHash {
    pub hashes: BTreeMap<String, Hash>,
    pub kind: DrvHashKind,
    /// Base16 of the hash when every output has the same one, as they do
    /// but for a multi-output fixed derivation: encoded once here instead of
    /// for every derivation that has this one as an input.
    pub hex: Option<String>,
}

impl DrvHash {
    pub fn new(hashes: BTreeMap<String, Hash>, kind: DrvHashKind) -> DrvHash {
        let mut all = hashes.values();
        let first = all.next();
        let hex = first.filter(|f| all.all(|h| h == *f)).map(|f| {
            let mut s = String::with_capacity(2 * f.bytes().len());
            f.write_string_with(&mut s, HashFormat::Base16, false);
            s
        });
        DrvHash { hashes, kind, hex }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrvHashKind {
    Regular,
    Deferred,
}

/// Memo of `hash_derivation_modulo` per .drv path (derivations.cc:drvHashes).
#[derive(Default)]
pub struct DrvHashCache(FxHashMap<StorePath, Arc<DrvHash>>);

impl DrvHashCache {
    pub fn new() -> DrvHashCache {
        DrvHashCache::default()
    }

    pub fn get(&self, p: &StorePath) -> Option<&Arc<DrvHash>> {
        self.0.get(p)
    }

    pub fn insert(&mut self, p: StorePath, h: Arc<DrvHash>) {
        self.0.insert(p, h);
    }

    pub fn contains_key(&self, p: &StorePath) -> bool {
        self.0.contains_key(p)
    }

    /// The entries of `inputs` that `self` holds, as a cache of their own:
    /// what hashing a derivation with those inputs reads.
    pub fn subset<'a>(&self, inputs: impl Iterator<Item = &'a StorePath>) -> DrvHashCache {
        let mut c = DrvHashCache::default();
        for p in inputs {
            if let Some(h) = self.0.get(p) {
                c.0.insert(p.clone(), Arc::clone(h));
            }
        }
        c
    }

    /// Moves the entries of `other` that `self` lacks into `self`.
    pub fn absorb(&mut self, other: DrvHashCache) {
        for (k, v) in other.0 {
            self.0.entry(k).or_insert(v);
        }
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&StorePath, &Arc<DrvHash>)> {
        self.0.iter()
    }
}

/// Reads a .drv that is not in the cache. Mirrors Store::readInvalidDerivation.
pub type DrvLoader<'a> = dyn FnMut(&StorePath) -> Result<Derivation, DrvError> + 'a;

trait PushStr {
    fn push_str(&mut self, s: &str);
}

impl PushStr for Vec<u8> {
    fn push_str(&mut self, s: &str) {
        self.extend_from_slice(s.as_bytes());
    }
}

/// Mirrors derivations.cc:printString: ATerm string with `\"`, `\\`, `\n`, `\r`, `\t` escapes.
fn print_string(out: &mut Vec<u8>, s: &[u8]) {
    out.push(b'"');
    escape_into(out, s);
    out.push(b'"');
}

fn escape_into(out: &mut Vec<u8>, s: &[u8]) {
    let mut done = 0;
    Escapes::Aterm.for_each(s, |i| {
        out.extend_from_slice(&s[done..i]);
        out.push_str(match s[i] {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            _ => "\\t",
        });
        done = i + 1;
    });
    out.extend_from_slice(&s[done..]);
}

/// Mirrors derivations.cc:printUnquotedString (no escaping; for store paths and names).
fn print_unquoted(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    out.push_str(s);
    out.push(b'"');
}

/// `print_unquoted` of `p.to_string()`, without the string.
fn print_store_path(out: &mut Vec<u8>, p: &StorePath) {
    // A Windows directory holds backslashes, which a string escapes; a
    // base name holds none of the escaped characters (`check_name`)
    out.push(b'"');
    escape_into(out, store_dir().as_bytes());
    out.push(b'/');
    out.extend_from_slice(p.base_name().as_bytes());
    out.push(b'"');
}

/// Mirrors content-address.cc:ContentAddress::printMethodAlgo quoted:
/// `"r:sha256"` or `"sha256"`.
fn print_method_algo(out: &mut Vec<u8>, method: IngestionMethod, algo: HashAlgo) {
    out.push(b'"');
    out.push_str(method.prefix());
    out.push_str(algo.name());
    out.push(b'"');
}

/// One ATerm buffer per thread, so the 20,000 unparses of a nixos closure
/// keep the capacity the first one grew to. It is taken out of the slot
/// while in use: `hash_derivation_modulo` recurses, and the inner call must
/// not see the buffer the outer one is filling.
fn with_aterm_buf<R>(f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    let mut s = swap_aterm_buf(Vec::new());
    s.clear();
    let r = f(&mut s);
    swap_aterm_buf(s);
    r
}

/// Puts `s` in this thread's slot and returns what was there.
#[inline(never)]
fn swap_aterm_buf(s: Vec<u8>) -> Vec<u8> {
    thread_local! {
        static BUF: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
    }
    BUF.replace(s)
}

fn print_list<'a>(out: &mut Vec<u8>, items: impl Iterator<Item = &'a [u8]>, quoted: bool) {
    out.push(b'[');
    for (i, s) in items.enumerate() {
        if i > 0 {
            out.push(b',');
        }
        if quoted {
            print_string(out, s);
        } else {
            out.push(b'"');
            out.extend_from_slice(s);
            out.push(b'"');
        }
    }
    out.push(b']');
}

impl DerivationOutput {
    /// Mirrors derivations.cc:DerivationOutput::CAFixed::path.
    pub fn fixed_path(
        &self,
        drv_name: &str,
        output_name: &str,
    ) -> Result<Option<StorePath>, DrvError> {
        match self {
            DerivationOutput::Fixed { method, hash } => Ok(Some(make_fixed_output_path(
                *method,
                hash,
                &output_path_name(drv_name, output_name),
                &BTreeSet::new(),
            )?)),
            _ => Ok(None),
        }
    }

    /// Mirrors derivations.cc:DerivationOutput::path: the statically known output path, if any.
    pub fn path(&self, drv_name: &str, output_name: &str) -> Result<Option<StorePath>, DrvError> {
        match self {
            DerivationOutput::InputAddressed(p) => Ok(Some(p.clone())),
            DerivationOutput::Fixed { .. } => self.fixed_path(drv_name, output_name),
            DerivationOutput::Deferred | DerivationOutput::CaFloating { .. } => Ok(None),
        }
    }
}

impl Derivation {
    /// Mirrors derivations.cc:Derivation::unparse without masking.
    pub fn unparse(&self) -> Result<Vec<u8>, DrvError> {
        self.unparse_with(false, None)
    }

    /// Mirrors derivations.cc:Derivation::unparse(store, maskOutputs, actualInputs).
    pub fn unparse_with(
        &self,
        mask_outputs: bool,
        actual_inputs: Option<&BTreeMap<String, InputNode>>,
    ) -> Result<Vec<u8>, DrvError> {
        let mut s = Vec::with_capacity(4096);
        self.unparse_into(&mut s, mask_outputs, actual_inputs)?;
        Ok(s)
    }

    /// The ATerm of this derivation, then `f` over it. The buffer is reused
    /// between calls, so a caller that only hashes or paths the ATerm and
    /// drops it allocates nothing.
    pub fn with_aterm<R>(&self, f: impl FnOnce(&[u8]) -> R) -> Result<R, DrvError> {
        with_aterm_buf(|s| {
            self.unparse_into(s, false, None)?;
            Ok(f(s))
        })
    }

    /// `with_aterm` from the tail that `finalize_with_inputs` kept in `inputs`.
    pub fn with_aterm_from<R>(
        &self,
        inputs: Option<&ModuloInputs>,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R, DrvError> {
        with_aterm_buf(|s| {
            self.unparse_from(s, false, None, inputs.and_then(|m| m.tail.as_ref()))?;
            Ok(f(s))
        })
    }

    /// `unparse_with` appended to a buffer the caller keeps.
    pub fn unparse_into(
        &self,
        s: &mut Vec<u8>,
        mask_outputs: bool,
        actual_inputs: Option<&BTreeMap<String, InputNode>>,
    ) -> Result<(), DrvError> {
        self.unparse_head(s, mask_outputs, actual_inputs)?;
        self.unparse_tail(s, mask_outputs, None)
    }

    fn unparse_from(
        &self,
        s: &mut Vec<u8>,
        mask_outputs: bool,
        actual_inputs: Option<&BTreeMap<String, InputNode>>,
        tail: Option<&AtermTail>,
    ) -> Result<(), DrvError> {
        let Some(tail) = tail else {
            return self.unparse_into(s, mask_outputs, actual_inputs);
        };
        self.unparse_head(s, mask_outputs, actual_inputs)?;
        let mut at = 0;
        for (off, k) in &tail.holes {
            s.extend_from_slice(&tail.bytes[at..*off]);
            if !mask_outputs {
                let v = if k == STRUCTURED_ATTRS_ENV {
                    self.structured_attrs.as_deref().map(str::as_bytes)
                } else {
                    self.env_get(k)
                };
                escape_into(s, v.unwrap_or_default());
            }
            at = *off;
        }
        s.extend_from_slice(&tail.bytes[at..]);
        Ok(())
    }

    fn aterm_tail(&self) -> Result<AtermTail, DrvError> {
        let mut tail = AtermTail {
            bytes: Vec::with_capacity(4096),
            holes: Vec::new(),
        };
        self.unparse_tail(&mut tail.bytes, true, Some(&mut tail.holes))?;
        Ok(tail)
    }

    fn unparse_head(
        &self,
        s: &mut Vec<u8>,
        mask_outputs: bool,
        actual_inputs: Option<&BTreeMap<String, InputNode>>,
    ) -> Result<(), DrvError> {
        // derivations.cc:hasDynamicDrvDep, over this derivation's own inputs and
        // never over `actual_inputs`, whose nodes the hash-modulo form flattens
        if self.input_drvs.values().any(InputNode::is_dynamic) {
            s.push_str("DrvWithVersion(\"xp-dyn-drv\",[");
        } else {
            s.push_str("Derive([");
        }
        for (i, (name, out)) in self.outputs.iter().enumerate() {
            if i > 0 {
                s.push(b',');
            }
            s.push(b'(');
            print_unquoted(s, name);
            match out {
                DerivationOutput::InputAddressed(p) => {
                    s.push(b',');
                    if mask_outputs {
                        s.push_str("\"\"");
                    } else {
                        print_store_path(s, p);
                    }
                    s.push_str(",\"\",\"\"");
                }
                DerivationOutput::Fixed { method, hash } => {
                    s.push(b',');
                    if mask_outputs {
                        s.push_str("\"\"");
                    } else {
                        print_store_path(s, &self.fixed_output_path(name)?);
                    }
                    s.push(b',');
                    print_method_algo(s, *method, hash.algo);
                    s.push(b',');
                    s.push(b'"');
                    base16_encode_into_bytes(s, hash.bytes());
                    s.push(b'"');
                }
                DerivationOutput::CaFloating { method, algo } => {
                    s.push_str(",\"\",");
                    print_method_algo(s, *method, *algo);
                    s.push_str(",\"\"");
                }
                DerivationOutput::Deferred => s.push_str(",\"\",\"\",\"\""),
            }
            s.push(b')');
        }
        s.push_str("],[");
        match actual_inputs {
            Some(inputs) => {
                for (i, (hash_hex, node)) in inputs.iter().enumerate() {
                    if i > 0 {
                        s.push(b',');
                    }
                    s.push(b'(');
                    print_unquoted(s, hash_hex);
                    unparse_node(s, node);
                    s.push(b')');
                }
            }
            None => {
                for (i, (drv_path, node)) in self.input_drvs.iter().enumerate() {
                    if i > 0 {
                        s.push(b',');
                    }
                    s.push(b'(');
                    print_store_path(s, drv_path);
                    unparse_node(s, node);
                    s.push(b')');
                }
            }
        }
        s.push_str("],");
        Ok(())
    }

    /// The ATerm from the input sources on. With `holes`, the env value of
    /// each output is masked and its byte offset recorded there.
    fn unparse_tail(
        &self,
        s: &mut Vec<u8>,
        mask_outputs: bool,
        mut holes: Option<&mut Vec<(usize, String)>>,
    ) -> Result<(), DrvError> {
        s.push(b'[');
        for (i, src) in self.input_srcs.iter().enumerate() {
            if i > 0 {
                s.push(b',');
            }
            print_store_path(s, src);
        }
        s.push_str("],");
        print_unquoted(s, &self.platform);
        s.push(b',');
        print_string(s, self.builder.as_bytes());
        s.push(b',');
        print_list(s, self.args.iter().map(Vec::as_slice), true);
        s.push_str(",[");
        let mut first = true;
        let mut emit = |s: &mut Vec<u8>, k: &str, v: &[u8]| {
            if first {
                first = false;
            } else {
                s.push(b',');
            }
            s.push(b'(');
            print_string(s, k.as_bytes());
            s.push(b',');
            let masked = mask_outputs && self.outputs.contains_key(k);
            if masked && let Some(h) = holes.as_deref_mut() {
                h.push((s.len() + 1, k.to_string()));
            }
            print_string(s, if masked { b"" } else { v });
            s.push(b')');
        };
        let mut pending_json = self.structured_attrs.as_deref();
        for (k, v) in &self.env {
            // parsed-derivations.cc:StructuredAttrs::checkKeyNotInUse
            if k == STRUCTURED_ATTRS_ENV {
                return Err(DrvError(format!(
                    "Cannot have an environment variable named '{STRUCTURED_ATTRS_ENV}'. This key is reserved for encoding structured attrs"
                )));
            }
            if let Some(json) = pending_json
                && k.as_str() > STRUCTURED_ATTRS_ENV
            {
                emit(s, STRUCTURED_ATTRS_ENV, json.as_bytes());
                pending_json = None;
            }
            emit(s, k, v);
        }
        if let Some(json) = pending_json {
            emit(s, STRUCTURED_ATTRS_ENV, json.as_bytes());
        }
        s.push_str("])");
        Ok(())
    }

    /// Mirrors derivations.cc:DerivationOutput::CAFixed::path for output `name`.
    pub fn fixed_output_path(&self, output_name: &str) -> Result<StorePath, DrvError> {
        match self.outputs.get(output_name) {
            Some(o) => o
                .fixed_path(&self.name, output_name)?
                .ok_or_else(|| DrvError(format!("output '{output_name}' is not fixed"))),
            None => Err(DrvError(format!("no output '{output_name}'"))),
        }
    }

    /// Mirrors derivations.cc:DerivationType::isFixed: every output is fixed.
    pub fn is_fixed(&self) -> bool {
        !self.outputs.is_empty()
            && self
                .outputs
                .values()
                .all(|o| matches!(o, DerivationOutput::Fixed { .. }))
    }

    /// Mirrors derivation/aterm.cc:parse, both the traditional `Derive(...)`
    /// form and `DrvWithVersion("xp-dyn-drv",...)`. Only the canonical form
    /// is read: the bytes are hashed, so a second spelling of a derivation
    /// would be another derivation.
    pub fn parse(s: &[u8], name: &str) -> Result<Derivation, DrvError> {
        let mut p = Parser { s, pos: 0 };
        let mut drv = Derivation {
            name: name.to_string(),
            ..Default::default()
        };
        let dynamic = if s.starts_with(b"DrvWithVersion(") {
            p.expect(b"DrvWithVersion(")?;
            let v = p.string()?;
            if v != "xp-dyn-drv" {
                return Err(DrvError(format!(
                    "derivation '{name}', ATerm format version '{v}' is not supported"
                )));
            }
            p.expect(b",")?;
            true
        } else {
            p.expect(b"Derive(")?;
            false
        };
        p.list(|p| {
            p.expect(b"(")?;
            let id = p.plain()?;
            p.expect(b",")?;
            let path = p.path_text()?;
            p.expect(b",")?;
            let hash_algo = p.string()?;
            p.expect(b",")?;
            let hash = p.string()?;
            let output = parse_output(name, &id, &path, &hash_algo, &hash)?;
            ascending(drv.outputs.keys().next_back(), &id, || {
                format!("output name '{id}'")
            })?;
            drv.outputs.insert(id, output);
            p.expect(b")")
        })?;
        p.expect(b",")?;
        let mut last = None;
        p.list(|p| {
            p.expect(b"(")?;
            let drv_path = p.store_path()?;
            if !drv_path.is_derivation() {
                return Err(DrvError(format!(
                    "store path '{}' is not a valid derivation path",
                    drv_path.base_name()
                )));
            }
            p.expect(b",")?;
            let mut node = p.input_node(dynamic)?;
            if node.outputs.is_empty() && node.children.is_empty() {
                return Err(DrvError(format!(
                    "inputDrvs entry for '{drv_path}' specifies no outputs"
                )));
            }
            ascending(last.as_ref(), &drv_path, || {
                format!("input derivation '{drv_path}'")
            })?;
            last = Some(drv_path.clone());
            // aterm.cc keeps the inputs as a set of the outputs they name
            // (`FullInputs::toSet`), so a branch that names none is not
            // there when Nix writes the derivation again
            if node.prune() {
                drv.input_drvs.insert(drv_path, node);
            }
            p.expect(b")")
        })?;
        p.expect(b",")?;
        p.list(|p| {
            let src = p.store_path()?;
            ascending(drv.input_srcs.iter().next_back(), &src, || {
                format!("store path '{src}'")
            })?;
            drv.input_srcs.insert(src);
            Ok(())
        })?;
        p.expect(b",")?;
        drv.platform = p.plain()?;
        p.expect(b",")?;
        drv.builder = p.string()?;
        p.expect(b",")?;
        p.list(|p| {
            drv.args.push(p.bytes()?);
            Ok(())
        })?;
        p.expect(b",")?;
        let mut last: Option<String> = None;
        p.list(|p| {
            p.expect(b"(")?;
            let k = p.string()?;
            p.expect(b",")?;
            let v = p.bytes()?;
            p.expect(b")")?;
            ascending(last.as_ref(), &k, || format!("environment variable '{k}'"))?;
            last = Some(k.clone());
            if k == STRUCTURED_ATTRS_ENV {
                drv.structured_attrs = Some(check_structured_attrs_owned(v)?);
            } else {
                drv.env.push((k, v));
            }
            Ok(())
        })?;
        p.expect(b")")?;
        if p.pos != s.len() {
            return Err(DrvError(format!(
                "expected end of file at offset {}",
                p.pos
            )));
        }
        Ok(drv)
    }

    /// Mirrors derivations.cc:BasicDerivation::nameFromPath: strips `.drv` from the path name.
    pub fn name_from_path(drv_path: &StorePath) -> Result<&str, DrvError> {
        drv_path
            .name()
            .strip_suffix(DRV_EXTENSION)
            .ok_or_else(|| DrvError(format!("'{drv_path}' is not a derivation path")))
    }

    #[cfg(any(test, feature = "testkit"))]
    /// The path of this derivation, for a caller with no ATerm at hand. Mirrors
    /// derivations.cc:computeStorePath. Only tests use it.
    pub fn drv_path(&self) -> Result<StorePath, DrvError> {
        self.with_aterm(|t| self.drv_path_for(t))?
    }

    /// `drv_path` for a caller that already holds `self.unparse()`, so the ATerm is built once.
    pub fn drv_path_for(&self, aterm: &[u8]) -> Result<StorePath, DrvError> {
        let mut references: Vec<&StorePath> = self
            .input_srcs
            .iter()
            .chain(self.input_drvs.keys())
            .collect();
        references.sort_unstable();
        references.dedup();
        let hash = hash_bytes(HashAlgo::Sha256, aterm);
        let mut name = String::with_capacity(self.name.len() + DRV_EXTENSION.len());
        name.push_str(&self.name);
        name.push_str(DRV_EXTENSION);
        Ok(make_text_path_sorted(
            &name,
            &hash,
            references.iter().copied(),
        )?)
    }

    /// Looks up `key` in the sorted env.
    pub fn env_get(&self, key: &str) -> Option<&[u8]> {
        self.env
            .binary_search_by(|(k, _)| k.as_str().cmp(key))
            .ok()
            .map(|i| self.env[i].1.as_slice())
    }

    /// `env_get` of a value that is UTF-8; `None` for one that is not.
    pub fn env_str(&self, key: &str) -> Option<&str> {
        self.env_get(key).and_then(|v| str::from_utf8(v).ok())
    }

    /// Extracts `requiredSystemFeatures` (including inferred `ca-derivations`),
    /// `allowSubstitutes`, and `preferLocalBuild` in one pass over `__json`.
    pub fn scheduling_options(&self) -> SchedulingOptions {
        let mut allow_substitutes = true;
        let mut prefer_local_build = false;
        let mut required_system_features = BTreeSet::new();
        if let Some(json) = &self.structured_attrs {
            if let Some(parsed) = parse_scheduling_json(document_of(json)) {
                (
                    allow_substitutes,
                    prefer_local_build,
                    required_system_features,
                ) = parsed;
            } else {
                // `serde_json` caps nesting at 128; fall back to the iterative
                // parser (which also returns empty on malformed JSON).
                for (key, value) in members(json.as_bytes(), |k| match k {
                    "allowSubstitutes" => Some("allowSubstitutes"),
                    "preferLocalBuild" => Some("preferLocalBuild"),
                    "requiredSystemFeatures" => Some("requiredSystemFeatures"),
                    _ => None,
                }) {
                    match key {
                        "allowSubstitutes" => allow_substitutes = value == "true",
                        "preferLocalBuild" => prefer_local_build = value == "true",
                        "requiredSystemFeatures" => {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&value) {
                                required_system_features = json_string_set(v);
                            }
                        }
                        _ => {}
                    }
                }
            }
        } else {
            allow_substitutes = self.allow_substitutes();
            prefer_local_build = self.env_get("preferLocalBuild").is_some_and(|v| v == b"1");
            required_system_features = self.declared_system_features();
        }
        if !self.has_known_output_paths() {
            required_system_features.insert("ca-derivations".into());
        }
        SchedulingOptions {
            required_system_features,
            allow_substitutes,
            prefer_local_build,
        }
    }

    pub fn allow_substitutes(&self) -> bool {
        let Some(json) = &self.structured_attrs else {
            return self.env_get("allowSubstitutes").is_none_or(|v| v == b"1");
        };
        members(json.as_bytes(), |key| {
            (key == "allowSubstitutes").then_some("allowSubstitutes")
        })
        .first()
        .is_none_or(|(_, value)| value == "true")
    }

    /// The features requested by the derivation itself, before output-type inference.
    pub fn declared_system_features(&self) -> BTreeSet<String> {
        let Some(json) = &self.structured_attrs else {
            return self
                .env_str("requiredSystemFeatures")
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_owned)
                .collect();
        };
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(document_of(json))
            && let Some(features) = v.get("requiredSystemFeatures").and_then(|v| v.as_array())
        {
            features
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        } else {
            BTreeSet::new()
        }
    }

    /// Whether every output has a path before the build
    /// (derivations.cc:DerivationType::hasKnownOutputPaths).
    pub fn has_known_output_paths(&self) -> bool {
        self.outputs.values().all(|o| {
            matches!(
                o,
                DerivationOutput::InputAddressed(_) | DerivationOutput::Fixed { .. }
            )
        })
    }

    /// derivation-options.cc:getRequiredSystemFeatures: what a machine must
    /// offer to build this.
    pub fn required_system_features(&self) -> BTreeSet<String> {
        let mut set = self.declared_system_features();
        if !self.has_known_output_paths() {
            set.insert("ca-derivations".into());
        }
        set
    }

    /// Inserts or replaces `key` in the sorted env.
    pub fn env_set(&mut self, key: &str, value: Vec<u8>) {
        match self.env.binary_search_by(|(k, _)| k.as_str().cmp(key)) {
            Ok(i) => self.env[i].1 = value,
            Err(i) => self.env.insert(i, (key.to_string(), value)),
        }
    }

    /// Removes `key` from the sorted env, if present.
    pub fn env_remove(&mut self, key: &str) {
        if let Ok(i) = self.env.binary_search_by(|(k, _)| k.as_str().cmp(key)) {
            self.env.remove(i);
        }
    }
}

/// aterm.cc:checkMonotonic: the items of a list are in ascending order and
/// none comes twice.
fn ascending<T: Ord>(
    last: Option<&T>,
    key: &T,
    describe: impl FnOnce() -> String,
) -> Result<(), DrvError> {
    match last.map(|last| last.cmp(key)) {
        None | Some(Ordering::Less) => Ok(()),
        Some(Ordering::Equal) => Err(DrvError(format!("duplicate {}", describe()))),
        Some(Ordering::Greater) => Err(DrvError(format!(
            "{} does not appear in a sorted order",
            describe()
        ))),
    }
}

/// Mirrors aterm.cc:parseOutput.
fn parse_output(
    drv_name: &str,
    output_name: &str,
    path: &str,
    hash_algo: &str,
    hash: &str,
) -> Result<DerivationOutput, DrvError> {
    if hash_algo.is_empty() {
        if !hash.is_empty() {
            return Err(DrvError("hash specified without hash algorithm".into()));
        }
        if path.is_empty() {
            return Ok(DerivationOutput::Deferred);
        }
        return Ok(DerivationOutput::InputAddressed(StorePath::parse(path)?));
    }
    let (method, algo_name) = if let Some(rest) = hash_algo.strip_prefix("r:") {
        (IngestionMethod::Recursive, rest)
    } else if let Some(rest) = hash_algo.strip_prefix("text:") {
        (IngestionMethod::Text, rest)
    } else if hash_algo.starts_with("git:") {
        return Err(DrvError(format!(
            "unsupported output hash method '{hash_algo}'"
        )));
    } else {
        (IngestionMethod::Flat, hash_algo)
    };
    let algo = HashAlgo::parse(algo_name)
        .ok_or_else(|| DrvError(format!("unknown hash algorithm '{algo_name}'")))?;
    if hash == "impure" {
        return Err(DrvError("impure derivations are not supported".into()));
    }
    if hash.is_empty() {
        if !path.is_empty() {
            return Err(DrvError(
                "content-addressing derivation output should not specify output path".into(),
            ));
        }
        return Ok(DerivationOutput::CaFloating { method, algo });
    }
    let stated = StorePath::parse(path)?;
    let hash = Hash::parse_non_sri_unprefixed(hash, algo)?;
    let output = DerivationOutput::Fixed { method, hash };
    // the path is a function of the content address; another one would be a
    // second spelling of the same derivation
    if output.fixed_path(drv_name, output_name)?.as_ref() != Some(&stated) {
        return Err(DrvError(format!(
            "derivation output '{output_name}' has path '{path}', which does not match its content address"
        )));
    }
    Ok(output)
}

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn expect(&mut self, lit: &[u8]) -> Result<(), DrvError> {
        if self.s[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(DrvError(format!(
                "expected string '{}' at offset {}",
                String::from_utf8_lossy(lit),
                self.pos
            )))
        }
    }

    /// Mirrors aterm.cc:parseList: `[`, the items with one `,` between
    /// two, and `]`.
    fn list(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<(), DrvError>,
    ) -> Result<(), DrvError> {
        self.expect(b"[")?;
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            item(self)?;
            let c = self.peek();
            self.pos += 1;
            match c {
                Some(b']') => return Ok(()),
                Some(b',') => {}
                _ => return Err(DrvError("invalid list".into())),
            }
        }
    }

    fn string(&mut self) -> Result<String, DrvError> {
        String::from_utf8(self.bytes()?)
            .map_err(|_| DrvError("non-UTF-8 string in derivation".into()))
    }

    /// Mirrors aterm.cc:parseString: a field with any content. The five
    /// characters that have an escape are written escaped, and there is no
    /// other escape.
    fn bytes(&mut self) -> Result<Vec<u8>, DrvError> {
        self.expect(b"\"")?;
        let rest = &self.s[self.pos..];
        let mut out: Option<Vec<u8>> = None;
        let mut run = 0;
        let mut i = 0;
        while let Some(&c) = rest.get(i) {
            match c {
                b'"' => {
                    self.pos += i + 1;
                    return Ok(match out {
                        None => rest[..i].to_vec(),
                        Some(mut buf) => {
                            buf.extend_from_slice(&rest[run..i]);
                            buf
                        }
                    });
                }
                b'\\' => {
                    let e = *rest
                        .get(i + 1)
                        .ok_or_else(|| DrvError("unterminated string in derivation".into()))?;
                    let decoded = match e {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'\\' | b'"' => e,
                        e => {
                            return Err(DrvError(format!("unknown escape '\\{}'", e as char)));
                        }
                    };
                    let buf = out.get_or_insert_with(|| Vec::with_capacity(i + 16));
                    buf.extend_from_slice(&rest[run..i]);
                    buf.push(decoded);
                    i += 2;
                    run = i;
                }
                b'\n' | b'\r' | b'\t' => {
                    return Err(DrvError("invalid character in string".into()));
                }
                _ => i += 1,
            }
        }
        Err(DrvError("unterminated string in derivation".into()))
    }

    /// Mirrors aterm.cc:parseUnquotedString: a field from a restricted
    /// alphabet (an output name, the platform, a store path), which has no
    /// escape.
    fn plain(&mut self) -> Result<String, DrvError> {
        self.expect(b"\"")?;
        let rest = &self.s[self.pos..];
        let end = rest
            .iter()
            .position(|c| *c == b'"')
            .ok_or_else(|| DrvError("unterminated string in derivation".into()))?;
        let content = &rest[..end];
        self.pos += end + 1;
        if content.contains(&b'\\') {
            return Err(DrvError(
                "unexpected escape sequence in unquoted string".into(),
            ));
        }
        String::from_utf8(content.to_vec())
            .map_err(|_| DrvError("non-UTF-8 string in derivation".into()))
    }

    /// Mirrors aterm.cc:parseStorePath.
    fn store_path(&mut self) -> Result<StorePath, DrvError> {
        Ok(StorePath::parse(&self.path_text()?)?)
    }

    /// Mirrors aterm.cc:parseStorePathString: a store path has no escape,
    /// unless the store directory is a Windows one, which `print_store_path`
    /// writes with its backslashes escaped.
    fn path_text(&mut self) -> Result<String, DrvError> {
        match store_dir().contains('\\') {
            true => self.string(),
            false => self.plain(),
        }
    }

    /// Mirrors aterm.cc:parseStrings.
    fn string_list(&mut self) -> Result<BTreeSet<String>, DrvError> {
        let mut res = BTreeSet::new();
        self.list(|p| {
            let item = p.plain()?;
            ascending(res.iter().next_back(), &item, || {
                format!("set item '{item}'")
            })?;
            res.insert(item);
            Ok(())
        })?;
        Ok(res)
    }

    /// Mirrors aterm.cc:parseDerivedPathMapNode. An `xp-dyn-drv` derivation
    /// may still write the flat form for an input that has no dynamic output.
    fn input_node(&mut self, dynamic: bool) -> Result<InputNode, DrvError> {
        if !dynamic || self.peek() == Some(b'[') {
            return Ok(InputNode::of(self.string_list()?));
        }
        if self.peek() != Some(b'(') {
            return Err(DrvError("invalid inputDrvs entry in derivation".into()));
        }
        self.expect(b"(")?;
        let outputs = self.string_list()?;
        self.expect(b",")?;
        let mut children = BTreeMap::new();
        self.list(|p| {
            p.expect(b"(")?;
            let name = p.string()?;
            p.expect(b",")?;
            let child = p.input_node(dynamic)?;
            ascending(children.keys().next_back(), &name, || {
                format!("output name '{name}'")
            })?;
            children.insert(name, child);
            p.expect(b")")
        })?;
        self.expect(b")")?;
        Ok(InputNode { outputs, children })
    }
}

/// Mirrors derivations.cc:unparseDerivedPathMapNode, including the comma it writes.
fn unparse_node(s: &mut Vec<u8>, node: &InputNode) {
    s.push(b',');
    if node.children.is_empty() {
        print_list(s, node.outputs.iter().map(String::as_bytes), false);
        return;
    }
    s.push(b'(');
    print_list(s, node.outputs.iter().map(String::as_bytes), false);
    s.push_str(",[");
    for (i, (name, child)) in node.children.iter().enumerate() {
        if i > 0 {
            s.push(b',');
        }
        s.push(b'(');
        print_unquoted(s, name);
        unparse_node(s, child);
        s.push(b')');
    }
    s.push_str("])");
}

/// Mirrors derivations.cc:hashDerivationModulo. `loader` reads .drv files that are not cached.
pub fn hash_derivation_modulo(
    drv: &Derivation,
    mask_outputs: bool,
    cache: &mut DrvHashCache,
    loader: &mut DrvLoader<'_>,
) -> Result<Arc<DrvHash>, DrvError> {
    if drv.is_fixed() {
        let mut hashes = BTreeMap::new();
        let mut payload = String::with_capacity(256);
        for (name, out) in &drv.outputs {
            let DerivationOutput::Fixed { method, hash } = out else {
                unreachable!()
            };
            payload.clear();
            payload.push_str("fixed:out:");
            payload.push_str(method.prefix());
            payload.push_str(hash.algo.name());
            payload.push(':');
            base16_encode_into(&mut payload, hash.bytes());
            payload.push(':');
            payload.push_str(store_dir());
            payload.push('/');
            payload.push_str(drv.fixed_output_path(name)?.base_name());
            hashes.insert(
                name.clone(),
                hash_bytes(HashAlgo::Sha256, payload.as_bytes()),
            );
        }
        return Ok(Arc::new(DrvHash::new(hashes, DrvHashKind::Regular)));
    }

    let inputs = modulo_inputs(drv, cache, loader)?;
    hash_derivation_modulo_with(drv, mask_outputs, &inputs)
}

/// The part of `hash_derivation_modulo` that only depends on the inputs, so
/// the masked and the plain hash can share it.
pub struct ModuloInputs {
    inputs2: BTreeMap<String, InputNode>,
    kind: DrvHashKind,
    tail: Option<AtermTail>,
}

/// The end of the ATerm, escaped once for the three unparses of a new
/// derivation. The env values of the outputs are left out at `holes`: the
/// masked unparse blanks them and `finalize_with_inputs` then sets them.
pub struct AtermTail {
    bytes: Vec<u8>,
    holes: Vec<(usize, String)>,
}

pub fn modulo_inputs(
    drv: &Derivation,
    cache: &mut DrvHashCache,
    loader: &mut DrvLoader<'_>,
) -> Result<ModuloInputs, DrvError> {
    let mut kind = if drv
        .outputs
        .values()
        .any(|o| matches!(o, DerivationOutput::CaFloating { .. }))
    {
        DrvHashKind::Deferred
    } else {
        DrvHashKind::Regular
    };

    // nix drops `children` here: only the direct output names of each input go
    // through the modulo hash, so the nodes of `inputs2` are always flat
    let mut inputs2: BTreeMap<String, InputNode> = BTreeMap::new();
    let mut buf = String::with_capacity(128);
    for (drv_path, node) in &drv.input_drvs {
        let res = path_derivation_modulo(drv_path, cache, loader)?;
        // masked.cc:fullyMaskDerivation: nobody knows a dynamic derivation
        // before its producer is built, also when the producer has a path
        if res.kind == DrvHashKind::Deferred || node.is_dynamic() {
            kind = DrvHashKind::Deferred;
        }
        for output in &node.outputs {
            let h = res.hashes.get(output).ok_or_else(|| {
                DrvError(format!(
                    "no hash for output '{output}' of derivation '{}'",
                    drv.name
                ))
            })?;
            let hex = match &res.hex {
                Some(x) => x.as_str(),
                None => {
                    buf.clear();
                    h.write_string_with(&mut buf, HashFormat::Base16, false);
                    buf.as_str()
                }
            };
            // the same modulo hash covers every output of one input
            match inputs2.get_mut(hex) {
                Some(v) => v.outputs.insert(output.clone()),
                None => inputs2
                    .entry(hex.to_string())
                    .or_default()
                    .outputs
                    .insert(output.clone()),
            };
        }
    }

    Ok(ModuloInputs {
        inputs2,
        kind,
        tail: None,
    })
}

pub fn hash_derivation_modulo_with(
    drv: &Derivation,
    mask_outputs: bool,
    inputs: &ModuloInputs,
) -> Result<Arc<DrvHash>, DrvError> {
    let hash = modulo_hash(drv, mask_outputs, inputs)?;
    let hashes = drv.outputs.keys().map(|k| (k.clone(), hash)).collect();
    Ok(Arc::new(DrvHash::new(hashes, inputs.kind)))
}

fn modulo_hash(
    drv: &Derivation,
    mask_outputs: bool,
    inputs: &ModuloInputs,
) -> Result<Hash, DrvError> {
    with_aterm_buf(|s| {
        drv.unparse_from(s, mask_outputs, Some(&inputs.inputs2), inputs.tail.as_ref())?;
        Ok(hash_bytes(HashAlgo::Sha256, s))
    })
}

/// Mirrors derivations.cc:pathDerivationModulo (memoized by .drv path).
pub fn path_derivation_modulo(
    drv_path: &StorePath,
    cache: &mut DrvHashCache,
    loader: &mut DrvLoader<'_>,
) -> Result<Arc<DrvHash>, DrvError> {
    if let Some(h) = cache.get(drv_path) {
        return Ok(Arc::clone(h));
    }
    let drv = loader(drv_path)?;
    let h = hash_derivation_modulo(&drv, false, cache, loader)?;
    cache.insert(drv_path.clone(), Arc::clone(&h));
    Ok(h)
}

/// Reads and parses `/nix/store/<hash>-<name>.drv`. Mirrors Store::readInvalidDerivation for a
/// local store; the default `DrvLoader`.
pub fn load_derivation_from_store(drv_path: &StorePath) -> Result<Derivation, DrvError> {
    let name = Derivation::name_from_path(drv_path)?;
    let text = fs::read(drv_path.on_disk())
        .map_err(|e| DrvError(format!("cannot read derivation '{drv_path}': {e}")))?;
    Derivation::parse(&text, name)
}

/// Mirrors derivations.cc:Derivation::fillInOutputPaths as used by primops.cc:derivationStrict:
/// Deferred outputs become input-addressed paths from the masked hash modulo, and the env
/// entries named after the outputs are set to the paths (fixed outputs included).
pub fn finalize_input_addressed_outputs(
    drv: &mut Derivation,
    cache: &mut DrvHashCache,
    loader: &mut DrvLoader<'_>,
) -> Result<(), DrvError> {
    finalize_with_inputs(drv, cache, loader).map(|_| ())
}

/// `finalize_input_addressed_outputs`, returning the `ModuloInputs` it computed.
pub fn finalize_with_inputs(
    drv: &mut Derivation,
    cache: &mut DrvHashCache,
    loader: &mut DrvLoader<'_>,
) -> Result<Option<ModuloInputs>, DrvError> {
    let mut masked = None;
    let keys = drv.env.len();
    let names: Vec<String> = drv.outputs.keys().cloned().collect();
    for name in names {
        let out = drv.outputs[&name].clone();
        let actual = match out {
            DerivationOutput::Fixed { .. } => drv.fixed_output_path(&name)?,
            DerivationOutput::InputAddressed(_) | DerivationOutput::Deferred => {
                let (inputs, h) = match &masked {
                    Some(pair) => pair,
                    None => {
                        let mut inputs = modulo_inputs(drv, cache, loader)?;
                        inputs.tail = Some(drv.aterm_tail()?);
                        let h = modulo_hash(drv, true, &inputs)?;
                        masked.insert((inputs, h))
                    }
                };
                match inputs.kind {
                    DrvHashKind::Deferred => {
                        if let DerivationOutput::InputAddressed(p) = out {
                            return Err(DrvError(format!(
                                "derivation has incorrect output '{p}', should be deferred"
                            )));
                        }
                        continue;
                    }
                    DrvHashKind::Regular => {
                        let path = make_output_path(&name, h, &drv.name)?;
                        if let DerivationOutput::InputAddressed(p) = &out
                            && *p != path
                        {
                            return Err(DrvError(format!(
                                "derivation has incorrect output '{p}', should be '{path}'"
                            )));
                        }
                        drv.outputs
                            .insert(name.clone(), DerivationOutput::InputAddressed(path.clone()));
                        path
                    }
                }
            }
            DerivationOutput::CaFloating { .. } => continue,
        };
        let actual = actual.to_full_string();
        match drv.env_get(&name) {
            None | Some(b"") => drv.env_set(&name, actual.into_bytes()),
            Some(v) if v != actual.as_bytes() => {
                return Err(DrvError(format!(
                    "derivation has incorrect environment variable '{name}', should be '{actual}' but is actually '{}'",
                    String::from_utf8_lossy(v)
                )));
            }
            Some(_) => {}
        }
    }
    let mut modulo = masked.map(|(inputs, _)| inputs);
    // the tail has no hole for an env key added above
    if drv.env.len() != keys
        && let Some(m) = &mut modulo
    {
        m.tail = None;
    }
    Ok(modulo)
}

#[cfg(any(test, feature = "testkit"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;
    use std::io::Read;
    use std::path::Path;
    use std::sync::OnceLock;

    /// Copies of /nix/store/*.drv produced by Nix 2.36.0, by base name. Compressed, because
    /// nixpkgs cannot fetch a source tree that contains store paths of its own stdenv.
    pub(crate) fn fixture_files() -> &'static BTreeMap<String, Vec<u8>> {
        static FILES: OnceLock<BTreeMap<String, Vec<u8>>> = OnceLock::new();
        FILES.get_or_init(|| {
            let path =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/drv.tar.zst");
            let mut archive =
                tar::Archive::new(zstd::Decoder::new(fs::File::open(path).unwrap()).unwrap());
            let mut files = BTreeMap::new();
            for entry in archive.entries().unwrap() {
                let mut entry = entry.unwrap();
                let name = entry.path().unwrap().to_str().unwrap().to_owned();
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                files.insert(name, bytes);
            }
            files
        })
    }

    pub fn fixture_file(name: &str) -> &'static [u8] {
        fixture_files()
            .get(name)
            .unwrap_or_else(|| panic!("no fixture {name}"))
    }

    /// The file name is the store path, so `drv_path()` is checked against it.
    fn fixtures() -> Vec<(StorePath, Vec<u8>)> {
        let v: Vec<(StorePath, Vec<u8>)> = fixture_files()
            .iter()
            .map(|(base, bytes)| (StorePath::from_base_name(base).unwrap(), bytes.clone()))
            .collect();
        assert!(
            v.len() >= 30,
            "expected at least 30 fixtures, got {}",
            v.len()
        );
        v
    }

    fn fixture_loader(drv_path: &StorePath) -> Result<Derivation, DrvError> {
        if let Some(text) = fixture_files().get(drv_path.base_name()) {
            return Derivation::parse(text, Derivation::name_from_path(drv_path)?);
        }
        load_derivation_from_store(drv_path)
    }

    #[test]
    fn fixtures_roundtrip_byte_exact() {
        let mut fixed = 0;
        let mut multi = 0;
        let mut json = 0;
        for (path, text) in fixtures() {
            let drv = Derivation::parse(&text, Derivation::name_from_path(&path).unwrap()).unwrap();
            assert_eq!(drv.unparse().unwrap(), text, "unparse mismatch for {path}");
            fixed += usize::from(drv.is_fixed());
            multi += usize::from(drv.outputs.len() > 1);
            json += usize::from(drv.structured_attrs.is_some());
        }
        assert!(fixed >= 8, "fixed-output fixtures: {fixed}");
        assert!(multi >= 10, "multi-output fixtures: {multi}");
        assert!(json >= 3, "structured-attrs fixtures: {json}");
    }

    #[test]
    fn fixtures_drv_path_matches_store_path() {
        for (path, text) in fixtures() {
            let drv = Derivation::parse(&text, Derivation::name_from_path(&path).unwrap()).unwrap();
            assert_eq!(
                drv.drv_path().unwrap(),
                path,
                "drv_path mismatch for {path}"
            );
        }
    }

    /// The whole input closure of `drv` is among the fixtures.
    fn closure_in_fixtures(drv: &Derivation) -> bool {
        drv.input_drvs.keys().all(|p| {
            let Some(text) = fixture_files().get(p.base_name()) else {
                return false;
            };
            Derivation::name_from_path(p)
                .and_then(|n| Derivation::parse(text, n))
                .is_ok_and(|d| closure_in_fixtures(&d))
        })
    }

    /// Resets every input-addressed output to Deferred with an empty env value, as
    /// primops.cc:derivationStrict does, then checks that finalize reproduces the original.
    /// Fixtures whose input .drv closure `present` rejects are skipped.
    fn recompute_fixtures(present: impl Fn(&Derivation) -> bool) -> usize {
        let mut cache = DrvHashCache::new();
        let mut loader = fixture_loader;
        let mut checked = 0;
        for (path, text) in fixtures() {
            let original =
                Derivation::parse(&text, Derivation::name_from_path(&path).unwrap()).unwrap();
            if !present(&original) {
                continue;
            }
            let mut drv = original.clone();
            for (name, out) in drv.outputs.iter_mut() {
                if matches!(out, DerivationOutput::InputAddressed(_)) {
                    *out = DerivationOutput::Deferred;
                    drv.env
                        .iter_mut()
                        .find(|(k, _)| k == name)
                        .unwrap()
                        .1
                        .clear();
                }
            }
            finalize_input_addressed_outputs(&mut drv, &mut cache, &mut loader).unwrap();
            assert_eq!(drv, original, "output paths differ for {path}");
            checked += 1;
        }
        checked
    }

    #[test]
    fn fixtures_output_paths_recompute() {
        let n = recompute_fixtures(closure_in_fixtures);
        assert!(n >= 7, "recomputed only {n} derivations");
    }

    /// The nixpkgs fixtures have closures of hundreds of .drv files, too many to vendor.
    #[test]
    #[ignore = "needs the input .drv closures in /nix/store"]
    fn fixtures_output_paths_recompute_from_store() {
        let n = recompute_fixtures(|drv| {
            drv.input_drvs.keys().all(|p| {
                Path::new(&p.to_string()).exists() || fixture_files().contains_key(p.base_name())
            })
        });
        assert!(n >= 20, "recomputed only {n} derivations");
    }

    /// derivations.cc:unparseDerivedPathMapNode and parseDerivedPathMapNode. An
    /// input with children puts the whole derivation in the versioned form, and
    /// one without keeps the flat node even there.
    #[test]
    fn a_dynamic_input_writes_the_versioned_aterm_and_parses_back() {
        let dep = StorePath::parse("/nix/store/00000000000000000000000000000000-dep.drv").unwrap();
        let plain =
            StorePath::parse("/nix/store/11111111111111111111111111111111-plain.drv").unwrap();
        let mut drv = simple("dyn", &["out"]);
        drv.input_drvs
            .insert(plain, InputNode::of(BTreeSet::from(["out".to_string()])));
        drv.input_drvs.insert(
            dep,
            InputNode {
                outputs: BTreeSet::from(["out".to_string()]),
                children: BTreeMap::from([(
                    "out".to_string(),
                    InputNode {
                        outputs: BTreeSet::from(["out".to_string()]),
                        children: BTreeMap::from([(
                            "out".to_string(),
                            InputNode::of(BTreeSet::from(["out".to_string()])),
                        )]),
                    },
                )]),
            },
        );
        let aterm = String::from_utf8(drv.unparse().unwrap()).unwrap();
        assert!(
            aterm.starts_with("DrvWithVersion(\"xp-dyn-drv\",["),
            "{aterm}"
        );
        assert!(
            aterm.contains(
                "(\"/nix/store/00000000000000000000000000000000-dep.drv\",\
                 ([\"out\"],[(\"out\",([\"out\"],[(\"out\",[\"out\"])]))]))"
            ),
            "{aterm}"
        );
        assert!(
            aterm.contains("(\"/nix/store/11111111111111111111111111111111-plain.drv\",[\"out\"])"),
            "{aterm}"
        );
        assert_eq!(Derivation::parse(aterm.as_bytes(), "dyn").unwrap(), drv);

        // without children the traditional form comes back
        drv.input_drvs.retain(|p, _| p.name() == "plain.drv");
        let flat = String::from_utf8(drv.unparse().unwrap()).unwrap();
        assert!(flat.starts_with("Derive(["), "{flat}");
        assert_eq!(Derivation::parse(flat.as_bytes(), "dyn").unwrap(), drv);
    }

    fn simple(name: &str, outputs: &[&str]) -> Derivation {
        let mut drv = Derivation {
            name: name.into(),
            platform: "x86_64-linux".into(),
            builder: "/bin/sh".into(),
            ..Default::default()
        };
        for o in outputs {
            drv.outputs
                .insert(o.to_string(), DerivationOutput::Deferred);
            drv.env_set(o, Vec::new());
        }
        drv.env_set("builder", "/bin/sh".into());
        drv.env_set("name", name.into());
        drv.env_set("system", "x86_64-linux".into());
        drv
    }

    // nix-instantiate drvs.nix -A ia, with
    //   ia = builtins.derivation { name = "ia"; system = "x86_64-linux"; builder = "/bin/sh";
    //     args = ["-c" "x\"y\\z\n"]; outputs = ["out" "dev"]; FOO = "b\tar"; };
    #[test]
    fn input_addressed_multi_output_from_scratch() {
        let mut drv = simple("ia", &["out", "dev"]);
        drv.args = vec!["-c".into(), "x\"y\\z\n".into()];
        drv.env_set("FOO", "b\tar".into());
        drv.env_set("outputs", "out dev".into());
        let mut cache = DrvHashCache::new();
        finalize_input_addressed_outputs(&mut drv, &mut cache, &mut |p| {
            Err(DrvError(format!("unexpected load of {p}")))
        })
        .unwrap();
        assert_eq!(
            drv.drv_path().unwrap().to_string(),
            "/nix/store/73as87hfqgllqymcyhn1bi8iman2wwqx-ia.drv"
        );
        assert_eq!(
            drv.outputs["out"],
            DerivationOutput::InputAddressed(
                StorePath::parse("/nix/store/0rzxv3xkkgply9jd76fdiwfm6k1gyj6p-ia").unwrap()
            )
        );
        assert_eq!(
            drv.outputs["dev"],
            DerivationOutput::InputAddressed(
                StorePath::parse("/nix/store/nx6zsacidiymqhs3yji2j0i0srcnnvkc-ia-dev").unwrap()
            )
        );
        assert_eq!(
            drv.env_str("dev"),
            Some("/nix/store/nx6zsacidiymqhs3yji2j0i0srcnnvkc-ia-dev")
        );
        let expected = fixture_file("73as87hfqgllqymcyhn1bi8iman2wwqx-ia.drv");
        assert_eq!(drv.unparse().unwrap(), expected);
    }

    // nix-instantiate drvs.nix -A fr, with
    //   fr = builtins.derivation { name = "fr"; system = "x86_64-linux"; builder = "/bin/sh";
    //     outputHash = "ba78...15ad"; outputHashAlgo = "sha256"; outputHashMode = "recursive"; };
    #[test]
    fn fixed_output_from_scratch() {
        let hex = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let mut drv = simple("fr", &[]);
        drv.outputs.insert(
            "out".into(),
            DerivationOutput::Fixed {
                method: IngestionMethod::Recursive,
                hash: Hash::parse_any(hex, Some(HashAlgo::Sha256)).unwrap(),
            },
        );
        drv.env_set("outputHash", hex.into());
        drv.env_set("outputHashAlgo", "sha256".into());
        drv.env_set("outputHashMode", "recursive".into());
        let mut cache = DrvHashCache::new();
        finalize_input_addressed_outputs(&mut drv, &mut cache, &mut |p| {
            Err(DrvError(format!("unexpected load of {p}")))
        })
        .unwrap();
        assert_eq!(
            drv.env_str("out"),
            Some("/nix/store/s05rl80bpix1186wb5f471k7fxwwp7lf-fr")
        );
        assert_eq!(
            drv.drv_path().unwrap().to_string(),
            "/nix/store/sqjiq38d04j09g4dws6a9d644618zf21-fr.drv"
        );
        let expected = fixture_file("sqjiq38d04j09g4dws6a9d644618zf21-fr.drv");
        assert_eq!(drv.unparse().unwrap(), expected);
    }

    /// The producer is fixed-output, so it has a path and a regular hash.
    #[test]
    fn a_dynamic_input_defers_the_outputs_whatever_its_producer() {
        let hex = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let mut producer = simple("made.drv", &[]);
        producer.outputs.insert(
            "out".into(),
            DerivationOutput::Fixed {
                method: IngestionMethod::Recursive,
                hash: Hash::parse_any(hex, Some(HashAlgo::Sha256)).unwrap(),
            },
        );
        let path =
            StorePath::parse("/nix/store/00000000000000000000000000000000-made.drv.drv").unwrap();
        let made = InputNode::of(BTreeSet::from(["out".to_string()]));
        let mut drv = simple("reader", &["out"]);
        drv.input_drvs.insert(
            path,
            InputNode {
                outputs: BTreeSet::new(),
                children: BTreeMap::from([("out".to_string(), made)]),
            },
        );
        let mut cache = DrvHashCache::new();
        finalize_input_addressed_outputs(&mut drv, &mut cache, &mut |_| Ok(producer.clone()))
            .unwrap();
        assert_eq!(drv.outputs["out"], DerivationOutput::Deferred);
    }

    // nix-instantiate drvs.nix -A dep2, with
    //   dep = builtins.derivation { name = "dep"; system = "x86_64-linux"; builder = "/bin/sh";
    //     f = fx; src = builtins.toFile "a" "x"; };
    //   dep2 = builtins.derivation { name = "dep2"; system = "x86_64-linux"; builder = "/bin/sh";
    //     d = ia.dev; e = "${dep}"; };
    // This exercises the fixed-output special case (fx) and the recursion through the cache.
    #[test]
    fn input_drvs_hash_modulo_from_scratch() {
        let ia = StorePath::parse("/nix/store/73as87hfqgllqymcyhn1bi8iman2wwqx-ia.drv").unwrap();
        let dep = StorePath::parse("/nix/store/wgj4nv00ip0zkjhgs6bq3f6yrfikw0m5-dep.drv").unwrap();
        let mut drv = simple("dep2", &["out"]);
        drv.env_set(
            "d",
            "/nix/store/nx6zsacidiymqhs3yji2j0i0srcnnvkc-ia-dev".into(),
        );
        drv.env_set(
            "e",
            "/nix/store/pzjq1hdf1x9qs1dxcqiba82dyl1274aa-dep".into(),
        );
        drv.input_drvs
            .insert(ia, InputNode::of(["dev".to_string()].into_iter().collect()));
        drv.input_drvs.insert(
            dep.clone(),
            InputNode::of(["out".to_string()].into_iter().collect()),
        );
        let mut cache = DrvHashCache::new();
        finalize_input_addressed_outputs(&mut drv, &mut cache, &mut fixture_loader).unwrap();
        assert_eq!(
            drv.drv_path().unwrap().to_string(),
            "/nix/store/0fdrgjkjrlf9vi5xgyxfl6s8ihav2idi-dep2.drv"
        );
        assert_eq!(
            drv.env_str("out"),
            Some("/nix/store/f1lfacbx1gq8g6pw0290cijhli2n3nls-dep2")
        );
        assert!(cache.contains_key(&dep));
        assert!(cache.contains_key(
            &StorePath::parse("/nix/store/pckkdf72dvcpi4l4cbg668xbfvyg4ps8-fx.drv").unwrap()
        ));
    }

    #[test]
    fn string_escapes_roundtrip() {
        let mut s = Vec::new();
        print_string(&mut s, b"a\"b\\c\nd\re\tf$g");
        assert_eq!(s, b"\"a\\\"b\\\\c\\nd\\re\\tf$g\"");
        let mut p = Parser { s: &s, pos: 0 };
        assert_eq!(p.string().unwrap(), "a\"b\\c\nd\re\tf$g");
        assert!(
            Parser {
                s: b"\"abc",
                pos: 0
            }
            .string()
            .is_err()
        );
        assert!(
            Parser {
                s: b"\"abc\\",
                pos: 0
            }
            .string()
            .is_err()
        );
    }

    #[test]
    fn the_escaped_tail_unparses_as_a_full_unparse() {
        let same = |drv: &Derivation, tail: &AtermTail| {
            for mask in [false, true] {
                let mut s = Vec::new();
                drv.unparse_from(&mut s, mask, None, Some(tail)).unwrap();
                assert_eq!(s, drv.unparse_with(mask, None).unwrap());
            }
        };
        for (path, text) in fixtures() {
            let drv = Derivation::parse(&text, Derivation::name_from_path(&path).unwrap()).unwrap();
            same(&drv, &drv.aterm_tail().unwrap());
        }
        let mut drv = simple("tail", &["dev", "out"]);
        drv.args = vec![b"-c".to_vec(), b"echo \"$out\"\n\t\\\r\xff".to_vec()];
        drv.env_set("script", b"a\"b\\c\nd\re\tf\xfe$".to_vec());
        let mut cache = DrvHashCache::new();
        let m = finalize_with_inputs(&mut drv, &mut cache, &mut fixture_loader)
            .unwrap()
            .unwrap();
        same(&drv, m.tail.as_ref().unwrap());
        let mut drv = simple("tail", &["dev", "out"]);
        drv.structured_attrs = Some("{\"out\":\"\\\"\\n\"}".into());
        drv.env_remove("dev");
        let m = finalize_with_inputs(&mut drv, &mut cache, &mut fixture_loader)
            .unwrap()
            .unwrap();
        assert!(m.tail.is_none());
        same(&drv, &drv.aterm_tail().unwrap());
    }

    #[test]
    fn masked_unparse_blanks_output_paths_and_env() {
        let text = fixture_file("73as87hfqgllqymcyhn1bi8iman2wwqx-ia.drv");
        let drv = Derivation::parse(text, "ia").unwrap();
        let masked = String::from_utf8(drv.unparse_with(true, None).unwrap()).unwrap();
        assert!(masked.starts_with("Derive([(\"dev\",\"\",\"\",\"\"),(\"out\",\"\",\"\",\"\")],"));
        assert!(masked.contains("(\"dev\",\"\")"));
        assert!(masked.contains("(\"out\",\"\")"));
        assert!(!masked.contains("/nix/store/0rzxv3xkkgply9jd76fdiwfm6k1gyj6p-ia"));
    }

    #[test]
    fn an_env_key_named_json_is_refused() {
        let mut drv = Derivation {
            name: "o1".into(),
            platform: "x".into(),
            builder: "/bin/sh".into(),
            ..Default::default()
        };
        drv.env_set("__json", "/nix/store/x".into());
        let e = drv.with_aterm(|_| ()).unwrap_err();
        assert_eq!(
            e.0,
            "Cannot have an environment variable named '__json'. This key is reserved for encoding structured attrs"
        );
    }

    #[test]
    fn unknown_outputs_require_ca_in_addition_to_declared_features() {
        let mut drv = Derivation::default();
        drv.env_set("requiredSystemFeatures", b"kvm".to_vec());
        drv.outputs.insert("out".into(), DerivationOutput::Deferred);
        assert_eq!(
            drv.required_system_features(),
            BTreeSet::from(["ca-derivations".into(), "kvm".into()])
        );
        let known = StorePath::from_base_name("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-x").unwrap();
        drv.outputs
            .insert("out".into(), DerivationOutput::InputAddressed(known));
        assert_eq!(
            drv.required_system_features(),
            BTreeSet::from(["kvm".into()])
        );
    }

    #[test]
    fn scheduling_options_matches_members_and_edge_cases() {
        for (path, text) in fixtures() {
            let drv = Derivation::parse(&text, Derivation::name_from_path(&path).unwrap()).unwrap();
            let opts = drv.scheduling_options();
            assert_eq!(opts.allow_substitutes, drv.allow_substitutes(), "{path}");
            assert_eq!(
                opts.required_system_features,
                drv.required_system_features(),
                "{path}"
            );
            let want_local = match &drv.structured_attrs {
                Some(json) => members(json.as_bytes(), |k| {
                    (k == "preferLocalBuild").then_some("preferLocalBuild")
                })
                .first()
                .is_some_and(|(_, v)| v == "true"),
                None => drv.env_get("preferLocalBuild").is_some_and(|v| v == b"1"),
            };
            assert_eq!(opts.prefer_local_build, want_local, "{path}");
        }

        let deep = format!(
            r#"{{"pad":{}{},"preferLocalBuild":true}}"#,
            "[".repeat(8192),
            "]".repeat(8192)
        );
        let cases: &[(&str, bool, bool, &[&str])] = &[
            ("{}", true, false, &[]),
            (
                "\u{feff} {\"allowSubstitutes\": false, \"preferLocalBuild\": true} \0}",
                false,
                true,
                &[],
            ),
            (
                r#"{"allowSubstitutes":false,"allowSubstitutes":true,"requiredSystemFeatures":["kvm"],"requiredSystemFeatures":"nope"}"#,
                true,
                false,
                &[],
            ),
            (
                r#"{"\u0061llowSubstitutes":false,"requiredSystemFeatures":["kvm",1,"big-parallel"]}"#,
                false,
                false,
                &["big-parallel", "kvm"],
            ),
            (
                r#"{"nested":{"preferLocalBuild":true,"allowSubstitutes":false},"esc":"a\\\"b\\","preferLocalBuild":"true"}"#,
                true,
                false,
                &[],
            ),
            (r#"{"allowSubstitutes":"true"}"#, false, false, &[]),
            (&deep, true, true, &[]),
            ("[1]", true, false, &[]),
            (r#"{"allowSubstitutes":false,"x":[1,2"#, true, false, &[]),
            (r#"{"allowSubstitutes":false,"x":[}"#, true, false, &[]),
            (r#"{"allowSubstitutes":false,"x":"unterm"#, true, false, &[]),
            (
                "{\"allowSubstitutes\":false,\"x\":\"a\0b\"}",
                true,
                false,
                &[],
            ),
            (r#"{"allowSubstitutes":false} trailing"#, true, false, &[]),
            (r#"{"allowSubstitutes":}"#, true, false, &[]),
        ];
        for &(json, want_allow, want_local, want_feats) in cases {
            let drv = Derivation {
                structured_attrs: Some(json.to_owned()),
                ..Default::default()
            };
            let opts = drv.scheduling_options();
            let want_feats: BTreeSet<String> = want_feats.iter().map(|&s| s.to_owned()).collect();
            assert_eq!(opts.allow_substitutes, want_allow, "{json:.80}");
            assert_eq!(opts.prefer_local_build, want_local, "{json:.80}");
            assert_eq!(opts.required_system_features, want_feats, "{json:.80}");
        }
    }
}
