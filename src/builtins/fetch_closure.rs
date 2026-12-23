//! `builtins.fetchClosure` (primops/fetchClosure.cc). Evaluation checks what
//! Nix checks from the narinfos alone: every path the store lacks must be
//! content-addressed or signed by a trusted key, and `fromPath` must be
//! addressed the way `inputAddressed` says. It downloads no NAR: a build
//! sends the closure to a store that lacks it (`remote::closure`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use super::paths::{coerce_to_path, store_path_string, to_store_path};
use crate::config::DEFAULT_SYSTEM;
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::fetch::http::{self, Limits, Url};
use crate::remote::external::{
    self, ExternalConfig, external_scheme, helper_binary_name, redact_uri,
};
use crate::runtime::{Value, Word};
use crate::session::Session;
use crate::source::{self, nix_conf};
use crate::store::narinfo::{Fetched, NarInfo};
use crate::store::path::StorePath;
use crate::trace;

/// How many narinfos are in flight at once.
const JOBS: usize = 8;

pub fn fetch_closure(ev: &mut Evaluator, args: &[Word], pos: Pos) -> EvalResult<Word> {
    ev.demand_during_dump()?;
    let attrs = ev.force_attrs(
        args[0],
        pos,
        "while evaluating the argument passed to builtins.fetchClosure",
    )?;
    let mut from_path = None;
    let mut to_path = false;
    let mut from_store = None;
    let mut input_addressed = false;
    for attr in attrs.iter() {
        let name = String::from_utf8_lossy(ev.interner.name(attr.sym)).into_owned();
        let hint =
            format!("while evaluating the attribute '{name}' passed to builtins.fetchClosure");
        let v = attr.cell.get();
        match name.as_str() {
            "fromPath" => from_path = Some(store_path_arg(ev, v, pos, &hint)?),
            "toPath" => {
                let v = ev.force(v)?;
                if !matches!(v.view(), Value::String(s) if s.bytes.is_empty()) {
                    store_path_arg(ev, v, pos, &hint)?;
                }
                to_path = true;
            }
            "fromStore" => {
                let s = ev.force_string_no_ctx(v, pos, &hint)?;
                from_store = Some(String::from_utf8_lossy(s).into_owned());
            }
            "inputAddressed" => input_addressed = ev.force_bool(v, pos, &hint)?,
            _ => bail!(
                ErrorKind::Eval,
                pos,
                "attribute '{name}' isn't supported in call to 'fetchClosure'"
            ),
        }
    }
    let Some(from_path) = from_path else {
        bail!(
            ErrorKind::Eval,
            pos,
            "attribute 'fromPath' is missing in call to 'fetchClosure'"
        );
    };
    if input_addressed && to_path {
        bail!(
            ErrorKind::Eval,
            pos,
            "attribute 'inputAddressed' is set to true, but 'toPath' is also set. Please remove one of them"
        );
    }
    let Some(from_store) = from_store else {
        bail!(
            ErrorKind::Eval,
            pos,
            "attribute 'fromStore' is missing in call to 'fetchClosure'"
        );
    };
    let in_test = ev.session().env.var("_NIX_IN_TEST").is_some();
    // a helper's URI is a `Url` too: it names a host, and keeps any
    // credentials out of messages as an http store's do
    let parsed = Url::parse(&from_store);
    let is_http = parsed
        .as_ref()
        .is_ok_and(|u| matches!(u.scheme(), "http" | "https") || (in_test && u.scheme() == "file"));
    let external_cfg = if is_http {
        None
    } else {
        match ExternalConfig::parse(&from_store, DEFAULT_SYSTEM, &ev.session().env) {
            Some(Ok(cfg)) => Some(cfg),
            Some(Err(e)) => bail!(ErrorKind::Eval, pos, "{e}"),
            None => {
                if let Some(ext) = external_scheme(&from_store) {
                    let helper = helper_binary_name(ext);
                    bail!(
                        ErrorKind::Eval,
                        pos,
                        "'fetchClosure' found no '{helper}' helper in PATH for '{}'",
                        redact_uri(&from_store)
                    );
                }
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "'fetchClosure' only supports http:// and https:// stores"
                );
            }
        }
    };
    let store = match parsed {
        Ok(u) => u,
        Err(e) => bail!(
            ErrorKind::Eval,
            pos,
            "'fetchClosure' cannot use the store '{}': {e}",
            redact_uri(&from_store)
        ),
    };
    // A helper URI is opaque, so anything past its host may be a credential,
    // and a cached run keeps the URI in trace/ (`Part::Fetched`).
    if external_cfg
        .as_ref()
        .is_some_and(ExternalConfig::may_hold_credentials)
    {
        ev.trace().mark_uncacheable();
    }
    source::check_uri(ev, &from_store, pos)?;
    if external_cfg.is_none() && store.target().contains('?') {
        bail!(
            ErrorKind::Eval,
            pos,
            "'fetchClosure' does not support URL query parameters (in '{store}')"
        );
    }
    // a `build` hit downloads the closure again, and its entry has no
    // credentials to do that with
    if store.has_credentials() {
        ev.trace().mark_uncacheable();
    }
    if to_path {
        bail!(
            ErrorKind::Unsupported,
            pos,
            "'fetchClosure' with 'toPath' is not supported yet"
        );
    }

    let closure = walk(ev, &store, &from_path, external_cfg.as_ref(), pos)?;
    let root = &closure[&from_path];
    let shown = from_path.to_full_string();
    match (input_addressed, root.is_content_addressed()) {
        (false, false) => bail!(
            ErrorKind::Eval,
            pos,
            "The 'fromPath' value '{shown}' is input-addressed, but 'inputAddressed' is set to 'false' (default).\n\n\
             If you do intend to fetch an input-addressed store path, add\n\n    inputAddressed = true;\n\n\
             to the 'fetchClosure' arguments.\n\n\
             Note that to ensure authenticity input-addressed store paths, users must configure a trusted binary cache public key on their systems. This is not needed for content-addressed paths."
        ),
        (true, true) => bail!(
            ErrorKind::Eval,
            pos,
            "The store object referred to by 'fromPath' at '{shown}' is not input-addressed, but 'inputAddressed' is set to 'true'.\n\n\
             Remove the 'inputAddressed' attribute (it defaults to 'false') to expect 'fromPath' to be content-addressed"
        ),
        _ => {}
    }
    for (p, info) in closure {
        let store = store.clone();
        ev.known.add_fetched(p, Arc::new(Fetched { store, info }));
    }
    Ok(store_path_string(ev, &from_path))
}

/// state.coerceToStorePath: a path that is exactly a store path.
fn store_path_arg(ev: &mut Evaluator, v: Word, pos: Pos, hint: &str) -> EvalResult<StorePath> {
    let mut ctx = Vec::new();
    let p = coerce_to_path(ev, v, &mut ctx, pos, hint)?;
    match to_store_path(&p) {
        Some((Ok(sp), [])) => Ok(sp),
        _ => {
            let mut e = Error::new(
                ErrorKind::Eval,
                format!(
                    "path '{}' is not in the Nix store",
                    String::from_utf8_lossy(&p)
                ),
                pos,
            );
            e.add_trace(pos, hint);
            Err(Box::new(e))
        }
    }
}

/// The narinfos of `root`'s closure. A path missing from disk must be
/// trusted, as local-store.cc:addToStore requires of a copy.
fn walk(
    ev: &mut Evaluator,
    store: &Url,
    root: &StorePath,
    external_cfg: Option<&ExternalConfig>,
    pos: Pos,
) -> EvalResult<BTreeMap<StorePath, NarInfo>> {
    let session = ev.session().clone();
    let cfg = nix_conf(&session);
    let fail = |msg: String| Box::new(Error::new(ErrorKind::Eval, msg, pos));
    let limits = Limits::new(cfg).map_err(|e| fail(e.to_string()))?;
    let keys = cfg.trusted_public_keys();
    let require_sigs = cfg
        .bool("require-sigs")
        .map_err(|e| fail(e.to_string()))?
        .unwrap_or(true);
    let infos = if let Some(ext) = external_cfg {
        external::walk_substituter_narinfo(ext, root).map_err(|e| fail(e.to_string()))?
    } else {
        fetch_all(store, root, limits, &session).map_err(fail)?
    };
    let mut closure = BTreeMap::new();
    for ni in infos {
        let present = ev
            .trace()
            .stat_now(ni.path.to_full_string().as_bytes(), true)
            != trace::Kind::Missing;
        if !present && !ni.trusted(&keys, require_sigs) {
            return Err(fail(format!(
                "cannot add path '{}' because it lacks a signature by a trusted key",
                ni.path.to_full_string()
            )));
        }
        closure.insert(ni.path.clone(), ni);
    }
    Ok(closure)
}

/// The work the walk's threads share.
struct Walk {
    todo: Vec<StorePath>,
    seen: BTreeSet<StorePath>,
    busy: usize,
    done: Vec<NarInfo>,
    failed: Option<String>,
}

/// The narinfos of `root`'s closure. Each of [`JOBS`] threads keeps one
/// connection to the cache for the whole walk.
fn fetch_all(
    store: &Url,
    root: &StorePath,
    limits: Limits,
    session: &Arc<Session>,
) -> Result<Vec<NarInfo>, String> {
    // WASI has no threads, and a thread that fails to start is a panic
    if cfg!(target_os = "wasi") {
        let mut kept = http::Kept::new().map_err(|e| e.to_string())?;
        let mut todo = vec![root.clone()];
        let mut seen = BTreeSet::from([root.clone()]);
        let mut done = Vec::new();
        while let Some(p) = todo.pop() {
            let ni = narinfo(&mut kept, store, &p, limits)?;
            for r in &ni.references {
                if seen.insert(r.clone()) {
                    todo.push(r.clone());
                }
            }
            done.push(ni);
        }
        return Ok(done);
    }
    let walk = Mutex::new(Walk {
        todo: vec![root.clone()],
        seen: BTreeSet::from([root.clone()]),
        busy: 0,
        done: Vec::new(),
        failed: None,
    });
    let changed = Condvar::new();
    thread::scope(|s| {
        for _ in 0..JOBS {
            s.spawn(|| {
                let _entered = session.enter();
                let mut kept = match http::Kept::new() {
                    Ok(k) => k,
                    Err(e) => {
                        let mut w = walk.lock().unwrap_or_else(|e| e.into_inner());
                        w.failed.get_or_insert(e.to_string());
                        changed.notify_all();
                        return;
                    }
                };
                let mut w = walk.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if w.failed.is_some() || (w.todo.is_empty() && w.busy == 0) {
                        changed.notify_all();
                        return;
                    }
                    let Some(p) = w.todo.pop() else {
                        w = changed.wait(w).unwrap_or_else(|e| e.into_inner());
                        continue;
                    };
                    w.busy += 1;
                    drop(w);
                    let r = narinfo(&mut kept, store, &p, limits);
                    w = walk.lock().unwrap_or_else(|e| e.into_inner());
                    w.busy -= 1;
                    match r {
                        Ok(ni) => {
                            for r in &ni.references {
                                if w.seen.insert(r.clone()) {
                                    w.todo.push(r.clone());
                                }
                            }
                            w.done.push(ni);
                        }
                        Err(e) => {
                            w.failed.get_or_insert(e);
                        }
                    }
                    changed.notify_all();
                }
            });
        }
    });
    let w = walk.into_inner().unwrap_or_else(|e| e.into_inner());
    match w.failed {
        Some(e) => Err(e),
        None => Ok(w.done),
    }
}

fn narinfo(
    kept: &mut http::Kept,
    store: &Url,
    p: &StorePath,
    limits: Limits,
) -> Result<NarInfo, String> {
    let url = store.below(&format!("{}.narinfo", p.hash_part()));
    let body = kept.get(&url, limits).map_err(|e| e.to_string())?;
    let shown = http::shown(&url);
    let ni = NarInfo::parse(&String::from_utf8_lossy(&body), &shown).map_err(|e| e.0)?;
    if ni.path != *p {
        return Err(format!(
            "'{shown}' describes '{}', not '{}'",
            ni.path.to_full_string(),
            p.to_full_string()
        ));
    }
    Ok(ni)
}
