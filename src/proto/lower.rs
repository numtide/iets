//! Lossless lowering from internal `iets` evaluator and store types into the
//! `iets.eval.v1` Buffa protobuf messages.
//!
//! Nix store-path identity and `hashDerivationModulo` stay exact by reading the
//! evaluator's already-hashed `DrvState` and `DrvHashCache`. `Command.env`
//! preserves all builder-visible flat environment variables verbatim (only
//! `__json` moves into `Command.structured_attrs_json`), while typed
//! `ExecutionConstraints`, `OutputCheck`, `pass_as_files`, and
//! `reference_graph_exports` expose pre-parsed scheduler metadata directly.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use buffa::{EnumValue, MessageField};
use memchr::memchr;
use serde_json::Value;

use crate::builtins::derivation::DrvState;
use crate::error::{Error, Result};
use crate::eval::{Evaluator, Known, Pos};
use crate::parallel::shared::{Files, SharedMap};
use crate::provenance::{SourceMap, resolve_pos};
use crate::remote::plan::load_drv;
use crate::store::drv::{
    Derivation, DerivationOutput, InputNode, hash_derivation_modulo, load_derivation_from_store,
};
use crate::store::hash::{Hash, HashAlgo};
use crate::store::json::top_level_members;
use crate::store::nar::FileType;
use crate::store::path::{IngestionMethod, STORE_PATH_HASH_BYTES, StorePath, store_dir};
use crate::store::source::{SourceKind, SourceOrigin, Src};
use crate::syntax::symbol::FxHashMap;
use crate::sys::{self, OsStrExt};
use crate::treestore;

use super::pb::iets::eval::v1 as pb;

/// Raw 20-byte Nix store-path digest length.
pub const DIGEST_LEN: usize = STORE_PATH_HASH_BYTES;

/// Shared evaluator handles cloned out of `Evaluator` so proto emission and
/// background submission can run alongside `jobs::run`.
#[derive(Clone)]
pub struct LowerState {
    drv: DrvState,
    known: SharedMap<StorePath, Known>,
    files: Files,
    /// Built from `known` at the revision it holds.
    source_map: Arc<Mutex<(u64, SourceMap)>>,
    store_dir: &'static str,
}

impl LowerState {
    pub fn from_evaluator(ev: &Evaluator) -> Self {
        let (rev, origins, inputs) = ev.known.map_parts();
        let map = SourceMap::from_parts(&origins, inputs);
        Self {
            drv: ev.drv.clone(),
            known: ev.known.clone(),
            files: ev.files.clone(),
            source_map: Arc::new(Mutex::new((rev, map))),
            store_dir: store_dir(),
        }
    }

    pub fn store_dir(&self) -> &'static str {
        self.store_dir
    }

    /// Returns the evaluator's retained `Arc<Derivation>` directly (zero ATerm
    /// parse or clone under `keep_drv`), falling back to parsing retained ATerm
    /// or reading from the local store.
    pub fn read_derivation_arc(&self, path: &StorePath) -> Result<Arc<Derivation>> {
        Ok(self
            .drv
            .read_derivation_arc(path, load_derivation_from_store)?)
    }

    /// Like [`Self::read_derivation_arc`], evicting `DrvInfo.drv` in the same
    /// lock acquisition when regenerable so single-owner `Arc::try_unwrap`
    /// avoids a second mutex lock and atomic refcount traffic.
    pub(crate) fn take_derivation_arc(&self, path: &StorePath) -> Result<Arc<Derivation>> {
        Ok(self
            .drv
            .take_derivation_arc(path, load_derivation_from_store)?)
    }

    /// Current count of derivations tracked by the evaluator, used to pre-size
    /// stream handle tables.
    pub(crate) fn drv_count(&self) -> usize {
        self.drv.drvs.lock().len()
    }

    /// Evicts retained `drv` and `aterm` bytes for `path` once emitted or
    /// pruned so large closures do not pin derivation payloads in memory.
    pub fn evict_drv_payload(&self, path: &StorePath) {
        self.drv.evict_drv_payload(path);
    }

    /// Loads raw ATerm bytes and direct references for a `.drv` referenced as
    /// an `inputSrc` (`unsafeDiscardOutputDependency`), rendering from retained
    /// `Derivation` if needed or falling back to `remote::plan::load_drv`.
    pub fn load_drv_source(&self, path: &StorePath) -> Result<(Arc<Vec<u8>>, BTreeSet<StorePath>)> {
        if let Some(info) = self.drv.drvs.get(path) {
            if let Some(aterm) = info.aterm {
                return Ok((aterm, info.references));
            }
            if let Some(drv) = info.drv {
                return Ok((Arc::new(drv.unparse()?), info.references));
            }
        }
        let (aterm, refs, _) = load_drv(path, &|p| self.drv.drvs.get(p))?;
        Ok((aterm, refs))
    }

    pub fn has_origin(&self, path: &StorePath) -> bool {
        self.known.has_origin(path)
    }

    pub fn origin(&self, path: &StorePath) -> Option<SourceOrigin> {
        self.known.origin(path)
    }

    /// Resolves the Nix definition site of `drv_path` through `provenance`
    /// without cloning `DrvInfo`. Refreshes the cached `SourceMap` when
    /// `known` has recorded an origin or a lock node name since it was built.
    pub fn resolve_location(&self, drv_path: &StorePath) -> Option<pb::SourceLocation> {
        let pos = self.drv.drvs.lock().get(drv_path)?.pos?;
        self.resolve_pos(pos)
    }

    fn resolve_pos(&self, pos: Pos) -> Option<pb::SourceLocation> {
        let mut cache = self.source_map.lock().unwrap();
        if cache.0 != self.known.revision() {
            let (rev, origins, inputs) = self.known.map_parts();
            *cache = (rev, SourceMap::from_parts(&origins, inputs));
        }
        let (file, line, column) = resolve_pos(&self.files, &cache.1, pos)?;
        Some(pb::SourceLocation {
            file,
            line,
            column,
            ..Default::default()
        })
    }

    /// Returns the precomputed 32-byte `hashDerivationModulo` when the
    /// derivation is regular and every output shares one hash, computing and
    /// caching it for store-loaded derivations that bypassed evaluation.
    pub fn uniform_modulo_digest(
        &self,
        drv_path: &StorePath,
        drv: &Derivation,
    ) -> Option<pb::Digest> {
        let mut guard = self.drv.hash_cache.lock().unwrap();
        if let Some(dh) = guard.get(drv_path) {
            return dh.uniform_hash().map(hash_to_proto);
        }
        let mut loader = |p: &StorePath| self.drv.read_derivation(p, load_derivation_from_store);
        let dh = hash_derivation_modulo(drv, false, &mut guard, &mut loader).ok()?;
        let digest = dh.uniform_hash().map(hash_to_proto);
        guard.insert(drv_path.clone(), dh);
        digest
    }
}

/// Converts a validated `StorePath` to its compact protobuf form (raw 20-byte
/// digest plus name, omitting `store_dir`).
pub fn store_path_to_proto(path: &StorePath) -> Result<pb::StorePath> {
    let digest = path.digest()?;
    Ok(pb::StorePath {
        digest: digest.to_vec(),
        name: path.name().to_string(),
        ..Default::default()
    })
}

/// Reconstructs and validates a `StorePath` from a protobuf `StorePath`.
pub fn store_path_from_proto(pb: &pb::StorePath) -> Result<StorePath> {
    Ok(StorePath::from_digest(&pb.digest, &pb.name)?)
}

pub fn hash_algo_to_proto(algo: HashAlgo) -> EnumValue<pb::HashAlgorithm> {
    EnumValue::Known(match algo {
        HashAlgo::Md5 => pb::HashAlgorithm::HASH_ALGORITHM_MD5,
        HashAlgo::Sha1 => pb::HashAlgorithm::HASH_ALGORITHM_SHA1,
        HashAlgo::Sha256 => pb::HashAlgorithm::HASH_ALGORITHM_SHA256,
        HashAlgo::Sha512 => pb::HashAlgorithm::HASH_ALGORITHM_SHA512,
        HashAlgo::Blake3 => pb::HashAlgorithm::HASH_ALGORITHM_BLAKE3,
    })
}

pub fn hash_to_proto(hash: &Hash) -> pb::Digest {
    pb::Digest {
        algorithm: hash_algo_to_proto(hash.algo),
        raw_bytes: hash.bytes().to_vec(),
        ..Default::default()
    }
}

pub fn content_address_method_to_proto(
    method: IngestionMethod,
) -> EnumValue<pb::ContentAddressMethod> {
    EnumValue::Known(match method {
        IngestionMethod::Flat => pb::ContentAddressMethod::CONTENT_ADDRESS_METHOD_FLAT,
        IngestionMethod::Recursive => pb::ContentAddressMethod::CONTENT_ADDRESS_METHOD_NIX_ARCHIVE,
        IngestionMethod::Text => pb::ContentAddressMethod::CONTENT_ADDRESS_METHOD_TEXT,
    })
}

type FilterCacheEntry = (Arc<HashSet<PathBuf>>, Vec<Vec<u8>>);

/// Per-stream sorted index over shared `Arc<HashSet<PathBuf>>` source filters
/// so extracting descendants under a subpath runs in O(log N + K) instead of
/// scanning a 50k-file repository filter on every `SourceNode`.
#[derive(Default)]
pub struct FilterIndex {
    /// Keyed by `Arc::as_ptr`; keeps an `Arc` clone alive so the pointer cannot
    /// be recycled while the stream runs.
    entries: FxHashMap<usize, FilterCacheEntry>,
}

impl FilterIndex {
    /// Returns a `PathFilter` containing all relative descendants strictly
    /// below `prefix`, or `None` when no filter applies (or when `prefix` is a
    /// verified regular file on disk).
    pub fn filter_under(
        &mut self,
        accepted: Option<&Arc<HashSet<PathBuf>>>,
        prefix: &Path,
        is_non_dir_file: bool,
    ) -> Option<pb::PathFilter> {
        let set = accepted?;
        if is_non_dir_file {
            return None;
        }
        let ptr = Arc::as_ptr(set) as usize;
        let sorted = &self
            .entries
            .entry(ptr)
            .or_insert_with(|| {
                let mut raw: Vec<Vec<u8>> = set.iter().map(|p| sys::path_to_internal(p)).collect();
                raw.sort();
                (Arc::clone(set), raw)
            })
            .1;

        // Both sides are in the evaluator's form, with `/` on every platform:
        // on Windows a filtered spool walk names `/sub\keep.txt`, and a
        // native prefix has a drive and backslashes. Match entries strictly
        // below `prefix`:
        // - For root `"/"`, every entry starting with `"/"` other than `"/"` itself.
        // - Otherwise, every entry starting with `prefix + "/"`.
        let mut child_prefix = sys::path_to_internal(prefix);
        if !child_prefix.ends_with(b"/") {
            child_prefix.push(b'/');
        }

        let start = sorted.partition_point(|p| p.as_slice() < child_prefix.as_slice());
        let mut accepted_paths = Vec::new();
        for entry in &sorted[start..] {
            let Some(rel) = entry.strip_prefix(child_prefix.as_slice()) else {
                break;
            };
            if !rel.is_empty() {
                accepted_paths.push(rel.to_vec());
            }
        }
        Some(pb::PathFilter {
            accepted_paths,
            ..Default::default()
        })
    }
}

/// Lowers one input source (`StorePath` + optional evaluator `SourceOrigin`)
/// into a `SourceNode`.
pub fn lower_source_node(
    handle: u32,
    path: &StorePath,
    origin: Option<&SourceOrigin>,
    inline_ref_handles: Vec<u32>,
    inline_external_refs: Vec<StorePath>,
    filter_index: &mut FilterIndex,
) -> Result<pb::SourceNode> {
    let mut node = pb::SourceNode {
        handle,
        store_path: MessageField::some(store_path_to_proto(path)?),
        ..Default::default()
    };

    let Some(origin) = origin else {
        // A store object that was not added during evaluation has no known
        // content-addressing method; leave CONTENT_ADDRESS_METHOD_UNSPECIFIED.
        node.origin = Some(pb::source_node::Origin::StoreReference(Box::default()));
        return Ok(node);
    };

    node.content_address_method = content_address_method_to_proto(match &origin.kind {
        SourceKind::Source => IngestionMethod::Recursive,
        SourceKind::Text { .. } => IngestionMethod::Text,
        SourceKind::Flat { hash } => {
            node.flat_digest = MessageField::some(hash_to_proto(hash));
            IngestionMethod::Flat
        }
    });
    if let Some((nar_hash, nar_size)) = &origin.nar {
        node.nar = MessageField::some(pb::NarMetadata {
            digest: MessageField::some(hash_to_proto(nar_hash)),
            size_bytes: *nar_size,
            ..Default::default()
        });
    }

    node.origin = Some(match &origin.at.src {
        Src::Fs { accepted, .. } => {
            let target = origin.at.local().unwrap_or_default();
            let is_non_dir =
                accepted.is_some() && fs::symlink_metadata(&target).is_ok_and(|m| !m.is_dir());
            let filter = filter_index.filter_under(accepted.as_ref(), &target, is_non_dir);
            pb::source_node::Origin::LocalPath(Box::new(pb::LocalPath {
                path: target.as_os_str().as_bytes().to_vec(),
                filter: filter.into(),
                ..Default::default()
            }))
        }
        Src::Spool { name, accepted, .. } => {
            let prefix = origin.at.in_spool();
            let is_non_dir = accepted.is_some()
                && treestore::get(name)
                    .and_then(|t| t.stat(&origin.at.rel, false))
                    .is_some_and(|ft| ft != FileType::Directory);
            let filter = filter_index.filter_under(accepted.as_ref(), &prefix, is_non_dir);
            pb::source_node::Origin::InputStore(Box::new(pb::InputStoreEntry {
                entry_name: name.clone(),
                subpath: origin.at.rel.clone(),
                filter: filter.into(),
                ..Default::default()
            }))
        }
        Src::Mem(bytes) => {
            let mut external_references = Vec::with_capacity(inline_external_refs.len());
            for ext in &inline_external_refs {
                external_references.push(store_path_to_proto(ext)?);
            }
            pb::source_node::Origin::InlineContent(Box::new(pb::InlineContent {
                content: bytes.as_ref().clone(),
                reference_handles: inline_ref_handles,
                external_references,
                ..Default::default()
            }))
        }
    });

    Ok(node)
}

fn ensure_no_nul(bytes: &[u8], context: &str) -> Result<()> {
    if memchr(0, bytes).is_some() {
        return Err(Error::Protocol(format!(
            "{context} contains an interior NUL byte"
        )));
    }
    Ok(())
}

fn env_value<'a>(env: &'a [pb::EnvVar], key: &[u8]) -> Option<&'a [u8]> {
    env.binary_search_by(|e| e.key.as_slice().cmp(key))
        .ok()
        .map(|i| env[i].value.as_slice())
}

fn env_utf8(env: &[pb::EnvVar], key: &[u8]) -> String {
    env_value(env, key)
        .and_then(|v| str::from_utf8(v).ok())
        .unwrap_or_default()
        .to_string()
}

fn lower_reference_target(
    raw: &str,
    declared_outputs: &BTreeMap<String, DerivationOutput>,
) -> pb::ReferenceTarget {
    let target = if let Ok(sp) = StorePath::parse(raw)
        && let Ok(pb_sp) = store_path_to_proto(&sp)
    {
        pb::reference_target::Target::StorePath(Box::new(pb_sp))
    } else if declared_outputs.contains_key(raw) {
        pb::reference_target::Target::OutputName(raw.to_string())
    } else {
        pb::reference_target::Target::Raw(raw.to_string())
    };
    pb::ReferenceTarget {
        target: Some(target),
        ..Default::default()
    }
}

fn lower_reference_targets(
    raw: Vec<String>,
    declared_outputs: &BTreeMap<String, DerivationOutput>,
) -> Vec<pb::ReferenceTarget> {
    raw.iter()
        .map(|s| lower_reference_target(s, declared_outputs))
        .collect()
}

/// Parses Nix's `builtin:buildenv` `derivations` attribute: whitespace-separated
/// groups of `<active> <priority> <output_count> <path>...` (buildenv.cc).
fn parse_buildenv_packages(
    raw: &str,
    declared_outputs: &BTreeMap<String, DerivationOutput>,
) -> Vec<pb::BuildEnvPackage> {
    let mut packages = Vec::new();
    let mut tokens = raw.split_ascii_whitespace();
    while let Some(active_tok) = tokens.next() {
        let active = active_tok != "false";
        let Some(priority) = tokens.next().and_then(|s| s.parse::<i32>().ok()) else {
            break;
        };
        let Some(count) = tokens.next().and_then(|s| s.parse::<usize>().ok()) else {
            break;
        };
        for _ in 0..count {
            let Some(path) = tokens.next() else {
                return packages;
            };
            packages.push(pb::BuildEnvPackage {
                path: MessageField::some(lower_reference_target(path, declared_outputs)),
                active,
                priority,
                ..Default::default()
            });
        }
    }
    packages
}

/// The typed parameters of a native builder are read from the flat `env`.
/// Under `__structuredAttrs` they are members of `__json` instead, and the
/// flat env lacks them, so such a builder is refused rather than sent with
/// empty parameters.
fn lower_builder(
    raw: String,
    env: &[pb::EnvVar],
    structured: bool,
    declared_outputs: &BTreeMap<String, DerivationOutput>,
) -> Result<pb::Builder> {
    if structured
        && matches!(
            raw.as_str(),
            "builtin:fetchurl" | "builtin:unpack-channel" | "builtin:buildenv"
        )
    {
        return Err(Error::Protocol(format!(
            "'{raw}' with __structuredAttrs: its parameters are in __json, not the flat environment the native builder reads"
        )));
    }
    let kind = match raw.as_str() {
        "builtin:fetchurl" => pb::builder::Kind::FetchUrl(Box::new(pb::FetchUrlBuilder {
            url: env_utf8(env, b"url"),
            executable: env_value(env, b"executable").is_some_and(env_truthy),
            unpack: env_value(env, b"unpack").is_some_and(env_truthy),
            ..Default::default()
        })),
        "builtin:unpack-channel" => {
            let src = env_value(env, b"src")
                .and_then(|v| str::from_utf8(v).ok())
                .filter(|s| !s.is_empty())
                .map(|s| lower_reference_target(s, declared_outputs));
            pb::builder::Kind::UnpackChannel(Box::new(pb::UnpackChannelBuilder {
                channel_name: env_utf8(env, b"channelName"),
                src: src.into(),
                ..Default::default()
            }))
        }
        "builtin:buildenv" => {
            let packages = env_value(env, b"derivations")
                .and_then(|v| str::from_utf8(v).ok())
                .map(|s| parse_buildenv_packages(s, declared_outputs))
                .unwrap_or_default();
            let manifest = env_value(env, b"manifest")
                .and_then(|v| str::from_utf8(v).ok())
                .filter(|s| !s.is_empty())
                .map(|s| lower_reference_target(s, declared_outputs));
            pb::builder::Kind::BuildEnv(Box::new(pb::BuildEnvBuilder {
                packages,
                manifest: manifest.into(),
                ..Default::default()
            }))
        }
        _ => {
            let bytes = raw.into_bytes();
            ensure_no_nul(&bytes, "builder")?;
            pb::builder::Kind::Executable(bytes)
        }
    };
    Ok(pb::Builder {
        kind: Some(kind),
        ..Default::default()
    })
}

fn lower_env_var(key: String, value: Vec<u8>) -> Result<pb::EnvVar> {
    let key = key.into_bytes();
    ensure_no_nul(&key, "env key")?;
    ensure_no_nul(&value, "env value")?;
    Ok(pb::EnvVar {
        key,
        value,
        ..Default::default()
    })
}

fn lower_dynamic_inputs(children: BTreeMap<String, InputNode>) -> Vec<pb::DynamicDerivedInput> {
    children
        .into_iter()
        .map(|(parent_output, child)| pb::DynamicDerivedInput {
            parent_output,
            outputs: child.outputs.into_iter().collect(),
            dynamic_inputs: lower_dynamic_inputs(child.children),
            ..Default::default()
        })
        .collect()
}

pub fn lower_derived_input(node_handle: u32, node: InputNode) -> pb::DerivedInput {
    pb::DerivedInput {
        node_handle,
        outputs: node.outputs.into_iter().collect(),
        dynamic_inputs: lower_dynamic_inputs(node.children),
        ..Default::default()
    }
}

/// Typed scheduler metadata extracted from either `__json` or flat env keys.
struct ExtractedOptions {
    constraints: pb::ExecutionConstraints,
    pass_as_files: Vec<String>,
    reference_graph_exports: Vec<pb::ReferenceGraphExport>,
    per_output_checks: Vec<(String, pb::OutputCheck)>,
    all_outputs_check: Option<pb::OutputCheck>,
}

impl ExtractedOptions {
    fn new(system: String) -> Self {
        Self {
            constraints: pb::ExecutionConstraints {
                system,
                ..Default::default()
            },
            pass_as_files: Vec::new(),
            reference_graph_exports: Vec::new(),
            per_output_checks: Vec::new(),
            all_outputs_check: None,
        }
    }

    fn take_output_check(&mut self, output_name: &str) -> Option<pb::OutputCheck> {
        if let Some(pos) = self
            .per_output_checks
            .iter()
            .position(|(name, _)| name == output_name)
        {
            return Some(self.per_output_checks.swap_remove(pos).1);
        }
        self.all_outputs_check.clone()
    }

    fn finalize(
        &mut self,
        mut features: Vec<String>,
        no_chroot: bool,
        needs_ca_feature: bool,
        out_is_fod: bool,
        darwin_profile: String,
        darwin_allow_local_networking: bool,
    ) {
        if needs_ca_feature {
            features.push("ca-derivations".into());
        }
        if features.len() > 1 {
            features.sort_unstable();
            features.dedup();
        }
        self.constraints.required_system_features = features;
        self.constraints.sandbox_mode = EnumValue::Known(if no_chroot {
            pb::SandboxMode::SANDBOX_MODE_RELAXED
        } else if out_is_fod {
            pb::SandboxMode::SANDBOX_MODE_NETWORK_ACCESS
        } else {
            pb::SandboxMode::SANDBOX_MODE_STRICT
        });
        if !darwin_profile.is_empty() || darwin_allow_local_networking {
            self.constraints.darwin = MessageField::some(pb::DarwinSandbox {
                sandbox_profile: darwin_profile,
                allow_local_networking: darwin_allow_local_networking,
                ..Default::default()
            });
        }
    }
}

fn pick_structured_option(key: &str) -> Option<&'static str> {
    Some(match key {
        "requiredSystemFeatures" => "requiredSystemFeatures",
        "preferLocalBuild" => "preferLocalBuild",
        "allowSubstitutes" => "allowSubstitutes",
        "__noChroot" => "__noChroot",
        "impureEnvVars" => "impureEnvVars",
        "__impureHostDeps" => "__impureHostDeps",
        "__darwinAllowLocalNetworking" => "__darwinAllowLocalNetworking",
        "__sandboxProfile" => "__sandboxProfile",
        "passAsFile" => "passAsFile",
        "exportReferencesGraph" => "exportReferencesGraph",
        "outputChecks" => "outputChecks",
        "unsafeDiscardReferences" => "unsafeDiscardReferences",
        _ => return None,
    })
}

fn json_string_list(v: &Value) -> Option<Vec<String>> {
    let arr = v.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            out.push(s.to_string());
        }
    }
    Some(out)
}

fn json_nonneg_u64(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && (0.0..=(u64::MAX as f64)).contains(f))
            .map(|f| f as u64)
    })
}

fn collect_graph_strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(arr) => {
            for item in arr {
                collect_graph_strings(item, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_graph_strings(item, out);
            }
        }
        _ => {}
    }
}

fn build_reference_policy(
    allowed_references: Option<Vec<String>>,
    disallowed_references: Vec<String>,
    allowed_requisites: Option<Vec<String>>,
    disallowed_requisites: Vec<String>,
    unsafe_discard_references: bool,
    ignore_self_refs: bool,
    declared_outputs: &BTreeMap<String, DerivationOutput>,
) -> Option<pb::ReferencePolicy> {
    let present = allowed_references.is_some()
        || !disallowed_references.is_empty()
        || allowed_requisites.is_some()
        || !disallowed_requisites.is_empty()
        || unsafe_discard_references
        || ignore_self_refs;
    if !present {
        return None;
    }
    Some(pb::ReferencePolicy {
        allowed_references: allowed_references
            .map(|entries| pb::ReferenceTargetList {
                entries: lower_reference_targets(entries, declared_outputs),
                ..Default::default()
            })
            .into(),
        disallowed_references: lower_reference_targets(disallowed_references, declared_outputs),
        allowed_requisites: allowed_requisites
            .map(|entries| pb::ReferenceTargetList {
                entries: lower_reference_targets(entries, declared_outputs),
                ..Default::default()
            })
            .into(),
        disallowed_requisites: lower_reference_targets(disallowed_requisites, declared_outputs),
        unsafe_discard_references,
        ignore_self_refs,
        ..Default::default()
    })
}

fn split_words(bytes: &[u8]) -> Vec<String> {
    let Ok(s) = str::from_utf8(bytes) else {
        return Vec::new();
    };
    s.split_ascii_whitespace().map(str::to_string).collect()
}

fn env_truthy(bytes: &[u8]) -> bool {
    bytes == b"1"
}

fn parse_json_bool(raw: &[u8]) -> Option<bool> {
    if raw == b"true" {
        Some(true)
    } else if raw == b"false" {
        Some(false)
    } else {
        None
    }
}

fn parse_json_string(raw: &[u8]) -> Option<String> {
    if raw.first() != Some(&b'"') {
        return None;
    }
    serde_json::from_slice::<String>(raw).ok()
}

fn parse_json_string_list(raw: &[u8]) -> Option<Vec<String>> {
    if raw.first() != Some(&b'[') {
        return None;
    }
    if let Ok(list) = serde_json::from_slice::<Vec<String>>(raw) {
        return Some(list);
    }
    serde_json::from_slice::<Value>(raw)
        .ok()
        .and_then(|val| json_string_list(&val))
}

/// Returns true when an `outputChecks` JSON object contains only empty
/// per-output rule objects (e.g. `{"out":{}}` or `{"dev":{},"out":{}}`), which
/// matches >85% of nixpkgs `__structuredAttrs` derivations and needs no DOM
/// allocation.
fn is_empty_output_checks(raw: &[u8]) -> bool {
    if raw == b"{\"out\":{}}" || raw == b"{}" {
        return true;
    }
    if raw.first() != Some(&b'{') || raw.last() != Some(&b'}') {
        return false;
    }
    let mut i = 1usize;
    let end = raw.len() - 1;
    let skip_ws = |i: &mut usize| {
        while *i < end && matches!(raw[*i], b' ' | b'\t' | b'\n' | b'\r') {
            *i += 1;
        }
    };
    loop {
        skip_ws(&mut i);
        if i == end {
            return true;
        }
        if raw[i] != b'"' {
            return false;
        }
        i += 1;
        while i < end && raw[i] != b'"' {
            if raw[i] == b'\\' {
                return false;
            }
            i += 1;
        }
        if i >= end {
            return false;
        }
        i += 1; // closing '"'
        skip_ws(&mut i);
        if i >= end || raw[i] != b':' {
            return false;
        }
        i += 1;
        skip_ws(&mut i);
        if i >= end || raw[i] != b'{' {
            return false;
        }
        i += 1;
        skip_ws(&mut i);
        if i >= end || raw[i] != b'}' {
            return false;
        }
        i += 1;
        skip_ws(&mut i);
        if i == end {
            return true;
        }
        if raw[i] != b',' {
            return false;
        }
        i += 1;
    }
}

/// Extracts typed options from `__json` in one pass using
/// `crate::store::json::top_level_members` so BOM/NUL prefixes, last-wins
/// duplicate keys, arbitrary nesting in unrelated attributes, and Nix's
/// permissive option types match `builtins::drv_options` without building a
/// DOM for unpicked fields.
fn extract_structured_options(
    json: &str,
    system: String,
    needs_ca_feature: bool,
    out_is_fod: bool,
    declared_outputs: &BTreeMap<String, DerivationOutput>,
) -> ExtractedOptions {
    let mut out = ExtractedOptions::new(system);
    let mut features = Vec::new();
    let mut no_chroot = false;
    let mut darwin_profile = String::new();
    let mut darwin_allow_local_networking = false;
    let mut discard_map: Vec<(String, bool)> = Vec::new();
    let mut raw_checks: Option<serde_json::Map<String, Value>> = None;

    for (key, raw) in top_level_members(json.as_bytes(), pick_structured_option) {
        match key {
            "requiredSystemFeatures" => {
                if let Some(list) = parse_json_string_list(raw) {
                    features = list;
                }
            }
            "preferLocalBuild" => {
                if let Some(b) = parse_json_bool(raw) {
                    out.constraints.prefer_local_build = b;
                }
            }
            "allowSubstitutes" => {
                if let Some(b) = parse_json_bool(raw) {
                    out.constraints.disallow_substitutes = !b;
                }
            }
            "__noChroot" => {
                if let Some(b) = parse_json_bool(raw) {
                    no_chroot = b;
                }
            }
            "impureEnvVars" => {
                if let Some(list) = parse_json_string_list(raw) {
                    out.constraints.impure_env_vars = list;
                }
            }
            "__impureHostDeps" => {
                if let Some(list) = parse_json_string_list(raw) {
                    out.constraints.impure_host_deps = list;
                }
            }
            "__darwinAllowLocalNetworking" => {
                if let Some(b) = parse_json_bool(raw) {
                    darwin_allow_local_networking = b;
                }
            }
            "__sandboxProfile" => {
                if let Some(s) = parse_json_string(raw) {
                    darwin_profile = s;
                }
            }
            "passAsFile" => {
                // Nix ignores non-array passAsFile under __structuredAttrs.
                if let Some(list) = parse_json_string_list(raw) {
                    out.pass_as_files = list;
                }
            }
            "exportReferencesGraph" => {
                // Non-object exportReferencesGraph is ignored by Nix; duplicate
                // keys follow nlohmann last-wins semantics.
                if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(raw) {
                    out.reference_graph_exports.clear();
                    for (file_name, target) in obj {
                        let mut store_objects = Vec::new();
                        collect_graph_strings(&target, &mut store_objects);
                        out.reference_graph_exports.push(pb::ReferenceGraphExport {
                            file_name,
                            targets: lower_reference_targets(store_objects, declared_outputs),
                            ..Default::default()
                        });
                    }
                }
            }
            "outputChecks" => {
                if is_empty_output_checks(raw) {
                    raw_checks = None;
                } else if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(raw) {
                    raw_checks = Some(obj);
                }
            }
            "unsafeDiscardReferences" => {
                if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(raw) {
                    discard_map.clear();
                    for (name, flag) in obj {
                        if let Some(b) = flag.as_bool() {
                            discard_map.push((name, b));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    out.finalize(
        features,
        no_chroot,
        needs_ca_feature,
        out_is_fod,
        darwin_profile,
        darwin_allow_local_networking,
    );

    if let Some(checks) = raw_checks {
        for (output_name, entry) in checks {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let max_size_bytes = obj.get("maxSize").and_then(json_nonneg_u64);
            let max_closure_size_bytes = obj.get("maxClosureSize").and_then(json_nonneg_u64);
            let allowed_references = obj.get("allowedReferences").and_then(json_string_list);
            let disallowed_references = obj
                .get("disallowedReferences")
                .and_then(json_string_list)
                .unwrap_or_default();
            let allowed_requisites = obj.get("allowedRequisites").and_then(json_string_list);
            let disallowed_requisites = obj
                .get("disallowedRequisites")
                .and_then(json_string_list)
                .unwrap_or_default();
            let ignore_self_refs = obj
                .get("ignoreSelfRefs")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let discard = discard_map
                .iter()
                .find(|(n, _)| n == &output_name)
                .is_some_and(|(_, b)| *b);
            let policy = build_reference_policy(
                allowed_references,
                disallowed_references,
                allowed_requisites,
                disallowed_requisites,
                discard,
                ignore_self_refs,
                declared_outputs,
            );
            if max_size_bytes.is_some() || max_closure_size_bytes.is_some() || policy.is_some() {
                out.per_output_checks.push((
                    output_name,
                    pb::OutputCheck {
                        max_size_bytes,
                        max_closure_size_bytes,
                        reference_policy: policy.into(),
                        ..Default::default()
                    },
                ));
            }
        }
    }

    for (output_name, discard) in discard_map {
        if !discard
            || out
                .per_output_checks
                .iter()
                .any(|(name, _)| name == &output_name)
        {
            continue;
        }
        out.per_output_checks.push((
            output_name,
            pb::OutputCheck {
                reference_policy: MessageField::some(pb::ReferencePolicy {
                    unsafe_discard_references: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        ));
    }

    out
}

/// Single-pass flat-derivation lowering: parses scheduler metadata into typed
/// fields while keeping every builder-visible env var verbatim in `Command.env`.
fn extract_flat_options_and_env(
    raw_env: Vec<(String, Vec<u8>)>,
    system: String,
    needs_ca_feature: bool,
    out_is_fod: bool,
    declared_outputs: &BTreeMap<String, DerivationOutput>,
) -> Result<(ExtractedOptions, Vec<pb::EnvVar>)> {
    let mut out = ExtractedOptions::new(system);
    let mut features = Vec::new();
    let mut env = Vec::with_capacity(raw_env.len());
    let mut no_chroot = false;
    let mut darwin_profile = String::new();
    let mut darwin_allow_local_networking = false;
    let mut allowed_references = None;
    let mut disallowed_references = Vec::new();
    let mut allowed_requisites = None;
    let mut disallowed_requisites = Vec::new();

    for (k, v) in raw_env {
        match k.as_str() {
            "requiredSystemFeatures" => {
                if let Ok(s) = str::from_utf8(&v) {
                    features.extend(s.split_whitespace().map(str::to_owned));
                }
            }
            "preferLocalBuild" => out.constraints.prefer_local_build = env_truthy(&v),
            "allowSubstitutes" => out.constraints.disallow_substitutes = !env_truthy(&v),
            "__noChroot" => no_chroot = env_truthy(&v),
            "impureEnvVars" => out.constraints.impure_env_vars = split_words(&v),
            "__impureHostDeps" => out.constraints.impure_host_deps = split_words(&v),
            "__darwinAllowLocalNetworking" => {
                darwin_allow_local_networking = env_truthy(&v);
            }
            "__sandboxProfile" => {
                if let Ok(s) = str::from_utf8(&v) {
                    darwin_profile = s.to_string();
                }
            }
            "passAsFile" => out.pass_as_files = split_words(&v),
            "exportReferencesGraph" => {
                let tokens = split_words(&v);
                for [file_name, store_object] in tokens.as_chunks::<2>().0 {
                    out.reference_graph_exports.push(pb::ReferenceGraphExport {
                        file_name: file_name.clone(),
                        targets: vec![lower_reference_target(store_object, declared_outputs)],
                        ..Default::default()
                    });
                }
            }
            "allowedReferences" => allowed_references = Some(split_words(&v)),
            "disallowedReferences" => disallowed_references = split_words(&v),
            "allowedRequisites" => allowed_requisites = Some(split_words(&v)),
            "disallowedRequisites" => disallowed_requisites = split_words(&v),
            _ => {}
        }

        // Preserve every flat builder env var verbatim so workers pass the
        // exact environment Nix would (and can verify ATerm parity).
        env.push(lower_env_var(k, v)?);
    }

    out.finalize(
        features,
        no_chroot,
        needs_ca_feature,
        out_is_fod,
        darwin_profile,
        darwin_allow_local_networking,
    );

    if let Some(policy) = build_reference_policy(
        allowed_references,
        disallowed_references,
        allowed_requisites,
        disallowed_requisites,
        false,
        false,
        declared_outputs,
    ) {
        out.all_outputs_check = Some(pb::OutputCheck {
            reference_policy: MessageField::some(policy),
            ..Default::default()
        });
    }

    Ok((out, env))
}

/// Lowers an owned `Derivation` into a typed `BuildNode`, moving strings and
/// byte buffers without copying.
pub fn lower_build_node(
    state: &LowerState,
    handle: u32,
    drv_path: &StorePath,
    drv: Derivation,
    input_source_handles: Vec<u32>,
    input_builds: Vec<pb::DerivedInput>,
    source_location: Option<pb::SourceLocation>,
) -> Result<pb::BuildNode> {
    let hash_derivation_modulo = state.uniform_modulo_digest(drv_path, &drv);
    lower_build_node_with_digest(
        handle,
        drv_path,
        drv,
        hash_derivation_modulo,
        input_source_handles,
        input_builds,
        source_location,
    )
}

/// Lowers an owned `Derivation` with a pre-resolved `hash_derivation_modulo`
/// digest so `TargetStepper` can move `input_srcs`/`input_drvs` out of `drv`
/// on stack push without re-querying `hash_cache`.
pub(crate) fn lower_build_node_with_digest(
    handle: u32,
    drv_path: &StorePath,
    drv: Derivation,
    hash_derivation_modulo: Option<pb::Digest>,
    input_source_handles: Vec<u32>,
    input_builds: Vec<pb::DerivedInput>,
    source_location: Option<pb::SourceLocation>,
) -> Result<pb::BuildNode> {
    let out_is_fod = drv.is_fixed();
    let needs_ca_feature = drv.needs_ca_derivations_feature();
    let hash_derivation_modulo = hash_derivation_modulo.into();

    let Derivation {
        name: drv_name,
        outputs: raw_outputs,
        platform,
        builder: raw_builder,
        args,
        env: raw_env,
        structured_attrs,
        ..
    } = drv;

    for arg in &args {
        ensure_no_nul(arg, "builder arg")?;
    }

    let (mut opts, env, structured_attrs_json) = if let Some(json) = structured_attrs {
        let opts =
            extract_structured_options(&json, platform, needs_ca_feature, out_is_fod, &raw_outputs);
        let mut env = Vec::with_capacity(raw_env.len());
        for (k, v) in raw_env {
            if k == "__json" {
                continue;
            }
            env.push(lower_env_var(k, v)?);
        }
        (opts, env, Some(json.into_bytes()))
    } else {
        let (opts, env) = extract_flat_options_and_env(
            raw_env,
            platform,
            needs_ca_feature,
            out_is_fod,
            &raw_outputs,
        )?;
        (opts, env, None)
    };

    // `Derivation::env` is stored bytewise-sorted by key.
    debug_assert!(env.windows(2).all(|w| w[0].key <= w[1].key));

    let command = pb::Command {
        builder: MessageField::some(lower_builder(
            raw_builder,
            &env,
            structured_attrs_json.is_some(),
            &raw_outputs,
        )?),
        args,
        env,
        structured_attrs_json,
        ..Default::default()
    };

    let mut outputs = Vec::with_capacity(raw_outputs.len());
    for (name, output) in raw_outputs {
        let mode = match &output {
            DerivationOutput::InputAddressed(sp) => {
                pb::output_spec::Mode::InputAddressed(Box::new(pb::InputAddressedOutput {
                    store_path: MessageField::some(store_path_to_proto(sp)?),
                    ..Default::default()
                }))
            }
            DerivationOutput::Fixed { method, hash } => {
                let fixed_sp = output.fixed_path(&drv_name, &name)?.ok_or_else(|| {
                    Error::Protocol(format!("missing fixed output path for '{name}'"))
                })?;
                pb::output_spec::Mode::Fixed(Box::new(pb::FixedOutput {
                    store_path: MessageField::some(store_path_to_proto(&fixed_sp)?),
                    content_address_method: content_address_method_to_proto(*method),
                    digest: MessageField::some(hash_to_proto(hash)),
                    ..Default::default()
                }))
            }
            DerivationOutput::CaFloating { method, algo } => {
                pb::output_spec::Mode::FloatingCa(Box::new(pb::FloatingContentAddressedOutput {
                    content_address_method: content_address_method_to_proto(*method),
                    algorithm: hash_algo_to_proto(*algo),
                    ..Default::default()
                }))
            }
            DerivationOutput::Deferred => pb::output_spec::Mode::Deferred(Box::default()),
        };
        let check = opts.take_output_check(&name);
        outputs.push(pb::OutputSpec {
            name,
            mode: Some(mode),
            check: check.into(),
            ..Default::default()
        });
    }

    Ok(pb::BuildNode {
        handle,
        drv_path: MessageField::some(store_path_to_proto(drv_path)?),
        hash_derivation_modulo,
        outputs,
        input_source_handles,
        input_builds,
        command: MessageField::some(command),
        constraints: MessageField::some(opts.constraints),
        pass_as_files: opts.pass_as_files,
        reference_graph_exports: opts.reference_graph_exports,
        source_location: source_location.into(),
        ..Default::default()
    })
}
