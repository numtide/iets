//! `derivationStrict` and the derivation path pipeline (primops.cc:
//! derivationStrictInternal): attrs -> `Derivation` -> output paths ->
//! drvPath. Also `placeholder` and `import` of a `.drv` store path.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::io::Write;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::{mem, str};

use indexmap::{IndexMap, map::Entry};

use crate::sys::tmp;

use super::{Registry, drv_options, store_hooks};
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::lint::{LintId, coerce, purity};
use crate::parallel::shared::SharedMap;
use crate::print::{json_escape_str, lexicographic_order, print_json};
use crate::runtime::{AttrsObj, Ctx, Word, split_built};
use crate::store::drv::{
    Derivation, DerivationOutput, DrvError, DrvHashCache, InputNode, finalize_with_inputs,
    hash_derivation_modulo, hash_derivation_modulo_with, load_derivation_from_store,
};
use crate::store::hash::{Hash, HashAlgo, hash_bytes};
use crate::store::json::check_structured_attrs;
use crate::store::path::{
    DRV_EXTENSION, IngestionMethod, StorePath, check_name, hash_placeholder, output_path_name,
    render_placeholder,
};
use crate::syntax::symbol::{FxBuild, Sym};
use crate::trace::{self, Trace};
use crate::{log, parallel, provenance};

pub fn register(r: &mut Registry) {
    r.op("derivationStrict", 1, derivation_strict);
    r.op("placeholder", 1, placeholder);
    r.op("outputOf", 2, output_of);
}

/// What later derivations need about one we created: its output names and
/// the references of its `.drv` file (for `=drv` context closures). The
/// `hashDerivationModulo` result lives in `DrvState::hash_cache`, so the full
/// `Derivation` is never needed again.
#[derive(Clone, Debug)]
pub struct DrvInfo {
    pub outputs: BTreeSet<String>,
    pub references: BTreeSet<StorePath>,
    /// The ATerm this evaluation produced; `None` when the drv was read from `/nix/store`
    /// or when `keep_drv` retained the typed [`Derivation`] without persisting ATerm bytes.
    pub aterm: Option<Arc<Vec<u8>>>,
    /// The typed [`Derivation`] retained directly when `keep_drv` is enabled
    /// (proto mode), avoiding ATerm allocation and re-parsing. Cleared once
    /// emitted or pruned when `aterm` or `source` can give it back.
    pub drv: Option<Arc<Derivation>>,
    /// Where the derivation was defined. `derivation` is a wrapper around
    /// `derivationStrict`, so for every normal call the position of the
    /// primop call is inside `«derivation-internal»`. The position of the
    /// value of the `name` attribute is used instead. Nix names the same
    /// position in "whose name attribute is located at". A direct
    /// `builtins.derivationStrict` call keeps its own call position.
    pub pos: Option<Pos>,
    /// The attribute path a cli walk reached this derivation by.
    pub attr: Option<String>,
    /// What the ATerm is rendered from again when it was not kept
    /// ([`materialize`]).
    pub source: Option<Arc<Source>>,
}

/// The attrs a derivation was made of, for an import from derivation that
/// needs its ATerm when the text was not kept. They are forced and stay in
/// the arena, so rendering them again evaluates nothing new.
pub struct Source {
    attrs: &'static AttrsObj,
    pos: Pos,
    name_pos: Pos,
    /// What the first run made of each attribute that went through a
    /// `__toString`: the second run calls no Nix function, so a `trace` in
    /// one prints once, as in Nix.
    kept: Vec<(Sym, Kept)>,
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Source")
            .field("kept", &self.kept.len())
            .finish()
    }
}

impl Source {
    fn kept(&self, sym: Sym) -> Option<&Kept> {
        self.kept.iter().find(|(s, _)| *s == sym).map(|(_, k)| k)
    }
}

/// What the first run made of one attribute: its `env` value, or under
/// structured attrs its whole `,"key":value` fragment, or its `args`, and
/// the context it added.
#[derive(Clone, Debug)]
struct Kept {
    bytes: Vec<u8>,
    args: Vec<Vec<u8>>,
    ctx: Vec<Ctx>,
}

/// Per-evaluator derivation state (derivations.cc:drvHashes plus the
/// derivations this evaluation created).
#[derive(Clone)]
pub struct DrvState {
    pub hash_cache: Arc<Mutex<DrvHashCache>>,
    pub drvs: SharedMap<StorePath, DrvInfo>,
    dump_dir: Option<PathBuf>,
    pub nr_derivations: u64,
    keep_aterm: bool,
    keep_drv: bool,
    keep_site: bool,
    /// Without `keep_aterm`: keep a [`Source`] instead.
    keep_source: bool,
    /// The derivations whose text, and the text of every `.drv` it names,
    /// is kept ([`keep_drv_text`]), so a chain is walked once.
    text_kept: SharedMap<StorePath, ()>,
    /// The `.drv` paths whose text was asked for before this evaluation made
    /// them (a context from `builtins.appendContext`): kept when they are.
    text_wanted: SharedMap<StorePath, ()>,
    syms: Option<DrvSyms>,
    imported_drv_fn: Option<Word>,
}

impl Evaluator {
    /// Dumps can be observed through directory listings, symlinks and copies.
    /// Keep writers and filesystem observations in demand order in this mode.
    pub(crate) fn demand_during_dump(&mut self) -> EvalResult<()> {
        if self.drv.dump_dir.is_some() {
            parallel::force::require_demand(self)?;
        }
        Ok(())
    }
}

impl DrvState {
    pub(crate) fn aterm(&self, path: &StorePath) -> Option<Arc<Vec<u8>>> {
        let drv = {
            let g = self.drvs.lock();
            let info = g.get(path)?;
            if let Some(a) = &info.aterm {
                return Some(a.clone());
            }
            info.drv.clone()?
        };
        drv.unparse().ok().map(Arc::new)
    }

    /// Read this evaluator's derivation directly when retained (`keep_drv`),
    /// parsing retained ATerm or falling back to the caller's store reader.
    pub(crate) fn read_derivation(
        &self,
        path: &StorePath,
        from_store: impl FnOnce(&StorePath) -> Result<Derivation, DrvError>,
    ) -> Result<Derivation, DrvError> {
        let (drv, aterm) = {
            let g = self.drvs.lock();
            match g.get(path) {
                Some(i) => (i.drv.clone(), i.aterm.clone()),
                None => (None, None),
            }
        };
        if let Some(d) = drv {
            return Ok((*d).clone());
        }
        match aterm {
            Some(text) => Derivation::parse(&text, Derivation::name_from_path(path)?),
            None => from_store(path),
        }
    }

    /// Like [`Self::read_derivation`], returning a shared `Arc<Derivation>` so
    /// proto lowering avoids cloning or re-parsing derivations retained via `keep_drv`.
    #[cfg(not(target_os = "wasi"))]
    pub(crate) fn read_derivation_arc(
        &self,
        path: &StorePath,
        from_store: impl FnOnce(&StorePath) -> Result<Derivation, DrvError>,
    ) -> Result<Arc<Derivation>, DrvError> {
        let (drv, aterm) = {
            let g = self.drvs.lock();
            match g.get(path) {
                Some(i) => (i.drv.clone(), i.aterm.clone()),
                None => (None, None),
            }
        };
        if let Some(d) = drv {
            return Ok(d);
        }
        match aterm {
            Some(text) => Ok(Arc::new(Derivation::parse(
                &text,
                Derivation::name_from_path(path)?,
            )?)),
            None => Ok(Arc::new(from_store(path)?)),
        }
    }

    /// Like [`Self::read_derivation_arc`], additionally evicting `info.drv` in
    /// the same lock acquisition when `aterm` or `source` can regenerate the
    /// `.drv` text later, so `Arc::try_unwrap` succeeds without cloning or a
    /// second lock.
    #[cfg(not(target_os = "wasi"))]
    pub(crate) fn take_derivation_arc(
        &self,
        path: &StorePath,
        from_store: impl FnOnce(&StorePath) -> Result<Derivation, DrvError>,
    ) -> Result<Arc<Derivation>, DrvError> {
        let (drv, aterm) = {
            let mut g = self.drvs.lock();
            match g.get_mut(path) {
                Some(i) => {
                    let d = if i.aterm.is_some() || i.source.is_some() {
                        i.drv.take()
                    } else {
                        i.drv.clone()
                    };
                    (d, i.aterm.clone())
                }
                None => (None, None),
            }
        };
        if let Some(d) = drv {
            return Ok(d);
        }
        match aterm {
            Some(text) => Ok(Arc::new(Derivation::parse(
                &text,
                Derivation::name_from_path(path)?,
            )?)),
            None => Ok(Arc::new(from_store(path)?)),
        }
    }

    /// Puts back the typed payload a proto stream took
    /// ([`Self::take_derivation_arc`]) for a node it did not emit, as its
    /// target failed first, unless the table holds one again.
    #[cfg(not(target_os = "wasi"))]
    pub(crate) fn give_back_drv(&self, path: &StorePath, drv: Arc<Derivation>) {
        if let Some(info) = self.drvs.lock().get_mut(path)
            && info.drv.is_none()
        {
            info.drv = Some(drv);
        }
    }

    /// Drops the typed `drv` of `path` once proto emission has emitted or
    /// pruned the node, keeping `outputs`, `references`, `pos`, `attr`, and
    /// `hash_cache` for later derivations. A later read of the `.drv`
    /// (`readFile`, a context, an inline source) still needs its text, so the
    /// payload only goes when a kept `aterm` holds it or its `source` renders
    /// it again ([`materialize`]); the text itself is never dropped.
    #[cfg(not(target_os = "wasi"))]
    pub(crate) fn evict_drv_payload(&self, path: &StorePath) {
        if let Some(info) = self.drvs.lock().get_mut(path)
            && (info.aterm.is_some() || info.source.is_some())
        {
            info.drv = None;
        }
    }

    /// Records the attribute path a cli walk reached `p` by. The first walk
    /// to name a drv wins, as `getDerivations` reports the first path.
    pub fn set_attr(&self, p: &StorePath, attr: &str) {
        if attr.is_empty() {
            return;
        }
        let mut g = self.drvs.lock();
        if let Some(i) = g.get_mut(p)
            && i.attr.is_none()
        {
            i.attr = Some(attr.to_string());
        }
    }

    /// Refresh generated metadata while keeping any site already named by the walk,
    /// and a text an import rendered: another fiber can make the derivation again.
    fn record_created(&self, path: StorePath, mut info: DrvInfo) {
        self.drvs
            .lock()
            .entry(path)
            .and_modify(|old| {
                if old.attr.is_some() {
                    info.attr = old.attr.take();
                    info.pos = old.pos.or(info.pos);
                }
                if info.aterm.is_none() {
                    info.aterm = old.aterm.take();
                }
                if info.drv.is_none() {
                    info.drv = old.drv.take();
                }
            })
            .insert_entry(info);
    }

    /// The settings of `eval::EvalConfig`.
    pub(crate) fn new(
        keep_aterm: bool,
        keep_drv: bool,
        keep_site: bool,
        dump_dir: Option<PathBuf>,
        keep_source: bool,
    ) -> DrvState {
        DrvState {
            hash_cache: Default::default(),
            drvs: Default::default(),
            dump_dir,
            nr_derivations: 0,
            keep_aterm,
            keep_drv,
            keep_site,
            keep_source,
            text_kept: Default::default(),
            text_wanted: Default::default(),
            syms: None,
            imported_drv_fn: None,
        }
    }
}

#[derive(Clone, Copy)]
struct DrvSyms {
    args: Sym,
    builder: Sym,
    system: Sym,
    output_hash: Sym,
    output_hash_algo: Sym,
    output_hash_mode: Sym,
    outputs: Sym,
    structured_attrs: Sym,
    required_system_features: Sym,
    ignore_nulls: Sym,
    content_addressed: Sym,
    impure: Sym,
    json: Sym,
    pname: Sym,
}

fn syms(ev: &mut Evaluator) -> DrvSyms {
    if let Some(s) = ev.drv.syms {
        return s;
    }
    let s = DrvSyms {
        args: ev.sym(b"args"),
        builder: ev.sym(b"builder"),
        system: ev.sym(b"system"),
        output_hash: ev.sym(b"outputHash"),
        output_hash_algo: ev.sym(b"outputHashAlgo"),
        output_hash_mode: ev.sym(b"outputHashMode"),
        outputs: ev.sym(b"outputs"),
        structured_attrs: ev.sym(b"__structuredAttrs"),
        required_system_features: ev.sym(b"requiredSystemFeatures"),
        ignore_nulls: ev.sym(b"__ignoreNulls"),
        content_addressed: ev.sym(b"__contentAddressed"),
        impure: ev.sym(b"__impure"),
        json: ev.sym(b"__json"),
        pname: ev.sym(b"pname"),
    };
    ev.drv.syms = Some(s);
    s
}

fn drv_err(e: DrvError, pos: Pos) -> Box<Error> {
    Error::boxed(ErrorKind::Eval, e.0, pos)
}

fn utf8(bytes: &[u8], pos: Pos) -> EvalResult<&str> {
    str::from_utf8(bytes)
        .map_err(|_| Error::boxed(ErrorKind::Eval, "string is not valid UTF-8", pos))
}

fn parse_store_path(p: &[u8], pos: Pos) -> EvalResult<StorePath> {
    let s = str::from_utf8(p)
        .map_err(|_| Error::boxed(ErrorKind::Eval, "store path is not valid UTF-8", pos))?;
    StorePath::parse(s).map_err(|e| Error::boxed(ErrorKind::Eval, e.0, pos))
}

/// With other fibers about, the hashes of `drv`'s inputs, copied out of
/// the shared cache under its lock so the hashing runs without it: one lock
/// held across the hashing serialized every helper making a derivation.
/// `None` in a sequential run, which hashes under the lock.
fn input_hashes(ev: &Evaluator, drv: &Derivation) -> Option<(DrvHashCache, usize)> {
    if !ev.par.on {
        return None;
    }
    let local = ev
        .drv
        .hash_cache
        .lock()
        .unwrap()
        .subset(drv.input_drvs.keys());
    let known = local.len();
    Some((local, known))
}

/// What the hashing with `input_hashes`' cache learned goes back.
fn give_back(ev: &Evaluator, local: DrvHashCache, known: usize) {
    if local.len() > known {
        ev.drv.hash_cache.lock().unwrap().absorb(local);
    }
}

/// Mirrors primops.cc:prim_derivationStrict.
fn derivation_strict(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    let attrs = ev.force_attrs(
        args[0],
        pos,
        "while evaluating the argument passed to builtins.derivationStrict",
    )?;
    ev.demand_during_dump()?;
    parallel::fanout_attrs_coerce(ev, attrs);
    let Some(name_attr) = attrs.get(ev.s.name) else {
        let mut e = Error::new(
            ErrorKind::MissingAttr,
            "attribute 'name' missing".into(),
            pos,
        );
        e.add_trace(
            pos,
            "in the attrset passed as argument to builtins.derivationStrict",
        );
        return Err(Box::new(e));
    };
    let name_w = name_attr.cell.get();
    let drv_name = ev
        .force_string_no_ctx(
            name_w,
            pos,
            "while evaluating the `name` attribute passed to builtins.derivationStrict",
        )
        .map_err(|mut e| {
            e.add_trace(
                name_attr.pos,
                "while evaluating the derivation attribute 'name'",
            );
            e
        })?;
    let drv_name = utf8(drv_name, pos)?;
    let s = syms(ev);
    derivation_strict_internal(ev, drv_name, attrs, pos, name_attr.pos, &s, None).map_err(
        |mut e| {
            e.add_trace(
            Pos::NONE,
            format!(
                "while evaluating derivation '{drv_name}'\n  whose name attribute is located at {}",
                ev.describe_pos(name_attr.pos)
            ),
        );
            e
        },
    )
}

struct Builder<'a> {
    s: &'a DrvSyms,
    drv: Derivation,
    context: Vec<Ctx>,
    ignore_nulls: bool,
    content_addressed: bool,
    output_hash: Option<String>,
    output_hash_algo: Option<HashAlgo>,
    ingestion_method: Option<IngestionMethod>,
    outputs: BTreeSet<String>,
    /// The structured-attrs JSON object under construction, when
    /// `__structuredAttrs = true`.
    json: Option<Vec<u8>>,
    /// Where the value of each option that `drv_options` reads is in `json`.
    options: Vec<(&'static str, Range<usize>)>,
    /// `requiredSystemFeatures` holds `builder-rpc-v0`: the builder
    /// registers its outputs, so the environment names none.
    submits_outputs: bool,
    /// The derivation's own site for `drv-bool-null` and `drv-list`
    /// (`lint::coerce::drv_owner`); `None` keeps both silent.
    lint_owner: Option<Pos>,
    /// A second run: what the first one kept is taken instead of coercing
    /// it again, and no warning is printed again.
    replay: Option<&'a Source>,
    /// The coerced `__json`, which goes to no `env` entry, for a [`Kept`].
    json_raw: Option<Vec<u8>>,
}

impl Builder<'_> {
    /// Mirrors the `handleHashMode` lambda.
    fn handle_hash_mode(&mut self, s: &str, pos: Pos) -> EvalResult<()> {
        match IngestionMethod::parse(s) {
            Some(m) => {
                self.ingestion_method = Some(m);
                Ok(())
            }
            None if s == "git" => bail!(
                ErrorKind::Eval,
                pos,
                "outputHashMode '{s}' is not supported (experimental feature)"
            ),
            None => bail!(
                ErrorKind::Eval,
                pos,
                "invalid value '{s}' for 'outputHashMode' attribute"
            ),
        }
    }

    /// Mirrors the `handleOutputs` lambda.
    fn handle_outputs<'b>(
        &mut self,
        names: impl Iterator<Item = &'b str>,
        pos: Pos,
    ) -> EvalResult<()> {
        self.outputs.clear();
        for j in names {
            if self.outputs.contains(j) {
                bail!(ErrorKind::Eval, pos, "duplicate derivation output '{j}'");
            }
            if j == "drvPath" {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "invalid derivation output name 'drvPath'"
                );
            }
            self.outputs.insert(j.to_string());
        }
        if self.outputs.is_empty() {
            bail!(
                ErrorKind::Eval,
                pos,
                "derivation cannot have an empty set of outputs"
            );
        }
        Ok(())
    }
}

/// derivations.hh:drvFeatureBuilderRpcV0.
const BUILDER_RPC_V0: &[u8] = b"builder-rpc-v0";

/// One iteration of the attribute loop in derivationStrictInternal. `key`
/// is the attribute name; attributes arrive in lexicographic order, so
/// pushing onto `drv.env` keeps it sorted.
fn process_attr(
    ev: &mut Evaluator,
    b: &mut Builder<'_>,
    sym: Sym,
    key: &str,
    w: Word,
    pos: Pos,
    attr_pos: Pos,
) -> EvalResult<()> {
    let s = *b.s;
    let kept = b.replay.and_then(|r| r.kept(sym));
    if b.ignore_nulls && ev.force(w)? == Word::NULL {
        return Ok(());
    }
    if sym == s.content_addressed {
        if ev.force_bool(w, pos, "")? {
            b.content_addressed = true;
        }
        return Ok(());
    }
    if sym == s.impure {
        if ev.force_bool(w, pos, "")? {
            // classic mode accepts `impure-derivations` because of this
            // fallback (`config::EXPERIMENTAL_FEATURES`)
            bail!(
                ErrorKind::Unsupported,
                pos,
                "impure derivations are not supported (experimental feature)"
            );
        }
        return Ok(());
    }
    if sym == s.args {
        if let Some(k) = kept {
            b.context.extend_from_slice(&k.ctx);
            b.drv.args.extend(k.args.iter().cloned());
            return Ok(());
        }
        let l = ev.force_list(w, pos, "")?;
        for c in l.cells() {
            let st = ev.coerce_to_string(
                c.get(),
                &mut b.context,
                attr_pos,
                "while evaluating an element of the argument list",
                true,
                true,
                true,
            )?;
            b.drv.args.push(st.into_owned());
        }
        return Ok(());
    }
    if let Some(json) = &mut b.json {
        if sym == s.structured_attrs {
            return Ok(());
        }
        match kept {
            // no option range: the first run checked this value
            Some(k) => {
                json.extend_from_slice(&k.bytes);
                b.context.extend_from_slice(&k.ctx);
            }
            None => {
                if json.len() > 1 {
                    json.push(b',');
                }
                json_escape_str(json, key);
                json.push(b':');
                let start = json.len();
                print_json(ev, w, json, &mut b.context, true, pos)?;
                if let Some(name) = drv_options::name(key) {
                    b.options.push((name, start..json.len()));
                }
            }
        }
        if sym == s.builder {
            let st = ev.force_string(w, pos, "")?;
            b.context.extend_from_slice(st.ctx);
            b.drv.builder = utf8(st.bytes, pos)?.to_owned();
        } else if sym == s.system {
            let st = ev.force_string_no_ctx(w, pos, "")?;
            b.drv.platform = utf8(st, pos)?.to_owned();
        } else if sym == s.output_hash {
            let st = ev.force_string_no_ctx(w, pos, "")?;
            b.output_hash = Some(utf8(st, pos)?.to_owned());
        } else if sym == s.output_hash_algo {
            let st = ev.force_string_no_ctx(w, pos, "")?;
            b.output_hash_algo = HashAlgo::parse(utf8(st, pos)?);
        } else if sym == s.output_hash_mode {
            let st = ev.force_string_no_ctx(w, pos, "")?;
            let st = utf8(st, pos)?;
            b.handle_hash_mode(st, pos)?;
        } else if sym == s.outputs {
            let l = ev.force_list(w, pos, "")?;
            let mut names = Vec::with_capacity(l.len as usize);
            for c in l.cells() {
                let st = ev.force_string_no_ctx(c.get(), pos, "")?;
                names.push(utf8(st, pos)?);
            }
            b.handle_outputs(names.into_iter(), pos)?;
        } else if sym == s.required_system_features {
            let l = ev.force_list(w, pos, "")?;
            for c in l.cells() {
                let st = ev.force_string(c.get(), pos, "")?;
                if st.bytes == BUILDER_RPC_V0 {
                    b.submits_outputs = true;
                    break;
                }
            }
        }
        return Ok(());
    }
    if let Some(owner) = b.lint_owner {
        let forced = ev.force(w)?;
        let site = coerce::drv_attr_pos(ev, attr_pos, owner);
        coerce::drv_value(ev, key, forced, site)?;
    }
    // the attribute's own position, so a coercion lint names the binding
    let raw = match kept {
        Some(k) => {
            b.context.extend_from_slice(&k.ctx);
            Cow::Owned(k.bytes.clone())
        }
        None => ev.coerce_to_string(w, &mut b.context, attr_pos, "", true, true, true)?,
    };
    let is_text = [
        s.json,
        s.builder,
        s.system,
        s.output_hash,
        s.output_hash_algo,
        s.output_hash_mode,
        s.outputs,
    ]
    .contains(&sym);
    if sym == s.required_system_features {
        b.submits_outputs |= raw
            .split(|c| b" \t\n\r".contains(c))
            .any(|f| f == BUILDER_RPC_V0);
    }
    if !is_text {
        b.drv.env.push((key.to_string(), raw.into_owned()));
        return Ok(());
    }
    if sym == s.json {
        if b.replay.is_none() {
            log::line(&format!(
                "warning: In derivation '{}': setting structured attributes via '__json' is deprecated, and may be disallowed in future versions of Nix. Set '__structuredAttrs = true' instead.",
                b.drv.name
            ));
        }
        b.drv.structured_attrs =
            Some(check_structured_attrs(&raw).map_err(|e| drv_err(e, Pos::NONE))?);
        b.json_raw = Some(raw.into_owned());
        return Ok(());
    }
    let st = utf8(&raw, pos)?;
    if sym == s.builder {
        b.drv.builder = st.to_owned();
    } else if sym == s.system {
        b.drv.platform = st.to_owned();
    } else if sym == s.output_hash {
        b.output_hash = Some(st.to_owned());
    } else if sym == s.output_hash_algo {
        b.output_hash_algo = HashAlgo::parse(st);
    } else if sym == s.output_hash_mode {
        b.handle_hash_mode(st, pos)?;
    } else if sym == s.outputs {
        b.handle_outputs(
            st.split([' ', '\t', '\n', '\r']).filter(|t| !t.is_empty()),
            pos,
        )?;
    }
    b.drv.env.push((key.to_string(), raw.into_owned()));
    Ok(())
}

/// Mirrors primops.cc:derivationStrictInternal.
fn derivation_strict_internal(
    ev: &mut Evaluator,
    drv_name: &str,
    attrs: &'static AttrsObj,
    pos: Pos,
    name_pos: Pos,
    s: &DrvSyms,
    replay: Option<&Source>,
) -> EvalResult<Word> {
    // what a second run needs kept, when the ATerm is not
    let keeps_source =
        replay.is_none() && ev.drv.keep_source && !ev.drv.keep_aterm && ev.drv.dump_dir.is_none();
    let mut captured = Vec::new();
    if let Err(e) = check_name(drv_name) {
        bail!(
            ErrorKind::Eval,
            pos,
            "invalid derivation name: {}. Please pass a different 'name'.",
            e.0
        );
    }
    let json_mode = match attrs.get(s.structured_attrs) {
        Some(a) => ev.force_bool(
            a.cell.get(),
            pos,
            "while evaluating the `__structuredAttrs` attribute passed to builtins.derivationStrict",
        )?,
        None => false,
    };
    let ignore_nulls = match attrs.get(s.ignore_nulls) {
        Some(a) => ev.force_bool(
            a.cell.get(),
            pos,
            "while evaluating the `__ignoreNulls` attribute passed to builtins.derivationStrict",
        )?,
        None => false,
    };

    // `lint::coerce::drv_fallback`, found when the first finding needs it
    let mut lint_fallback: Option<Pos> = None;
    let mut fallback = |ev: &mut Evaluator| {
        *lint_fallback.get_or_insert_with(|| coerce::drv_fallback(ev, attrs, pos, name_pos))
    };
    let lint_owner = if replay.is_some() {
        None
    } else if ev.lint_on(LintId::DrvBoolNull) || ev.lint_on(LintId::DrvList) {
        let builder_pos = attrs.get(s.builder).map_or(Pos::NONE, |a| a.pos);
        coerce::drv_owner(ev, pos, builder_pos)
    } else {
        None
    };
    let mut b = Builder {
        s,
        drv: Derivation {
            name: drv_name.to_string(),
            ..Default::default()
        },
        context: Vec::new(),
        ignore_nulls,
        content_addressed: false,
        output_hash: None,
        output_hash_algo: None,
        ingestion_method: None,
        outputs: ["out".to_string()].into_iter().collect(),
        json: json_mode.then(|| vec![b'{']),
        options: Vec::new(),
        submits_outputs: false,
        lint_owner,
        replay,
        json_raw: None,
    };

    for attr in lexicographic_order(ev, attrs) {
        if attr.sym == s.ignore_nulls {
            continue;
        }
        let key = str::from_utf8(ev.interner.name(attr.sym))
            .map_err(|_| Error::boxed(ErrorKind::Eval, "string is not valid UTF-8", pos))?;
        let before = b.context.len();
        let (env_at, args_at) = (b.drv.env.len(), b.drv.args.len());
        let json_at = b.json.as_ref().map_or(0, Vec::len);
        let calls_at = ev.to_string_calls;
        process_attr(ev, &mut b, attr.sym, key, attr.cell.get(), pos, attr.pos).map_err(
            |mut e| {
                e.add_trace(
                    attr.pos,
                    format!("while evaluating attribute '{key}' of derivation '{drv_name}'"),
                );
                e
            },
        )?;
        // an attribute that ran a `__toString`, also in a thunk it forced
        if keeps_source && ev.to_string_calls != calls_at {
            let bytes = match &b.json {
                Some(j) => j[json_at..].to_vec(),
                None if attr.sym == s.json => b.json_raw.clone().unwrap_or_default(),
                None => b
                    .drv
                    .env
                    .get(env_at)
                    .map(|e| e.1.clone())
                    .unwrap_or_default(),
            };
            let args = b.drv.args[args_at..].to_vec();
            let ctx = b.context[before..].to_vec();
            captured.push((attr.sym, Kept { bytes, args, ctx }));
        }
        let ctx = &b.context[before..];
        if replay.is_none() && ctx.iter().any(|c| !c.is_store()) {
            let fallback = fallback(ev);
            let site = coerce::drv_attr_pos(ev, attr.pos, fallback);
            purity::marks_in_drv(ev, drv_name, key, ctx, site, attr.pos)?;
        }
    }

    let Builder {
        mut drv,
        mut context,
        content_addressed,
        output_hash,
        output_hash_algo,
        ingestion_method,
        outputs,
        json,
        options,
        submits_outputs,
        ..
    } = b;

    let made_here = json.is_some();
    if let Some(mut json) = json {
        json.push(b'}');
        debug_assert!(str::from_utf8(&json).is_ok());
        // SAFETY: print_json wrote only ASCII and strings json_escape
        // checked to be UTF-8, so a second pass over the text is not needed.
        drv.structured_attrs = Some(unsafe { String::from_utf8_unchecked(json) });
    }

    context.sort();
    context.dedup();
    // one bulk build of the set instead of an insert per path
    let mut srcs = Vec::new();
    for c in &context {
        match c {
            Ctx::Impure(_) => {}
            Ctx::Opaque(p) => srcs.push(parse_store_path(p, pos)?),
            Ctx::Built { drv: d, output } => {
                // derived-path-map.hh:DerivedPathMap::ensureSlot: one child per
                // layer, from the `.drv` at the bottom outwards, and the output
                // is taken of the node the last layer reaches
                let (layers, root) = split_built(d);
                let mut node = drv
                    .input_drvs
                    .entry(parse_store_path(root, pos)?)
                    .or_default();
                for name in layers.iter().rev() {
                    node = node
                        .children
                        .entry(utf8(name, pos)?.to_owned())
                        .or_default();
                }
                node.outputs.insert(utf8(output, pos)?.to_owned());
            }
            Ctx::DrvDeep(d) => {
                let d = parse_store_path(d, pos)?;
                for (j, outputs) in drv_closure(ev, d, pos)? {
                    if let Some(outputs) = outputs {
                        drv.input_drvs.insert(j.clone(), InputNode::of(outputs));
                    }
                    srcs.push(j);
                }
            }
        }
    }
    drv.input_srcs = srcs.into_iter().collect();

    if drv.builder.is_empty() {
        bail!(ErrorKind::Eval, pos, "required attribute 'builder' missing");
    }
    if drv.platform.is_empty() {
        bail!(ErrorKind::Eval, pos, "required attribute 'system' missing");
    }
    // Nix writes the system without escapes (printUnquotedString), so these
    // give a .drv it cannot read back, or reads as another derivation; Nix
    // fails on them only after writing it. nix-conformance:
    // nix-bugs/drv-system-quote
    if let Some(c) = drv
        .platform
        .chars()
        .find(|c| matches!(c, '"' | '\\' | '\n' | '\r' | '\t'))
    {
        bail!(
            ErrorKind::Eval,
            pos,
            "derivation '{drv_name}': the system holds {c:?}, which a .drv cannot hold"
        );
    }
    // a text-addressed single `out` is a derivation that produces a `.drv`
    if drv_name.ends_with(DRV_EXTENSION)
        && !(ingestion_method == Some(IngestionMethod::Text)
            && outputs.len() == 1
            && outputs.contains("out"))
    {
        bail!(
            ErrorKind::Eval,
            pos,
            "derivation names are allowed to end in '{DRV_EXTENSION}' only if they produce a single derivation file"
        );
    }

    let trace = ev.trace().clone();
    let mut loader = move |p: &StorePath| load_drv_traced(&trace, p);
    let mut modulo = None;
    if let Some(h) = output_hash {
        if outputs.len() != 1 || !outputs.contains("out") {
            bail!(
                ErrorKind::Eval,
                pos,
                "multiple outputs are not supported in fixed-output derivations"
            );
        }
        let hash = if h.is_empty() {
            let Some(algo) = output_hash_algo else {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "empty hash requires explicit hash algorithm"
                );
            };
            let zero = Hash::from_bytes(algo, &vec![0u8; algo.size()])
                .map_err(|e| Error::boxed(ErrorKind::Eval, e.0, pos))?;
            if replay.is_none() {
                log::line(&format!(
                    "warning: found empty hash, assuming '{}'",
                    zero.to_sri()
                ));
            }
            zero
        } else {
            Hash::parse_any(&h, output_hash_algo)
                .map_err(|e| Error::boxed(ErrorKind::Eval, e.0, pos))?
        };
        let method = ingestion_method.unwrap_or(IngestionMethod::Flat);
        if replay.is_none() && ev.lint_on(LintId::Fod) {
            let mode = match method {
                IngestionMethod::Flat => "flat",
                IngestionMethod::Recursive => "recursive",
                IngestionMethod::Text => "text",
            };
            let fallback = fallback(ev);
            let site = coerce::drv_attr_pos(ev, name_pos, fallback);
            purity::fod(ev, drv_name, mode, hash.algo.name(), site)?;
        }
        let out = DerivationOutput::Fixed { method, hash };
        let path = out
            .fixed_path(drv_name, "out")
            .map_err(|e| drv_err(e, pos))?
            .expect("fixed output has a path");
        if !submits_outputs {
            drv.env_set("out", path.to_full_string().into_bytes());
        }
        drv.outputs.insert("out".into(), out);
    } else if content_addressed {
        let algo = output_hash_algo.unwrap_or(HashAlgo::Sha256);
        let method = ingestion_method.unwrap_or(IngestionMethod::Recursive);
        for o in &outputs {
            if !submits_outputs {
                drv.env_set(o, hash_placeholder(o).into_bytes());
            }
            drv.outputs
                .insert(o.clone(), DerivationOutput::CaFloating { method, algo });
        }
    } else {
        for o in &outputs {
            drv.env_set(o, Vec::new());
            drv.outputs.insert(o.clone(), DerivationOutput::Deferred);
        }
        modulo = match input_hashes(ev, &drv) {
            None => finalize_with_inputs(
                &mut drv,
                &mut ev.drv.hash_cache.lock().unwrap(),
                &mut loader,
            ),
            Some((mut local, known)) => {
                let r = finalize_with_inputs(&mut drv, &mut local, &mut loader);
                give_back(ev, local, known);
                r
            }
        }
        .map_err(|e| drv_err(e, pos))?;
    }

    // A text-addressed output is a `.drv`, so `builtins.outputOf` may read
    // this derivation back. Nix reads it from the store, which it has written
    // by then; iets writes nothing during an evaluation, so the ATerm of a
    // producer is kept whatever the flags say. There are as many of these as
    // there are dynamic derivations, which is none in nixpkgs.
    let produces_drv = ingestion_method == Some(IngestionMethod::Text);
    // the ATerm is only kept when something asks for it; the path it is
    // hashed into is all a plain evaluation wants
    let keep_text =
        ev.drv.keep_aterm || ev.drv.dump_dir.is_some() || produces_drv || replay.is_some();
    drv_options::check(&drv, made_here.then_some(&options[..]))
        .map_err(|e| Error::boxed(ErrorKind::Eval, e, pos))?;
    let (drv_path, text) = drv
        .with_aterm_from(modulo.as_ref(), |t| {
            (
                drv.drv_path_for(t),
                if keep_text { t.to_vec() } else { Vec::new() },
            )
        })
        .map_err(|e| drv_err(e, pos))?;
    let drv_path = drv_path.map_err(|e| drv_err(e, pos))?;
    // a second run only gives the text the first one did not keep
    if replay.is_some() {
        if let Some(i) = ev.drv.drvs.lock().get_mut(&drv_path) {
            i.aterm.get_or_insert_with(|| Arc::new(text));
        }
        return Ok(Word::NULL);
    }
    let h = match &modulo {
        Some(inputs) => hash_derivation_modulo_with(&drv, false, inputs),
        None if drv.is_fixed() => {
            hash_derivation_modulo(&drv, false, &mut DrvHashCache::default(), &mut loader)
        }
        None => match input_hashes(ev, &drv) {
            None => hash_derivation_modulo(
                &drv,
                false,
                &mut ev.drv.hash_cache.lock().unwrap(),
                &mut loader,
            ),
            Some((mut local, known)) => {
                let r = hash_derivation_modulo(&drv, false, &mut local, &mut loader);
                give_back(ev, local, known);
                r
            }
        },
    }
    .map_err(|e| drv_err(e, pos))?;
    ev.drv
        .hash_cache
        .lock()
        .unwrap()
        .insert(drv_path.clone(), h);
    ev.drv.nr_derivations += 1;

    if let Some(dir) = &ev.drv.dump_dir {
        let file = dir.join(drv_path.base_name());
        tmp::replace(&file, |f| f.write_all(&text)).map_err(|e| {
            Error::boxed(
                ErrorKind::Io,
                format!("writing '{}': {e}", file.display()),
                pos,
            )
        })?;
    }

    // A proto stream sends a `.drv` this derivation takes as a source
    // (`unsafeDiscardOutputDependency`) as its text, and may have dropped
    // its typed payload already, or drop it before this one is sent.
    if ev.drv.keep_drv {
        let drv_srcs: Vec<StorePath> = (drv.input_srcs.iter())
            .filter(|p| p.is_derivation())
            .cloned()
            .collect();
        for src in &drv_srcs {
            keep_drv_text(ev, src, pos)?;
        }
    }

    // the inputs are not read after hashing unless `keep_drv` retains the typed struct
    let (references, held_drv) = if ev.drv.keep_drv {
        let refs = drv
            .input_srcs
            .iter()
            .chain(drv.input_drvs.keys())
            .cloned()
            .collect();
        (refs, Ok(Arc::new(drv)))
    } else {
        let refs = (mem::take(&mut drv.input_srcs).into_iter())
            .chain(mem::take(&mut drv.input_drvs).into_keys())
            .collect();
        (refs, Err(drv))
    };
    // stdenv.mkDerivation computes `name` in make-derivation.nix but passes
    // the package's own `pname` through, as nixpkgs' meta.position does. A
    // name-only builder (runCommand) loses the caller's `name` binding the
    // same way, so the first attribute still bound in a root tree is next.
    let site = if ev.drv.keep_site {
        provenance::real_pos(ev, pos)
            .or_else(|| {
                attrs
                    .get(s.pname)
                    .and_then(|a| provenance::real_pos(ev, a.pos))
            })
            .or_else(|| {
                let p = coerce::drv_fallback(ev, attrs, pos, name_pos);
                provenance::real_pos(ev, p)
            })
            .or_else(|| provenance::real_pos(ev, name_pos))
    } else {
        None
    };
    let source = (keeps_source && !produces_drv).then(|| {
        Arc::new(Source {
            attrs,
            pos,
            name_pos,
            kept: captured,
        })
    });
    ev.drv.record_created(
        drv_path.clone(),
        DrvInfo {
            outputs,
            references,
            aterm: (ev.drv.keep_aterm || produces_drv).then(|| Arc::new(text)),
            drv: held_drv.as_ref().ok().cloned(),
            pos: site,
            attr: None,
            source,
        },
    );
    keep_wanted_text(ev, &drv_path, pos)?;

    let (dp, drv_path_bytes) = drv_path_string(ev, drv_path.to_full_string().as_bytes());
    if ev.drv.keep_site {
        ev.session().jobs.record_drv_site(dp, site);
    }
    let drv_ref = match &held_drv {
        Ok(arc) => arc.as_ref(),
        Err(d) => d,
    };
    let mut entries = Vec::with_capacity(1 + drv_ref.outputs.len());
    entries.push((ev.s.drv_path, Pos::NONE, dp));
    for (name, out) in &drv_ref.outputs {
        entries.push((
            ev.sym(name.as_bytes()),
            Pos::NONE,
            output_string(ev, &drv_path, drv_path_bytes, drv_name, name, out, pos)?,
        ));
    }
    ev.mk_attrs(&mut entries, pos)
}

/// Intern the path once for the string and the contexts we construct.
fn drv_path_string(ev: &mut Evaluator, path: &[u8]) -> (Word, &'static [u8]) {
    let bytes = ev.arena.intern_bytes(path).bytes;
    let ctx = ev.arena.intern_ctx(&[Ctx::DrvDeep(bytes)]);
    (ev.arena.mk_string_static(bytes, ctx), bytes)
}

/// Mirrors eval.cc:EvalState::mkOutputString: the output path, or a
/// downstream placeholder when it is not statically known, with `!out!drv`
/// context.
fn output_string(
    ev: &mut Evaluator,
    drv_path: &StorePath,
    drv_path_bytes: &'static [u8],
    drv_name: &str,
    output: &str,
    out: &DerivationOutput,
    pos: Pos,
) -> EvalResult<Word> {
    let s = match out.path(drv_name, output).map_err(|e| drv_err(e, pos))? {
        Some(p) => p.to_full_string(),
        None => downstream_placeholder(drv_path, drv_name, output),
    };
    let output = ev.arena.alloc_bytes(output.as_bytes());
    Ok(ev.arena.mk_string_ctx(
        s.as_bytes(),
        &[Ctx::Built {
            drv: drv_path_bytes,
            output,
        }],
    ))
}

/// Mirrors downstream-placeholder.cc:DownstreamPlaceholder::unknownCaOutput.
fn unknown_ca_output(drv_path: &StorePath, drv_name: &str, output: &str) -> Hash {
    let clear = format!(
        "nix-upstream-output:{}:{}",
        drv_path.hash_part(),
        output_path_name(drv_name, output)
    );
    hash_bytes(HashAlgo::Sha256, clear.as_bytes())
}

/// Mirrors downstream-placeholder.cc:DownstreamPlaceholder::unknownDerivation:
/// an output of a derivation that is itself the output of one.
fn unknown_derivation(parent: &Hash, output: &str) -> Hash {
    let clear = format!(
        "nix-computed-output:{}:{}",
        crate::store::hash::compress_hash(parent, 20).to_nix32(),
        output
    );
    hash_bytes(HashAlgo::Sha256, clear.as_bytes())
}

pub(crate) fn downstream_placeholder(drv_path: &StorePath, drv_name: &str, output: &str) -> String {
    render_placeholder(&unknown_ca_output(drv_path, drv_name, output))
}

/// Mirrors eval.cc:mkSingleDerivedPathStringRaw of a `SingleDerivedPath::Built`,
/// spelled as this evaluation holds it: the `.drv` at the bottom, the output
/// names of the layers above it outermost first, and the output being taken.
/// The path when the run can know it, the downstream placeholder otherwise.
fn render_built(
    ev: &mut Evaluator,
    root: &StorePath,
    layers: &[&[u8]],
    output: &str,
    pos: Pos,
) -> EvalResult<String> {
    let drv_name = Derivation::name_from_path(root).map_err(|e| drv_err(e, pos))?;
    let Some((innermost, above)) = layers.split_last() else {
        // the derivation is a real `.drv`, so the output may have a path
        restore_streamed(ev, root, pos)?;
        let drv = load_drv(ev, root).map_err(|e| drv_err(e, pos))?;
        let Some(out) = drv.outputs.get(output) else {
            return Err(Error::boxed(
                ErrorKind::Eval,
                format!("derivation '{root}' does not have output '{output}'"),
                pos,
            ));
        };
        return Ok(
            match out.path(drv_name, output).map_err(|e| drv_err(e, pos))? {
                Some(p) => p.to_string(),
                None => downstream_placeholder(root, drv_name, output),
            },
        );
    };
    // downstream-placeholder.cc:fromSingleDerivedPathBuilt, from the bottom up
    let mut h = unknown_ca_output(root, drv_name, utf8(innermost, pos)?);
    for name in above.iter().rev() {
        h = unknown_derivation(&h, utf8(name, pos)?);
    }
    Ok(render_placeholder(&unknown_derivation(&h, output)))
}

/// primops.cc:prim_outputOf. The first argument is a string whose one context
/// element names a derivation; the second an output of it. The result names
/// that output, and carries it as context, so a derivation that uses the
/// string depends on it.
fn output_of(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    const CTX: &str = "while evaluating the first argument to builtins.outputOf";
    let s = ev.force_string(args[0], pos, CTX)?;
    let name = ev.force_string_no_ctx(
        args[1],
        pos,
        "while evaluating the second argument to builtins.outputOf",
    )?;
    let name = utf8(name, pos)?;
    // eval.cc:coerceToSingleDerivedPathUnchecked. `Impure` is iets's own mark
    // and is no part of what Nix counts.
    let elems: Vec<&Ctx> = (s.ctx.iter())
        .filter(|c| !matches!(c, Ctx::Impure(_)))
        .collect();
    let text = String::from_utf8_lossy(s.bytes).into_owned();
    let [elem] = elems[..] else {
        return Err(Error::boxed(
            ErrorKind::Eval,
            format!(
                "string '{text}' has {} entries in its context. It should only have exactly one entry",
                elems.len()
            ),
            pos,
        ));
    };
    // the derivation the result's output comes from, as a `Ctx::Built.drv`
    let (drv, expected) = match elem {
        Ctx::Opaque(p) => (*p, String::from_utf8_lossy(p).into_owned()),
        Ctx::DrvDeep(_) => {
            return Err(Error::boxed(
                ErrorKind::Eval,
                format!(
                    "string '{text}' has a context which refers to a complete source and binary closure. This is not supported at this time"
                ),
                pos,
            ));
        }
        Ctx::Built { drv, output } => {
            let (layers, root) = split_built(drv);
            let root = parse_store_path(root, pos)?;
            let out = utf8(output, pos)?;
            let expected = render_built(ev, &root, &layers, out, pos)?;
            let mut tail = Vec::with_capacity(output.len() + 1 + drv.len());
            tail.extend_from_slice(output);
            tail.push(b'!');
            tail.extend_from_slice(drv);
            (ev.arena.alloc_bytes(&tail), expected)
        }
        Ctx::Impure(_) => unreachable!("filtered out above"),
    };
    if text != expected {
        return Err(Error::boxed(
            ErrorKind::Eval,
            format!(
                "string '{text}' has context with a derivation output, but the string is not the right placeholder for it. It should be '{expected}'"
            ),
            pos,
        ));
    }
    let (layers, root) = split_built(drv);
    let root = parse_store_path(root, pos)?;
    let rendered = render_built(ev, &root, &layers, name, pos)?;
    let output = ev.arena.alloc_bytes(name.as_bytes());
    Ok(ev
        .arena
        .mk_string_ctx(rendered.as_bytes(), &[Ctx::Built { drv, output }]))
}

/// `load_derivation_from_store` plus a `File` observation of the `.drv`.
pub fn load_drv_traced(trace: &Trace, p: &StorePath) -> Result<Derivation, DrvError> {
    if !trace.is_on() {
        return load_derivation_from_store(p);
    }
    let bytes = trace.read_file(&p.on_disk()).map_err(|e| {
        trace.mark_uncacheable();
        DrvError(format!("cannot read derivation '{p}': {e}"))
    })?;
    Derivation::parse(&bytes, Derivation::name_from_path(p)?)
}

/// Renders the ATerm of `root` and of the derivations it depends on from
/// their [`Source`], for an import that uploads them. Evaluates no Nix code.
pub fn materialize(ev: &mut Evaluator, root: &StorePath, pos: Pos) -> EvalResult<()> {
    if !ev.drv.keep_source {
        return Ok(());
    }
    let mut todo = vec![root.clone()];
    let mut seen = HashSet::new();
    while let Some(p) = todo.pop() {
        if !seen.insert(p.clone()) {
            continue;
        }
        let Some(info) = ev.drv.drvs.get(&p) else {
            continue;
        };
        todo.extend(
            info.references
                .iter()
                .filter(|r| r.is_derivation())
                .cloned(),
        );
        // a retained typed derivation renders its own text
        let (None, None, Some(source)) = (&info.aterm, &info.drv, &info.source) else {
            continue;
        };
        ev.muted(|ev| render_again(ev, &p, source, pos))?;
    }
    Ok(())
}

/// Keeps the ATerm of `p`, a derivation this evaluation made, and of every
/// derivation its text names, from now on: a proto stream sends the `.drv`
/// a derivation takes as a source together with the `.drv` files it names,
/// each as its text. The text comes from a retained typed payload, or from
/// the attrs again when that was dropped. A derivation read from the store
/// has its text there. A no-op outside a proto stream (`keep_drv`).
pub(crate) fn keep_drv_text(ev: &mut Evaluator, p: &StorePath, pos: Pos) -> EvalResult<()> {
    if !ev.drv.keep_drv {
        return Ok(());
    }
    let mut todo = vec![p.clone()];
    let mut seen = HashSet::new();
    let mut pending = false;
    while let Some(p) = todo.pop() {
        // a path whose closure was kept before is not walked again: its own
        // text alone says nothing of the texts it names
        if ev.drv.text_kept.get(&p).is_some() || !seen.insert(p.clone()) {
            continue;
        }
        let source = {
            let mut drvs = ev.drv.drvs.lock();
            let Some(info) = drvs.get_mut(&p) else {
                // not made yet: a store `.drv` has its text on disk, and one
                // this evaluation makes later is kept then
                // ([`keep_wanted_text`]); until then no closure through it
                // is complete
                ev.drv.text_wanted.insert(p, ());
                pending = true;
                continue;
            };
            todo.extend(
                info.references
                    .iter()
                    .filter(|r| r.is_derivation())
                    .cloned(),
            );
            if text_from_typed(info, pos)? {
                continue;
            }
            let Some(source) = info.source.clone() else {
                continue;
            };
            source
        };
        ev.muted(|ev| render_again(ev, &p, &source, pos))?;
        // rendering again keeps the typed payload in proto mode, which is
        // dropped once streamed; the text is what has to stay
        if let Some(info) = ev.drv.drvs.lock().get_mut(&p) {
            text_from_typed(info, pos)?;
        }
    }
    // every path walked has its text, and so do the ones it names
    if !pending {
        for p in seen {
            ev.drv.text_kept.insert(p, ());
        }
    }
    Ok(())
}

/// Keeps the text of `p`, just made, when a file named it before
/// ([`keep_drv_text`]): before a proto stream can drop its typed payload.
fn keep_wanted_text(ev: &mut Evaluator, p: &StorePath, pos: Pos) -> EvalResult<()> {
    if !ev.drv.keep_drv || ev.drv.text_wanted.lock().remove(p).is_none() {
        return Ok(());
    }
    keep_drv_text(ev, p, pos)
}

/// Gives a `.drv` this evaluation made a kept text before a read of its path
/// (`readFile`, `pathExists`, `outputOf`, an import, a copy), so the read
/// sees what it saw before the derivation was streamed. A typed payload alone
/// is not enough: a `--submit` worker can drop it between this call and the
/// read. One already dropped is rendered again from what it was made of. A
/// no-op for any other path, and outside a proto stream (`keep_drv`).
pub(crate) fn restore_streamed(ev: &mut Evaluator, p: &StorePath, pos: Pos) -> EvalResult<()> {
    if !ev.drv.keep_drv {
        return Ok(());
    }
    let source = {
        let mut drvs = ev.drv.drvs.lock();
        let Some(info) = drvs.get_mut(p) else {
            return Ok(());
        };
        if text_from_typed(info, pos)? {
            return Ok(());
        }
        match &info.source {
            Some(source) => source.clone(),
            None => return Ok(()),
        }
    };
    ev.muted(|ev| render_again(ev, p, &source, pos))?;
    // rendering again keeps the typed payload in proto mode; the text is what
    // the read needs
    if let Some(info) = ev.drv.drvs.lock().get_mut(p) {
        text_from_typed(info, pos)?;
    }
    Ok(())
}

/// Gives `info` the text of its typed derivation; true when it has a text.
fn text_from_typed(info: &mut DrvInfo, pos: Pos) -> EvalResult<bool> {
    if info.aterm.is_none()
        && let Some(d) = &info.drv
    {
        info.aterm = Some(Arc::new(d.unparse().map_err(|e| drv_err(e, pos))?));
    }
    Ok(info.aterm.is_some())
}

/// Gives `p` the ATerm its attrs render to, which must be its own.
fn render_again(ev: &mut Evaluator, p: &StorePath, source: &Source, pos: Pos) -> EvalResult<()> {
    let name = Derivation::name_from_path(p).map_err(|e| drv_err(e, pos))?;
    let s = syms(ev);
    let (attrs, at) = (source.attrs, source.pos);
    derivation_strict_internal(ev, name, attrs, at, source.name_pos, &s, Some(source))?;
    if ev.drv.aterm(p).is_none() {
        bail!(
            ErrorKind::Unsupported,
            pos,
            "rendering '{p}' again gave a different derivation: its attributes changed"
        );
    }
    Ok(())
}

/// The derivation as this evaluation wrote it, else from the store.
pub fn load_drv(ev: &Evaluator, p: &StorePath) -> Result<Derivation, DrvError> {
    ev.drv
        .read_derivation(p, |p| load_drv_traced(ev.trace(), p))
}

/// Output names and `.drv` references of `p`: from this evaluation's table,
/// else parsed from `/nix/store`.
fn drv_info(ev: &mut Evaluator, p: &StorePath, pos: Pos) -> EvalResult<DrvInfo> {
    if let Some(i) = ev.drv.drvs.get(p) {
        return Ok(i);
    }
    let drv = load_drv_traced(ev.trace(), p).map_err(|e| drv_err(e, pos))?;
    let references = (drv.input_srcs.into_iter())
        .chain(drv.input_drvs.into_keys())
        .collect();
    let info = DrvInfo {
        outputs: drv.outputs.keys().cloned().collect(),
        references,
        aterm: None,
        drv: None,
        pos: None,
        attr: None,
        source: None,
    };
    Ok(ev.drv.drvs.get_or_insert(p.clone(), info))
}

/// Mirrors `computeFSClosure` on a `.drv` path as used for `DrvDeep` context:
/// the drv, its inputs, and their closures. A source this evaluation added
/// with `builtins.toFile` carries its own references; a store path that was
/// already on disk is a leaf, because eval does not ask the daemon.
fn drv_closure(
    ev: &mut Evaluator,
    start: StorePath,
    pos: Pos,
) -> EvalResult<IndexMap<StorePath, Option<BTreeSet<String>>, FxBuild>> {
    let mut closure = IndexMap::default();
    let mut todo = vec![start];
    while let Some(p) = todo.pop() {
        let Entry::Vacant(slot) = closure.entry(p) else {
            continue;
        };
        let p = slot.key();
        let outputs = if p.is_derivation() {
            let info = drv_info(ev, p, pos)?;
            todo.extend(info.references);
            Some(info.outputs)
        } else {
            if let Some(o) = ev.known.origin(p)
                && let Some(refs) = o.text_refs()
            {
                todo.extend(refs.iter().cloned());
            }
            None
        };
        slot.insert(outputs);
    }
    Ok(closure)
}

/// Mirrors primops.cc:prim_placeholder.
fn placeholder(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    let s = ev.force_string_no_ctx(
        args[0],
        pos,
        "while evaluating the first argument passed to builtins.placeholder",
    )?;
    let s = utf8(s, pos)?;
    Ok(ev.mk_string(hash_placeholder(s).as_bytes()))
}

/// Mirrors primops.cc:derivationToValue for `import /nix/store/...drv`:
/// returns `None` when `path` is not an existing `.drv` store path.
pub fn import_derivation(ev: &mut Evaluator, path: &[u8], pos: Pos) -> EvalResult<Option<Word>> {
    if !path.ends_with(DRV_EXTENSION.as_bytes()) {
        return Ok(None);
    }
    let Ok(sp) = str::from_utf8(path).map(StorePath::parse) else {
        return Ok(None);
    };
    let Ok(sp) = sp else {
        return Ok(None);
    };
    restore_streamed(ev, &sp, pos)?;
    if store_hooks::stat(ev, path, true) != trace::Kind::Regular {
        return Ok(None);
    }
    let drv = load_drv(ev, &sp).map_err(|e| drv_err(e, pos))?;
    let (dp, path_bytes) = drv_path_string(ev, path);
    let mut entries = Vec::with_capacity(3 + drv.outputs.len());
    entries.push((ev.s.drv_path, Pos::NONE, dp));
    let name = ev.mk_string(drv.env_get("name").unwrap_or(b""));
    entries.push((ev.s.name, Pos::NONE, name));
    let mut names = Vec::with_capacity(drv.outputs.len());
    for (name, out) in &drv.outputs {
        let w = output_string(ev, &sp, path_bytes, &drv.name, name, out, pos)?;
        entries.push((ev.sym(name.as_bytes()), Pos::NONE, w));
        names.push(ev.mk_string(name.as_bytes()));
    }
    let outputs_sym = syms(ev).outputs;
    let list = ev.mk_list(&names);
    entries.push((outputs_sym, Pos::NONE, list));
    let attrs = ev.mk_attrs(&mut entries, pos)?;
    let f = match ev.drv.imported_drv_fn {
        Some(f) => f,
        None => {
            let ir = ev.compile_internal(
                b"\xc2\xabimported-drv-to-derivation\xc2\xbb",
                IMPORTED_DRV_TO_DERIVATION,
            )?;
            let root = ev.root_env;
            let f = ev.eval(root, ir)?;
            ev.drv.imported_drv_fn = Some(f);
            f
        }
    };
    Ok(Some(ev.call1(f, attrs, pos)?))
}

/// Nix 2.36.0 src/libexpr/imported-drv-to-derivation.nix.
const IMPORTED_DRV_TO_DERIVATION: &[u8] = b"attrs@{ drvPath, outputs, name, ... }:
let
  commonAttrs = (builtins.listToAttrs outputsList) // {
    all = map (x: x.value) outputsList;
    inherit drvPath name;
    type = \"derivation\";
  };
  outputToAttrListElement = outputName: {
    name = outputName;
    value = commonAttrs // {
      outPath = builtins.getAttr outputName attrs;
      inherit outputName;
    };
  };
  outputsList = map outputToAttrListElement outputs;
in
(builtins.head outputsList).value
";

#[cfg(test)]
mod tests {
    use super::*;

    /// The reference values come from nix 2.35pre, `--extra-experimental-features
    /// 'ca-derivations dynamic-derivations'`, over
    ///   producer = name: derivation { inherit name; system = "x86_64-linux";
    ///     builder = "/bin/sh"; args = [ "-c" "echo done > $out" ];
    ///     __contentAddressed = true; outputHashMode = "text"; outputHashAlgo = "sha256"; };
    ///   one = builtins.outputOf (producer "p.drv").outPath "out";
    ///   two = builtins.outputOf (builtins.outputOf (producer "q.drv.drv").outPath "out") "out";
    #[test]
    fn a_dynamic_output_renders_the_placeholder_nix_renders() {
        let p = StorePath::parse("/nix/store/y86qixskwxs9z8i9gbd9x06h3q0hy1ji-p.drv.drv").unwrap();
        let h = unknown_derivation(&unknown_ca_output(&p, "p.drv", "out"), "out");
        assert_eq!(
            render_placeholder(&h),
            "/1k5662fdf252qa1rsrq0s5xc0w9a9wb1qsgzfk2i9zhx4as0qf76"
        );

        // one more layer: the output of the derivation that output is
        let q =
            StorePath::parse("/nix/store/czdvshq1r2b3acsxv0r6jmrr3jg302mq-q.drv.drv.drv").unwrap();
        let mut h = unknown_ca_output(&q, "q.drv.drv", "out");
        for _ in 0..2 {
            h = unknown_derivation(&h, "out");
        }
        assert_eq!(
            render_placeholder(&h),
            "/16v25j0s9i1rfcgz7lcr8hlsh14m83b35f0c63lkgcpwj9nj4c9s"
        );
    }

    #[test]
    fn a_derivation_made_again_keeps_its_rendered_text() {
        let state = DrvState::new(false, false, false, None, true);
        let p = StorePath::parse("/nix/store/y86qixskwxs9z8i9gbd9x06h3q0hy1ji-p.drv").unwrap();
        let info = |aterm: Option<&[u8]>| DrvInfo {
            outputs: BTreeSet::new(),
            references: BTreeSet::new(),
            aterm: aterm.map(|a| Arc::new(a.to_vec())),
            drv: None,
            pos: None,
            attr: None,
            source: None,
        };
        state.record_created(p.clone(), info(None));
        assert_eq!(state.aterm(&p), None);
        state.record_created(p.clone(), info(Some(b"Derive(...)")));
        state.record_created(p.clone(), info(None));
        assert_eq!(
            state.aterm(&p).as_deref().map(Vec::as_slice),
            Some(&b"Derive(...)"[..])
        );
    }

    /// `hashPlaceholder` is the env value of a floating output and is not the
    /// same function; a mix-up would move every CA drvPath.
    #[test]
    fn the_two_placeholders_are_not_the_same() {
        let p = StorePath::parse("/nix/store/y86qixskwxs9z8i9gbd9x06h3q0hy1ji-p.drv.drv").unwrap();
        assert_ne!(
            downstream_placeholder(&p, "p.drv", "out"),
            hash_placeholder("out")
        );
    }
}
