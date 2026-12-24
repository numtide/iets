//! The package walk of `nix search` (`src/nix/search.cc`).

use crate::builtins::strings::parse_drv_name_bytes;
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos};
use crate::parallel::force::{T_ATTRS_WHNF, fanout};
use crate::print;
use crate::runtime::{AttrsObj, Value, Word};
use ErrorKind as K;

/// One package: what the index keeps, what the output prints, and what the
/// regexes match on.
pub struct Entry {
    pub path: Vec<u8>,
    pub pname: Vec<u8>,
    pub version: Vec<u8>,
    pub desc: Vec<u8>,
}

/// search.cc:visit for one attribute path. `initial` marks a value the
/// installable named. An evaluation error under `legacyPackages` is skipped,
/// as in Nix; anywhere else it stops the search. `lenient` (the native
/// command) treats every path as `legacyPackages` does, so that a package set
/// that is not a flake output is searched whole (docs/reference/commands.md).
pub fn visit(
    ev: &mut Evaluator,
    w: Word,
    path: &mut Vec<Vec<u8>>,
    initial: bool,
    out: &mut Vec<Entry>,
    lenient: bool,
) -> EvalResult<()> {
    let skips_errors = lenient || path.first().is_some_and(|p| p == b"legacyPackages");
    let r = (|| -> EvalResult<()> {
        let attrs = ev.force(w)?.as_attrs();
        if let Some(a) = attrs {
            let drv = match a.get(ev.s.type_) {
                Some(t) => string_of(ev, t.cell.get(), path, "type")? == b"derivation",
                None => false,
            };
            if drv {
                out.push(entry(ev, a, path)?);
                return Ok(());
            }
        }
        if !recurses(ev, path, initial, attrs, lenient)? {
            return Ok(());
        }
        let Some(a) = attrs else {
            return Err(Error::boxed(
                ErrorKind::Type,
                format!("'{}' is not an attribute set", show(path)),
                Pos::NONE,
            ));
        };
        // parallel: the helpers force the children while the walk reads them
        let a = ev.arena.flat(a);
        fanout(ev, T_ATTRS_WHNF, Word::from_ref(a), a.len());
        for attr in print::lexicographic_order(ev, a) {
            path.push(ev.interner.name(attr.sym).to_vec());
            let r = visit(ev, attr.cell.get(), path, false, out, lenient);
            path.pop();
            r?;
        }
        Ok(())
    })();
    match r {
        Err(e) if skips_errors && swallowed(&e) => Ok(()),
        r => r,
    }
}

/// eval-error.hh: the errors `catch (EvalError &)` in search.cc swallows.
fn swallowed(e: &Error) -> bool {
    matches!(
        e.kind,
        K::Eval
            | K::Type
            | K::Throw
            | K::Assert
            | K::Abort
            | K::UndefinedVar
            | K::InfiniteRecursion
            | K::MissingAttr
    )
}

/// Whether the walk descends into an attribute set: everything the
/// installable named, the two levels under `packages` and `legacyPackages`,
/// and under `legacyPackages` (or anywhere, when `lenient`) a set with
/// `recurseForDerivations = true`.
fn recurses(
    ev: &mut Evaluator,
    path: &[Vec<u8>],
    initial: bool,
    attrs: Option<&'static AttrsObj>,
    lenient: bool,
) -> EvalResult<bool> {
    let head = |n: &[u8]| path.first().is_some_and(|p| p == n);
    let two = head(b"legacyPackages") || head(b"packages");
    if path.is_empty() || initial || (two && path.len() <= 2) {
        return Ok(true);
    }
    if (lenient || head(b"legacyPackages"))
        && let Some(a) = attrs
        && let Some(r) = a.get(ev.sym(b"recurseForDerivations"))
    {
        return ev.force_bool(
            r.cell.get(),
            r.pos,
            "while evaluating recurseForDerivations",
        );
    }
    Ok(false)
}

/// One derivation's index entry: `name` split into pname and version, and
/// `meta.description` with its newlines turned into spaces.
fn entry(ev: &mut Evaluator, a: &'static AttrsObj, path: &[Vec<u8>]) -> EvalResult<Entry> {
    let Some(n) = a.get(ev.s.name) else {
        return Err(Error::boxed(
            ErrorKind::MissingAttr,
            format!("attribute '{}.name' does not exist", show(path)),
            Pos::NONE,
        ));
    };
    let name = string_of(ev, n.cell.get(), path, "name")?;
    let mut desc = Vec::new();
    if let Some(m) = a.get(ev.sym(b"meta")) {
        let meta = ev.force(m.cell.get())?;
        if let Some(ma) = meta.as_attrs()
            && let Some(d) = ma.get(ev.sym(b"description"))
        {
            desc = string_of(ev, d.cell.get(), path, "meta.description")?;
        }
    }
    desc.iter_mut()
        .filter(|b| **b == b'\n')
        .for_each(|b| *b = b' ');
    let (pname, version) = parse_drv_name_bytes(&name);
    Ok(Entry {
        path: path.join(&b'.'),
        pname: pname.to_vec(),
        version: version.to_vec(),
        desc,
    })
}

/// eval-cache.cc:getString: a string or a path, anything else is an error.
fn string_of(ev: &mut Evaluator, w: Word, path: &[Vec<u8>], what: &str) -> EvalResult<Vec<u8>> {
    let v = ev.force(w)?;
    match v.view() {
        Value::String(s) => Ok(s.bytes.to_vec()),
        Value::Path(p) => Ok(p.path.to_vec()),
        _ => Err(Error::boxed(
            ErrorKind::Type,
            format!(
                "'{}.{what}' is not a string but {}",
                show(path),
                v.value_type().name()
            ),
            Pos::NONE,
        )),
    }
}

fn show(path: &[Vec<u8>]) -> String {
    String::from_utf8_lossy(&path.join(&b'.')).into_owned()
}
