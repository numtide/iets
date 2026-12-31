//! `builtins.fetchTree` for locked inputs (fetchTree.cc, fetchers.cc). The
//! attrs from the evaluator become a `source::SourceRef`, which resolves to
//! a tree. The result attrset mirrors `emitTreeAttrs`. A `path` input is a
//! virtual copy of the local directory, like the root tree. Every other
//! input is locked, and `crate::source` fetches it.

use std::path::Path;

use crate::builtins::{fetch_git, paths, store_hooks};
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::flake::{self, flakeref};
use crate::lint::purity::{self, tree_level};
use crate::lint::{Level, LintId};
use crate::runtime::{AttrsObj, Ctx, Kind as ValueKind, Taint, Value, Word};
use crate::source::{
    self, AttrVal, Attrs, LazyKind, SourceRef, Tree, attrs_to_json, bool_attr, int_attr,
    last_modified_date, parse_nar_hash, scm, str_attr, to_url,
};
use crate::store::hash::{Hash, HashAlgo};
use crate::store::path::{IngestionMethod, StorePath, check_name, split_store_path};
use crate::syntax::symbol::Sym;
use crate::{print, provenance, sys, trace, treestore};

/// The input a URL argument of `fetchTree` names (fetchers.cc:Input::fromURL).
fn url_attrs(ev: &mut Evaluator, w: Word, pos: Pos) -> EvalResult<Attrs> {
    let what = "while evaluating the first argument passed to the fetcher";
    let url = String::from_utf8_lossy(ev.force_string_no_ctx(w, pos, what)?).into_owned();
    match flakeref::parse(&url) {
        Ok(p) if url.contains(':') => Ok(p.input),
        Ok(_) => bail!(ErrorKind::Eval, pos, "'{url}' doesn't have a scheme"),
        Err(e) => Err(flake::eval_error(e, pos)),
    }
}

/// The attrs `fetchTree` accepts: strings and paths, booleans, non-negative
/// integers (fetchTree.cc).
fn collect_attrs(ev: &mut Evaluator, w: Word, pos: Pos) -> EvalResult<Attrs> {
    let w = ev.force(w)?;
    let Some(a) = w.as_attrs() else {
        return url_attrs(ev, w, pos);
    };
    let Some(ty) = a.get(ev.s.type_) else {
        bail!(
            ErrorKind::Eval,
            pos,
            "argument 'type' is missing in call to 'fetchTree'"
        );
    };
    ev.force_string_no_ctx(
        ty.cell.get(),
        ty.pos,
        "while evaluating the `type` argument passed to 'fetchTree'",
    )?;
    let out = input_attrs(ev, a, "fetchTree", pos)?;
    if out.contains_key("name") {
        bail!(
            ErrorKind::Eval,
            pos,
            "argument 'name' isn\u{2019}t supported in call to 'fetchTree'"
        );
    }
    // refused before any check reads the hash
    if let Some(v) = out.get("narHash")
        && !matches!(v, AttrVal::Str(_))
    {
        bail!(
            ErrorKind::Eval,
            pos,
            "input attribute 'narHash' is not a string {}",
            attrs_to_json(&out)
        );
    }
    Ok(out)
}

/// The attribute set of a call to `fetcher` as input attributes.
pub(super) fn input_attrs(
    ev: &mut Evaluator,
    a: &AttrsObj,
    fetcher: &str,
    pos: Pos,
) -> EvalResult<Attrs> {
    let mut out = Attrs::new();
    for attr in a.iter() {
        let name = String::from_utf8_lossy(ev.interner.name(attr.sym)).into_owned();
        if name == "__final" {
            continue;
        }
        let v = ev.force(attr.cell.get())?;
        // fetchTree.cc passes the keys on as JSON
        if name == "publicKeys" {
            let (mut out_json, mut ctx) = (Vec::new(), Vec::new());
            print::print_json(ev, v, &mut out_json, &mut ctx, true, pos)?;
            let json = String::from_utf8_lossy(&out_json).into_owned();
            out.insert(name, AttrVal::Str(json));
            continue;
        }
        let val = match v.view() {
            Value::String(s) => AttrVal::Str(String::from_utf8_lossy(s.bytes).into_owned()),
            Value::Path(p) => AttrVal::Str(String::from_utf8_lossy(p.path).into_owned()),
            Value::Bool(b) => AttrVal::Bool(b),
            Value::Int(n) if n >= 0 => AttrVal::Int(n as u64),
            Value::Int(n) => bail!(
                ErrorKind::Eval,
                pos,
                "negative value given for '{fetcher}' argument '{name}': {n}"
            ),
            _ => bail!(
                ErrorKind::Type,
                pos,
                "argument '{name}' to '{fetcher}' is {} while a string, Boolean or integer is expected",
                v.value_type().name()
            ),
        };
        out.insert(name, val);
    }
    Ok(out)
}

/// fetchTree.cc:fetchTree: a pure evaluation refuses an input that is not
/// locked (a `narHash` for `path`, `tarball` and `file`, a `rev` for the rest). The
/// message names the input the way `Input::to_string` does
/// (`flakeref::attrs_to_string`); for `git` (fetchTree adds `?shallow=1`) and
/// what iets cannot show, it is unsupported and classic mode falls back.
fn check_locked(attrs: &Attrs, pos: Pos) -> EvalResult<()> {
    let ty = str_attr(attrs, "type").unwrap_or("");
    let locked = match ty {
        "path" | "tarball" | "file" => attrs.contains_key("narHash"),
        _ => attrs.contains_key("rev"),
    };
    if locked {
        return Ok(());
    }
    // fetchTree.cc only warns on a `narHash`
    let shown = match ty {
        _ if attrs.contains_key("narHash") => None,
        "path" | "tarball" | "file" | "github" | "gitlab" | "sourcehut" => {
            flakeref::attrs_to_string(attrs.clone()).ok()
        }
        _ => None,
    };
    match shown {
        Some(s) => bail!(
            ErrorKind::Eval,
            pos,
            "in pure evaluation mode, 'fetchTree' doesn't fetch unlocked input '{s}'"
        ),
        None => {
            let detail = str_attr(attrs, "url")
                .map(str::to_owned)
                .or_else(|| flakeref::attrs_to_string(attrs.clone()).ok())
                .map(|s| format!(" '{s}'"))
                .unwrap_or_default();
            bail!(
                ErrorKind::Unsupported,
                pos,
                "an unlocked '{ty}' input{detail} in pure evaluation mode is not supported"
            )
        }
    }
}

/// The NAR hash and the `lastModified` of a `path` input at the absolute
/// `path`, or `Err` with the hash of a tree that is not `expect`.
pub(crate) fn path_nar_hash(
    ev: &mut Evaluator,
    path: &str,
    expect: Option<&Hash>,
    pos: Pos,
) -> EvalResult<Result<(Hash, i64), Hash>> {
    // The store path a tree with the expected hash has is addressed by its
    // content, like a locked remote input. Any other local tree is a read.
    let locked = expect.and_then(|e| {
        let sp = treestore::store_path("source", e).ok()?;
        let (base, rest) = split_store_path(path.as_bytes())?;
        (rest.is_empty() && base == sp.base_name().as_bytes()).then_some((sp, *e))
    });
    let path = match locked {
        Some(_) => path.as_bytes().to_vec(),
        None => store_hooks::local_source(ev, path.as_bytes(), pos)?.0,
    };
    // path.cc:getAccessor takes such a path as it is and walks no tree, so
    // its lastModified is 0. Any other store tree's mtimes are all 1.
    let mtime = if locked.is_some() { 0 } else { 1 };
    Ok(match store_hooks::locate(ev, &path) {
        None => {
            if let Some((sp, hash)) = locked
                && source::valid_in_store(ev, &sp, IngestionMethod::Recursive, &hash)
            {
                ev.known.lock().entry(sp).or_default();
                return Ok(Ok((hash, mtime)));
            }
            source::path_tree(ev, &sys::path_from_internal(&path), expect, pos)?
        }
        Some(_) => {
            let sp = paths::add_path(
                ev,
                pos,
                b"source",
                &path,
                None,
                IngestionMethod::Recursive,
                None,
                None,
            )?;
            let nar = ev.known.origin(&sp).and_then(|o| o.nar);
            let hash = nar.expect("add_path records a recursive copy").0;
            match expect {
                Some(e) if *e != hash => Err(hash),
                _ => Ok((hash, mtime)),
            }
        }
    })
}

/// Mounts an unhashed, existing local `path` input lazily when it lies on the
/// real file system (not already inside a virtual store path). Returns
/// `Ok(None)` when the caller should fall through to [`path_nar_hash`] (for
/// virtual store paths or missing paths that need its exact error).
pub(crate) fn lazy_local_path(
    ev: &mut Evaluator,
    path: &str,
    pos: Pos,
) -> EvalResult<Option<Tree>> {
    let resolved = store_hooks::local_source(ev, path.as_bytes(), pos)?.0;
    if store_hooks::locate(ev, &resolved).is_some() {
        return Ok(None);
    }
    if ev.trace().stat_now(&resolved, false) == trace::Kind::Missing {
        return Ok(None);
    }
    source::lazy_path_source(ev, &sys::path_from_internal(&resolved), pos).map(Some)
}

pub fn fetch_tree(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    ev.demand_during_dump()?;
    purity::unhashed_fetch(ev, "fetchTree", args[0], pos)?;
    let from_url = ev.force(args[0])?.as_attrs().is_none();
    let mut attrs = collect_attrs(ev, args[0], pos)?;
    if ev.pure() {
        check_locked(&attrs, pos)?;
    }
    let ty = str_attr(&attrs, "type").unwrap_or("").to_string();
    if ty == "git" && !attrs.contains_key("narHash") {
        // fetchTree.cc defaults `shallow` to true for an attribute set
        // before it calls `checkURI`
        if !from_url {
            attrs.entry("shallow".into()).or_insert(AttrVal::Bool(true));
        }
        source::check_input_uri(ev, &attrs, pos)?;
    }
    let tree = match ty.as_str() {
        "path" => {
            let Some(path) = str_attr(&attrs, "path") else {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "fetchTree: 'path' attribute is missing"
                );
            };
            if !path.starts_with('/') {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "cannot fetch input '{}' because it uses a relative path",
                    to_url(&attrs)
                );
            }
            let exp = str_attr(&attrs, "narHash")
                .map(parse_nar_hash)
                .transpose()
                .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
            if exp.is_none()
                && let Some(mut tree) = lazy_local_path(ev, path, pos)?
            {
                for (k, v) in attrs {
                    tree.attrs.insert(k, v);
                }
                tree
            } else {
                let (hash, mtime) = match path_nar_hash(ev, path, exp.as_ref(), pos)? {
                    Ok(found) => found,
                    Err(hash) => {
                        let exp = exp.expect("only a narHash mismatches");
                        let msg = format!(
                            "NAR hash mismatch in input '{}', expected '{}' but got '{}'",
                            to_url(&attrs),
                            exp.to_sri(),
                            hash.to_sri()
                        );
                        let sym = ev.sym(b"narHash");
                        let at = ev
                            .force(args[0])?
                            .as_attrs()
                            .and_then(|a| a.get(sym))
                            .map(|a| a.pos);
                        let at = at.map(|p| {
                            provenance::describe_pos(ev, p).unwrap_or_else(|| ev.describe_pos(p))
                        });
                        return Err(Error::hash_mismatch(msg, &hash, at, pos));
                    }
                };
                attrs.insert("narHash".into(), AttrVal::Str(hash.to_sri()));
                attrs
                    .entry("lastModified".into())
                    .or_insert(AttrVal::Int(mtime.max(0) as u64));
                let path = treestore::store_path("source", &hash)
                    .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
                Tree {
                    path,
                    attrs,
                    subdir: String::new(),
                    counter: None,
                }
            }
        }
        "git" if !attrs.contains_key("narHash") => fetch_git::unhashed(ev, attrs, !from_url, pos)?,
        "github" | "gitlab" | "sourcehut" | "git" | "tarball" | "file" => {
            source::tree(ev, &SourceRef::Locked(attrs), pos)?
        }
        other => bail!(
            ErrorKind::Unsupported,
            pos,
            "fetchTree input type '{other}' is not supported"
        ),
    };
    let name = str_attr(&tree.attrs, "narHash").and_then(|h| ev.input_names.get(h));
    if let Some(name) = &name {
        ev.known.name_flake(&tree.path, name.clone());
    }
    let source = name.map(|n| format!("inputs.{n}"));
    emit_tree_attrs(ev, &tree, source.as_deref(), pos)
}

/// fetchTree.cc:fetch for `builtins.fetchTarball`: with a `sha256` the store
/// path is known before the download, so it is the same fetch as a locked
/// `tarball` input. Without one, an impure evaluation downloads the archive
/// to learn the path.
pub fn fetch_tarball_builtin(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    purity::unhashed_fetch(ev, "fetchTarball", args[0], pos)?;
    let FetchArgs {
        url, sha256, name, ..
    } = fetch_args(ev, args[0], "fetchTarball", pos)?;
    let name = name.unwrap_or_else(|| "source".into());
    let url = match url.strip_prefix("channel:") {
        Some(c) => format!("https://channels.nixos.org/{c}/nixexprs.tar.xz"),
        None => url,
    };
    if ev.pure() && sha256.is_none() {
        bail!(
            ErrorKind::Eval,
            pos,
            "in pure evaluation mode, 'fetchTarball' requires a 'sha256' argument"
        );
    }
    if sha256.is_none() {
        let sp = source::fetch_tarball_unhashed(ev, &url, &name, pos)?;
        return Ok(paths::store_path_string(ev, &sp));
    }
    source::check_uri(ev, &url, pos)?;
    let Some(hash) = sha256
        .filter(|h| !h.is_empty())
        .and_then(|h| Hash::parse_any(&h, Some(HashAlgo::Sha256)).ok())
    else {
        ev.trace().mark_uncacheable();
        bail!(
            ErrorKind::Unsupported,
            pos,
            "builtins.fetchTarball without a sha256 is not supported"
        );
    };
    // not `source::tree`: `fetchTarball` names the entry itself, and the
    // input store's entry names are what an upload looks up
    let sp = treestore::store_path(&name, &hash)
        .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))?;
    let attrs = Attrs::from([
        ("type".into(), AttrVal::Str("tarball".into())),
        ("url".into(), AttrVal::Str(url)),
        ("narHash".into(), AttrVal::Str(hash.to_sri())),
    ]);
    source::ensure_readable(ev, &sp, &hash, &attrs, pos)?;
    Ok(paths::store_path_string(ev, &sp))
}

/// What primops/fetchTree.cc:fetch reads from its argument: a URL string, or
/// a set of `url`, `sha256` and `name`.
struct FetchArgs {
    url: String,
    sha256: Option<String>,
    /// `Some` when the set has a `name`, even an empty one.
    name: Option<String>,
    /// The argument was a set, not a URL string.
    attrs: bool,
}

fn fetch_args(ev: &mut Evaluator, arg: Word, who: &str, pos: Pos) -> EvalResult<FetchArgs> {
    ev.demand_during_dump()?;
    let w = ev.force(arg)?;
    let (mut url, mut sha256, mut name) = (None, None, None);
    let Some(a) = w.as_attrs() else {
        let v = ev.force_string_no_ctx(w, pos, "while evaluating the url we should fetch")?;
        return Ok(FetchArgs {
            url: String::from_utf8_lossy(v).into_owned(),
            sha256,
            name,
            attrs: false,
        });
    };
    for attr in a.iter() {
        let n = String::from_utf8_lossy(ev.interner.name(attr.sym)).into_owned();
        let what = match n.as_str() {
            "url" => "while evaluating the url we should fetch",
            "sha256" => "while evaluating the sha256 of the content we should fetch",
            "name" => "while evaluating the name of the content we should fetch",
            _ => bail!(
                ErrorKind::Eval,
                pos,
                "unsupported argument '{n}' to '{who}'"
            ),
        };
        let v = ev.force_string_no_ctx(attr.cell.get(), pos, what)?;
        let v = String::from_utf8_lossy(v).into_owned();
        match n.as_str() {
            "url" => url = Some(v),
            "sha256" => sha256 = Some(v),
            _ => name = Some(v),
        }
    }
    let Some(url) = url else {
        bail!(ErrorKind::Eval, pos, "'url' argument required");
    };
    Ok(FetchArgs {
        url,
        sha256,
        name,
        attrs: true,
    })
}

/// primops/fetchTree.cc:fetch for `builtins.fetchurl`: the file at the URL as
/// a flat fixed output (`source::fetch_file`). Only a pure evaluation requires
/// the `sha256`.
pub fn fetchurl_builtin(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    purity::unhashed_fetch(ev, "fetchurl", args[0], pos)?;
    let a = fetch_args(ev, args[0], "fetchurl", pos)?;
    let name = match a.name.as_deref() {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => url_base_name(&a.url).to_string(),
    };
    if let Err(e) = check_name(&name) {
        let fix = if a.name.is_some() {
            "Please change the value for the 'name' attribute passed to 'fetchurl', so that it can create a valid store path."
        } else if a.attrs {
            "Please add a valid 'name' attribute to the argument for 'fetchurl', so that it can create a valid store path."
        } else {
            // the two spaces are Nix's
            "Please pass an attribute set with 'url' and 'name' attributes to 'fetchurl',  so that it can create a valid store path."
        };
        bail!(
            ErrorKind::Eval,
            pos,
            "invalid store path name when fetching URL '{}': {}. {fix}",
            a.url,
            e.0
        );
    }
    let expected = match a.sha256 {
        Some(sha256) => Some(paths::parse_sha256_allow_empty(sha256.as_bytes(), pos)?),
        None if ev.pure() => {
            let fix = format!(
                "run 'iets prefetch {}' and pass the hash as 'sha256'",
                a.url
            );
            let msg = format!("'fetchurl' requires a 'sha256' argument: {fix}");
            let mut e = Error::new(ErrorKind::Eval, msg, pos);
            e.hint = Some(fix);
            return Err(Box::new(e));
        }
        None => None,
    };
    let sp = source::fetch_file(ev, &a.url, &name, expected, pos)?;
    Ok(paths::store_path_string(ev, &sp))
}

/// util.cc:baseNameOf: the last component, past one trailing `/`.
fn url_base_name(url: &str) -> &str {
    let url = url.strip_suffix('/').unwrap_or(url);
    url.rsplit('/').next().unwrap_or(url)
}

const COUNT: &str = "revCountRaw";
const LAZY_OUT_PATH: &str = "lazyOutPathRaw";
const LAZY_NAR_HASH: &str = "lazyNarHashRaw";
const LAZY_LAST_MODIFIED: &str = "lazyLastModifiedRaw";
const LAZY_LAST_MODIFIED_DATE: &str = "lazyLastModifiedDateRaw";
const LAZY_SOURCE_INFO: &str = "lazySourceInfoRaw";

fn parse_mount(ev: &mut Evaluator, w: Word, pos: Pos) -> EvalResult<StorePath> {
    let s = ev.force_string(w, pos, "")?;
    let base = str::from_utf8(s.bytes)
        .map_err(|_| Error::boxed(ErrorKind::Eval, "iets: invalid lazy root path", pos))?;
    StorePath::from_base_name(base).map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), pos))
}

fn meta_string(ev: &mut Evaluator, source: Option<&[u8]>, name: &[u8], v: &str) -> Word {
    match source {
        Some(s) => {
            let m = ev.arena.alloc_concat(&[s, b".", name]);
            ev.arena
                .mk_string_ctx(v.as_bytes(), &[Ctx::Impure(Taint::Meta(m))])
        }
        None => ev.mk_string(v.as_bytes()),
    }
}

fn lazy_out_path(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    let mount = parse_mount(ev, args[0], pos)?;
    let hashed = source::force_lazy_root(ev, &mount, pos)?;
    Ok(paths::store_path_string(ev, &hashed.path))
}

fn lazy_nar_hash(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    let mount = parse_mount(ev, args[0], pos)?;
    let source = args[1].as_string().map(|s| s.bytes);
    let hashed = source::force_lazy_root(ev, &mount, pos)?;
    Ok(meta_string(ev, source, b"narHash", &hashed.hash.to_sri()))
}

fn lazy_last_modified(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    let mount = parse_mount(ev, args[0], pos)?;
    let hashed = source::force_lazy_root(ev, &mount, pos)?;
    Ok(ev.mk_int(hashed.mtime.unwrap_or(0).max(0)))
}

fn lazy_last_modified_date(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    let mount = parse_mount(ev, args[0], pos)?;
    let source = args[1].as_string().map(|s| s.bytes);
    let hashed = source::force_lazy_root(ev, &mount, pos)?;
    let date = last_modified_date(hashed.mtime.unwrap_or(0).max(0));
    Ok(meta_string(ev, source, b"lastModifiedDate", &date))
}

fn lazy_source_info(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    let mount = parse_mount(ev, args[0], pos)?;
    let source = args[1]
        .as_string()
        .map(|s| String::from_utf8_lossy(s.bytes).into_owned());
    let tree = source::lazy_tree_with_meta(ev, &mount, pos)?;
    emit_tree_attrs(ev, &tree, source.as_deref(), pos)
}

/// Like [`emit_tree_attrs`], returning a thunk when `tree` is a lazy tracked
/// root that came without its SCM metadata.
pub(crate) fn emit_lazy_tree_attrs(
    ev: &mut Evaluator,
    tree: &Tree,
    source: Option<&str>,
    pos: Pos,
) -> EvalResult<Word> {
    if source::lacks_meta(ev, tree) {
        let mount = ev.mk_string(tree.path.base_name().as_bytes());
        let name = source.map_or(Word::NULL, |s| ev.mk_string(s.as_bytes()));
        let sym = ev.sym(LAZY_SOURCE_INFO.as_bytes());
        let op = ev
            .arena
            .mk_primop(LAZY_SOURCE_INFO, 2, lazy_source_info, sym);
        return Ok(ev.arena.mk_thunk_app2(op, mount, name));
    }
    emit_tree_attrs(ev, tree, source, pos)
}

/// `f` is the function of the thunk that `emit_tree_attrs` makes for
/// `revCount`. No builtin has the name, so no expression can make one.
pub fn is_count(f: Word) -> bool {
    !f.is_thunk() && matches!(f.view(), Value::PrimOp(op) if op.name == COUNT)
}

/// If `w` is an unforced lazy `outPath` thunk produced by [`emit_tree_attrs`],
/// returns its virtual mount path without hashing the root. Only read-only
/// consumers that never return the path string to Nix may call this.
pub(crate) fn lazy_out_path_mount(ev: &Evaluator, w: Word) -> Option<Vec<u8>> {
    if !w.is_thunk() || w.thunk_kind() != ValueKind::ThunkApp {
        return None;
    }
    let t = w.as_thunk_app();
    // `code` before `state`: a force claims `state` first and writes the value
    // into `code` after, so an unforced `state` proves `f` is the function.
    let (f, arg) = (t.code.get(), t.state.get());
    if !w.thunk_unforced(arg)
        || f.is_thunk()
        || !matches!(f.view(), Value::PrimOp(op) if op.name == LAZY_OUT_PATH)
    {
        return None;
    }
    let base = str::from_utf8(arg.as_string()?.bytes).ok()?;
    let sp = StorePath::from_base_name(base).ok()?;
    ev.known.lazy(&sp)?;
    Some(sp.to_full_string().into_bytes())
}

/// Like [`lazy_out_path_mount`], also matching an already-forced attribute set
/// without `__toString` whose `outPath` is an unforced lazy `outPath` thunk.
pub(crate) fn lazy_read_mount(ev: &Evaluator, w: Word) -> Option<Vec<u8>> {
    if let Some(p) = lazy_out_path_mount(ev, w) {
        return Some(p);
    }
    if !w.is_thunk()
        && let Value::Attrs(a) = w.view()
        && a.get(ev.s.to_string).is_none()
        && let Some(out) = a.get(ev.s.out_path)
    {
        return lazy_out_path_mount(ev, out.cell.get());
    }
    None
}

/// `revCount` is a thunk over this, so the SCM counts and `rev-count` reports
/// only when the evaluation reads the value, as in Nix 2.35
/// (fetchTree.cc:emitLazyAttrThunk).
/// `args[0]` is the name of the tree when the lint is on for it. `args[1]` is
/// the count when the lock holds it, else the name of the SCM, the root and
/// the revision.
fn rev_count(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    if let Some(tree) = args[0].as_string() {
        purity::rev_count(ev, &String::from_utf8_lossy(tree.bytes), pos)?;
    }
    if args[1].as_int().is_some() {
        return Ok(args[1]);
    }
    let mut of = Vec::with_capacity(3);
    for c in ev.force_list(args[1], pos, "")?.cells() {
        let s = ev.force_string(c.get(), pos, "")?;
        of.push(String::from_utf8_lossy(s.bytes).into_owned());
    }
    let scm = of.first().and_then(|n| scm::named(n));
    let (Some(scm), [_, root, rev]) = (scm, of.as_slice()) else {
        bail!(ErrorKind::Eval, pos, "iets: revCount of an unknown tree");
    };
    let n = scm::rev_count(ev.trace(), scm, Path::new(root), rev)
        .map_err(|e| Error::boxed(ErrorKind::Io, e, pos))?;
    Ok(ev.mk_int(n as i64))
}

/// fetchTree.cc:emitTreeAttrs with `emptyRevFallback = false`; `forceDirty`
/// is expressed by the caller leaving out `rev`/`revCount`. `source` names
/// the tree (`self`, `inputs.<node>`). Each string that changes with the
/// tree gets the mark `tree-meta-in-drv` reads, and `revCount` is a thunk
/// that reports `rev-count`, when the lint is on for the tree.
pub fn emit_tree_attrs(
    ev: &mut Evaluator,
    tree: &Tree,
    source: Option<&str>,
    pos: Pos,
) -> EvalResult<Word> {
    let (sp, a) = (&tree.path, &tree.attrs);
    let lazy = ev.known.lazy(sp);
    let mut entries: Vec<(Sym, Pos, Word)> = Vec::with_capacity(10);
    let counted = source.filter(|s| tree_level(ev, LintId::RevCount, s) != Level::Off);
    let source = source.filter(|s| tree_level(ev, LintId::TreeMetaInDrv, s) != Level::Off);
    let mount_word = lazy
        .as_ref()
        .map(|_| ev.mk_string(sp.base_name().as_bytes()));
    let source_word = source.map_or(Word::NULL, |s| ev.mk_string(s.as_bytes()));
    let out_path = match mount_word {
        Some(mount) => {
            let sym = ev.sym(LAZY_OUT_PATH.as_bytes());
            let op = ev.arena.mk_primop(LAZY_OUT_PATH, 1, lazy_out_path, sym);
            ev.arena.mk_thunk_app(op, mount)
        }
        None => paths::store_path_string(ev, sp),
    };
    entries.push((ev.s.out_path, pos, out_path));
    let push_str =
        |ev: &mut Evaluator, entries: &mut Vec<(Sym, Pos, Word)>, name: &[u8], v: &str| {
            let w = meta_string(ev, source.map(str::as_bytes), name, v);
            entries.push((ev.sym(name), pos, w));
        };
    if let Some(h) = str_attr(a, "narHash") {
        push_str(ev, &mut entries, b"narHash", h);
    } else if let Some(mount) = mount_word {
        let sym = ev.sym(LAZY_NAR_HASH.as_bytes());
        let op = ev.arena.mk_primop(LAZY_NAR_HASH, 2, lazy_nar_hash, sym);
        let w = ev.arena.mk_thunk_app2(op, mount, source_word);
        entries.push((ev.sym(b"narHash"), pos, w));
    }
    if let Some(rev) = str_attr(a, "rev") {
        push_str(ev, &mut entries, b"rev", rev);
        push_str(ev, &mut entries, b"shortRev", &rev[..rev.len().min(7)]);
    }
    if let Some(d) = str_attr(a, "dirtyRev") {
        push_str(ev, &mut entries, b"dirtyRev", d);
        push_str(
            ev,
            &mut entries,
            b"dirtyShortRev",
            str_attr(a, "dirtyShortRev").unwrap_or(""),
        );
    }
    if let Some(t) = int_attr(a, "lastModified") {
        push_str(
            ev,
            &mut entries,
            b"lastModifiedDate",
            &last_modified_date(t as i64),
        );
        let w = ev.mk_int(t as i64);
        entries.push((ev.sym(b"lastModified"), pos, w));
    } else if let (Some(mount), Some(lazy)) = (mount_word, &lazy)
        && matches!(lazy.kind, LazyKind::Path)
    {
        let date_sym = ev.sym(LAZY_LAST_MODIFIED_DATE.as_bytes());
        let date_op = ev.arena.mk_primop(
            LAZY_LAST_MODIFIED_DATE,
            2,
            lazy_last_modified_date,
            date_sym,
        );
        let date_w = ev.arena.mk_thunk_app2(date_op, mount, source_word);
        entries.push((ev.sym(b"lastModifiedDate"), pos, date_w));
        let lm_sym = ev.sym(LAZY_LAST_MODIFIED.as_bytes());
        let lm_op = ev
            .arena
            .mk_primop(LAZY_LAST_MODIFIED, 1, lazy_last_modified, lm_sym);
        let lm_w = ev.arena.mk_thunk_app(lm_op, mount);
        entries.push((ev.sym(b"lastModified"), pos, lm_w));
    }
    let of = match (&tree.counter, tree.rev()) {
        (Some((scm, root)), Some(rev)) => {
            let root = root.to_string_lossy();
            let of = [scm.name(), &root, rev].map(|s| ev.mk_string(s.as_bytes()));
            Some(ev.mk_list(&of))
        }
        _ => int_attr(a, "revCount").map(|n| ev.mk_int(n as i64)),
    };
    if let Some(mut w) = of {
        if tree.counter.is_some() || counted.is_some() {
            let name = counted.map_or(Word::NULL, |s| ev.mk_string(s.as_bytes()));
            let count_sym = ev.sym(COUNT.as_bytes());
            let op = ev.arena.mk_primop(COUNT, 2, rev_count, count_sym);
            w = ev.arena.mk_thunk_app2(op, name, w);
        }
        entries.push((ev.sym(b"revCount"), pos, w));
    }
    if str_attr(a, "type") == Some("git") {
        let w = Word::from_bool(bool_attr(a, "submodules").unwrap_or(false));
        entries.push((ev.sym(b"submodules"), pos, w));
    }
    ev.mk_attrs(&mut entries, pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile::cache::{deserialize, serialize};
    use crate::eval::EvalConfig;
    use crate::lint::Config;
    use crate::lint::allow::Allows;
    use crate::session::Session;
    use crate::store::path::StorePath;
    use rstest::rstest;

    fn tree(ev: &mut Evaluator, source: &str) -> Word {
        let path = StorePath::parse("/nix/store/00000000000000000000000000000000-source").unwrap();
        let attrs = Attrs::from([
            ("narHash".into(), AttrVal::Str("sha256-x".into())),
            ("rev".into(), AttrVal::Str("a".repeat(40))),
            ("lastModified".into(), AttrVal::Int(86400)),
            ("revCount".into(), AttrVal::Int(7)),
        ]);
        let tree = Tree {
            path,
            attrs,
            subdir: String::new(),
            counter: None,
        };
        emit_tree_attrs(ev, &tree, Some(source), Pos::NONE).unwrap()
    }

    /// `f tree` as a string: its bytes and the names of its marks.
    fn marks(ev: &mut Evaluator, tree: Word, f: &str) -> (String, Vec<String>) {
        let f = ev.eval_string(f, b"/").unwrap();
        let v = ev.apply(f, &[tree], Pos::NONE).unwrap();
        let s = ev.force_string(v, Pos::NONE, "").unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let names = s.ctx.iter().map(|c| match c {
            Ctx::Impure(Taint::Meta(m)) => text(m),
            other => panic!("{f:?}: {other:?}"),
        });
        (text(s.bytes), names.collect())
    }

    #[test]
    fn the_mark_follows_the_string_like_store_context() {
        let mut ev = Evaluator::new();
        let t = tree(&mut ev, "self");
        for (f, want) in [
            ("t: t.rev", "self.rev"),
            ("t: t.narHash", "self.narHash"),
            (
                "t: builtins.substring 0 8 t.lastModifiedDate",
                "self.lastModifiedDate",
            ),
            ("t: \"v\" + t.shortRev", "self.shortRev"),
            ("t: \"1.0-${t.shortRev}\"", "self.shortRev"),
            (
                "t: builtins.concatStringsSep \".\" [ \"1\" t.shortRev ]",
                "self.shortRev",
            ),
            ("t: toString t.rev", "self.rev"),
            ("t: toString [ 1 t.rev ]", "self.rev"),
            (
                "t: builtins.replaceStrings [ \"a\" ] [ \"b\" ] t.rev",
                "self.rev",
            ),
            ("t: builtins.toJSON { r = t.rev; }", "self.rev"),
        ] {
            assert_eq!(marks(&mut ev, t, f).1, [want], "{f}");
        }
        let both = marks(&mut ev, t, "t: t.shortRev + t.narHash").1;
        assert_eq!(both, ["self.narHash", "self.shortRev"]);
        let none: [&str; 0] = [];
        for f in [
            "t: builtins.unsafeDiscardStringContext t.rev",
            // an integer holds no context: docs/reference/lints.md, Limits
            "t: toString t.lastModified",
            "t: toString t.revCount",
        ] {
            assert_eq!(marks(&mut ev, t, f).1, none, "{f}");
        }
    }

    #[test]
    fn nix_sees_no_mark() {
        let mut ev = Evaluator::new();
        let t = tree(&mut ev, "self");
        let f = "t: builtins.toJSON [
          (builtins.getContext t.rev) (builtins.hasContext t.rev)
          (t.rev == builtins.unsafeDiscardStringContext t.rev)
          (builtins.toJSON t.shortRev) { ${t.shortRev} = 1; }
          (builtins.match \"(a+)\" t.rev != null) (builtins.stringLength t.rev)
          t.lastModifiedDate
        ]";
        assert_eq!(
            marks(&mut ev, t, f).0,
            r#"[{},false,true,"\"aaaaaaa\"",{"aaaaaaa":1},true,40,"19700102000000"]"#
        );
    }

    #[test]
    fn the_tree_decides_the_level() {
        let marked = |cfg: Config, source: &str| {
            let mut ev = EvalConfig::new().lints(cfg).build();
            let t = tree(&mut ev, source);
            !marks(&mut ev, t, "t: t.rev").1.is_empty()
        };
        assert!(marked(Config::default(), "self"));
        assert!(!marked(Config::default(), "inputs.nixpkgs"));
        assert!(!marked(
            toml("[lint]\ntree-meta-in-drv = \"off\"\n"),
            "self"
        ));
        let input = "[lint]\ntree-meta-in-drv = \"off\"\n[lint.inputs.nixpkgs]\ntree-meta-in-drv = \"warn\"\n";
        assert!(marked(toml(input), "inputs.nixpkgs"));
        assert!(!marked(toml(input), "inputs.other"));
        assert!(!marked(toml(input), "self"));
        assert!(marked(toml("[lint]\nscope = \"all\"\n"), "inputs.nixpkgs"));
        let family = "[lint.inputs.nixpkgs]\n\"family:purity\" = \"error\"\n";
        assert!(marked(toml(family), "inputs.nixpkgs"));
    }

    fn toml(text: &str) -> Config {
        let mut c = Config::default();
        c.apply_toml(text, Path::new("/r/iets.toml")).unwrap();
        c
    }

    /// The findings of `rev-count`: the tree, then the line and the column
    /// of the site when the finding has one.
    fn found(ev: &Evaluator) -> Vec<String> {
        let text = |r: String| {
            let r = serde_json::from_str::<serde_json::Value>(&r).unwrap();
            let tree = r["raw_msg"].as_str()?.split(".revCount' is").next()?;
            let tree = tree.strip_prefix("[rev-count] '")?;
            Some(match r["line"].as_u64() {
                Some(line) => format!("{tree} {line}:{}", r["column"]),
                None => tree.to_string(),
            })
        };
        ev.lints.records().into_iter().filter_map(text).collect()
    }

    /// `found` after `f` read each tree of `sources`.
    fn reads(cfg: Config, sources: &[&str], f: &str) -> Vec<String> {
        let session = Session::new();
        let _entered = session.enter();
        let mut ev = EvalConfig::new().lints(cfg).build();
        for s in sources {
            let t = tree(&mut ev, s);
            let f = ev.eval_string(f, b"/").unwrap();
            let v = ev.apply(f, &[t], Pos::NONE).unwrap();
            assert_eq!(ev.force(v).unwrap().as_int(), Some(14), "{s}: {f:?}");
        }
        found(&ev)
    }

    #[test]
    fn a_read_of_the_count_is_one_finding_for_each_tree() {
        let twice = "t: t.revCount + t.revCount";
        let names = "t: if t ? revCount && builtins.elem \"revCount\" (builtins.attrNames t) then 14 else 0";
        let unused = "t: let n = t.revCount; in { inherit (t) revCount; v = 14; }.v";
        let trees = ["self", "inputs.a", "inputs.b"];
        assert_eq!(reads(Config::default(), &trees, twice), ["self 1:4"]);
        let again = ["self", "self"];
        assert_eq!(reads(Config::default(), &again, twice), ["self 1:4"]);
        assert!(reads(Config::default(), &trees, names).is_empty());
        assert!(reads(Config::default(), &trees, unused).is_empty());
        let off =
            toml("[lint]\nrev-count = \"off\"\n[lint.inputs.b]\n\"family:purity\" = \"warn\"\n");
        assert_eq!(reads(off, &trees, twice), ["inputs.b 1:4"]);
        let all = toml("[lint]\nscope = \"all\"\n");
        assert_eq!(
            reads(all, &trees, twice),
            ["self 1:4", "inputs.a 1:4", "inputs.b 1:4"]
        );

        let mut ev = EvalConfig::new()
            .lints(toml("[lint]\nrev-count = \"error\"\n"))
            .build();
        let t = tree(&mut ev, "self");
        let f = "t: [ (builtins.tryEval t.revCount).value (builtins.tryEval (with t; revCount)).value ]";
        let f = ev.eval_string(f, b"/").unwrap();
        let l = ev.apply(f, &[t], Pos::NONE).unwrap();
        for c in ev.force_list(l, Pos::NONE, "").unwrap().cells() {
            let e = ev.force(c.get()).err().unwrap();
            assert_eq!(e.kind, ErrorKind::Lint);
            assert!(
                e.msg
                    .starts_with("[rev-count] 'self.revCount' is deprecated")
            );
        }
    }

    #[rstest]
    #[case("t: t.revCount * 2", "1:4")]
    #[case("t: (t.revCount or 0) * 2", "1:5")]
    #[case("t: { inherit (t) revCount; }.revCount * 2", "1:18")]
    #[case("t: (let inherit (t) revCount; in revCount) * 2", "1:21")]
    #[case("t: (rec { inherit (t) revCount; n = revCount * 2; }).n", "1:23")]
    #[case("t: { sourceInfo = t; }.sourceInfo.revCount * 2", "1:4")]
    #[case("t: t.\"revCount\" * 2", "1:4")]
    #[case("t: t.${\"revCount\"} * 2", "1:4")]
    #[case("t: (let s = t; in s.revCount) * 2", "1:19")]
    #[case("t: ({ self, ... }: self.revCount) { self = t; } * 2", "1:20")]
    #[case("t: ({ a = 1; } // t).revCount * 2", "1:4")]
    #[case("t: builtins.getAttr \"revCount\" t * 2", "1:4")]
    #[case("t: builtins.getAttr (\"rev\" + \"Count\") t * 2", "1:4")]
    #[case("t:\n  let n = t.revCount; in n + n", "2:11")]
    fn a_selection_of_the_count_is_the_site(#[case] f: &str, #[case] site: &str) {
        let found = reads(Config::default(), &["self"], f);
        assert_eq!(found, [format!("self {site}")]);
    }

    #[rstest]
    #[case("t: t.${\"rev\" + \"Count\"} * 2")]
    #[case("t: (with t; revCount) * 2")]
    #[case("t: ({ revCount, ... }: revCount * 2) t")]
    #[case(
        "t: builtins.elemAt (builtins.attrValues (builtins.intersectAttrs { revCount = 1; } t)) 0 * 2"
    )]
    #[case(
        "t: (builtins.fromJSON (builtins.toJSON (builtins.intersectAttrs { revCount = 1; } t))).revCount * 2"
    )]
    #[case("t: (builtins.mapAttrs (n: v: v) t).revCount * 2")]
    fn a_read_that_is_not_a_selection_has_no_site(#[case] f: &str) {
        assert_eq!(reads(Config::default(), &["self"], f), ["self"]);
    }

    #[test]
    fn the_first_read_of_a_tree_gives_its_finding() {
        let one = |f: &str| reads(Config::default(), &["self"], f);
        let site_first = "t: t.revCount + (with t; revCount) + t.revCount - 7";
        assert_eq!(one(site_first), ["self 1:4"]);
        assert_eq!(one("t: (with t; revCount) + t.revCount"), ["self"]);
        let allowed = "t: t.revCount + t.revCount # iets: allow rev-count";
        assert!(one(allowed).is_empty());
        let next = "t: t.revCount # iets: allow rev-count\n  + t.revCount";
        assert_eq!(one(next), ["self 2:5"]);
        let force = "t: t.revCount # iets: allow rev-count\n  + (with t; revCount)";
        assert_eq!(one(force), ["self"]);
    }

    #[test]
    fn an_entry_of_the_compiled_file_cache_keeps_the_site() {
        let session = Session::new();
        let _entered = session.enter();
        let mut ev = Evaluator::new();
        let src = "t:\n  { s = t; }.s.revCount + { inherit (t) revCount; }.revCount";
        let file = ev.add_file(b"/t/f.nix", src.as_bytes());
        let base = ev.files[file.0 as usize].base;
        let ir = ev.compile_file(b"/t/f.nix", src.into(), b"/t").unwrap();
        let allows = Allows::default();
        let entry = serialize(&ev, ir, base, &[], &allows).unwrap();
        let (ir, _, _) = deserialize(&mut ev, &entry, base, src.len() as u32, b"/", false).unwrap();
        assert_eq!(serialize(&ev, ir, base, &[], &allows), Some(entry));
        let (f, t) = (ev.eval(ev.root_env, ir).unwrap(), tree(&mut ev, "self"));
        let v = ev.apply(f, &[t], Pos::NONE).unwrap();
        assert_eq!(ev.force(v).unwrap().as_int(), Some(14));
        assert_eq!(found(&ev), ["self 2:3"]);
    }

    #[rstest]
    #[case("t: { revCount = 14; }.revCount")]
    #[case("t: { revCount = t.lastModified / 86400 * 14; }.revCount")]
    #[case("t: (builtins.zipAttrsWith (n: vs: 14) [ { revCount = 1; } ]).revCount")]
    #[case("t: (builtins.mapAttrs (n: v: v * 2) { revCount = 7; }).revCount")]
    #[case("t: builtins.getAttr \"revCount\" { revCount = 14; }")]
    #[case("t: { revCount = 14; }.revCount or 0")]
    #[case("t: { }.revCount or 14")]
    #[case("t: { }.a.revCount or 14")]
    fn the_name_on_a_value_that_is_not_a_tree_is_silent(#[case] f: &str) {
        let all = toml("[lint]\nscope = \"all\"\n");
        assert!(reads(all, &["self", "inputs.a"], f).is_empty());
    }
}
