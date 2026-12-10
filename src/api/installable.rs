//! One installable: the attribute paths a fragment names in a flake's
//! outputs, the values they select, and the derivations those values become
//! (docs/reference/plumbing.md).

use std::collections::HashSet;
use std::str::from_utf8;

use crate::api::build::Root;
use crate::builtins::derivation::downstream_placeholder;
use crate::builtins::strings::parse_drv_name_bytes;
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos};
use crate::runtime::{self, AttrsObj, Cell, Ctx, Value, Word};
use crate::store::path::StorePath;
use crate::{argv, cachefs};

use super::{Input, cwd, flake, flake_ref, lookup_file_arg};

/// Which `getActualAttrPaths` table a fragment is tried against
/// (installable-flake.cc, with each command's own defaults and prefixes).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Prefixes {
    /// `nix build`, `nix eval`: one package.
    Package,
    /// `nix develop`, `print-dev-env`: a development shell first.
    DevShell,
    /// `nix search`: the package sets, not one package.
    PackageSet,
    /// `nix run`: an app first, then a package (run.cc).
    App,
}

impl Prefixes {
    pub fn parse(s: &str) -> Option<Prefixes> {
        match s {
            "package" => Some(Prefixes::Package),
            "dev-shell" => Some(Prefixes::DevShell),
            "package-set" => Some(Prefixes::PackageSet),
            "app" => Some(Prefixes::App),
            _ => None,
        }
    }
}

/// How many candidates the caller wants: the first that is there, or every
/// one of them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Want {
    First,
    All,
}

/// A candidate that resolved: the value and the attribute path it was at.
pub struct Found {
    pub value: Word,
    pub path: Vec<String>,
}

/// The attribute paths `fragment` names, in order. A leading `.` makes the
/// rest the whole path; an empty fragment takes the defaults.
pub fn attr_paths(p: Prefixes, fragment: &str, system: &str) -> Vec<String> {
    if let Some(rest) = fragment.strip_prefix('.') {
        return vec![rest.to_string()];
    }
    if fragment.is_empty() {
        return match p {
            Prefixes::Package => vec![
                format!("packages.{system}.default"),
                format!("defaultPackage.{system}"),
            ],
            Prefixes::DevShell => vec![
                format!("devShells.{system}.default"),
                format!("devShell.{system}"),
                format!("packages.{system}.default"),
                format!("defaultPackage.{system}"),
            ],
            Prefixes::PackageSet => vec![
                format!("packages.{system}"),
                format!("legacyPackages.{system}"),
            ],
            Prefixes::App => vec![
                format!("apps.{system}.default"),
                format!("defaultApp.{system}"),
                format!("packages.{system}.default"),
                format!("defaultPackage.{system}"),
            ],
        };
    }
    let mut v = Vec::new();
    match p {
        Prefixes::DevShell => v.push(format!("devShells.{system}.{fragment}")),
        Prefixes::App => v.push(format!("apps.{system}.{fragment}")),
        Prefixes::Package | Prefixes::PackageSet => {}
    }
    v.push(format!("packages.{system}.{fragment}"));
    v.push(format!("legacyPackages.{system}.{fragment}"));
    v.push(fragment.to_string());
    v
}

/// installable-flake.cc:showAttrPaths.
pub fn show_attr_paths(paths: &[String]) -> String {
    let mut s = String::new();
    for (n, p) in paths.iter().enumerate() {
        if n > 0 {
            s.push_str(if n + 1 == paths.len() { " or " } else { ", " });
        }
        s.push('\'');
        s.push_str(p);
        s.push('\'');
    }
    s
}

/// The candidates of `fragment` selected from a flake's `outputs`. Never
/// empty: a miss is `MissingAttr` naming every candidate, as Nix reports it.
pub fn from_outputs(
    ev: &mut Evaluator,
    outputs: Word,
    loc: &str,
    prefixes: Prefixes,
    fragment: &str,
    want: Want,
) -> EvalResult<Vec<Found>> {
    let candidates = attr_paths(prefixes, fragment, ev.current_system());
    let mut found = Vec::new();
    for c in &candidates {
        let path = flake::parse_attr_path(c)
            .map_err(|m| Error::boxed(ErrorKind::Eval, m.to_string(), Pos::NONE))?;
        if let Some(value) = flake::select(ev, outputs, &path)? {
            found.push(Found { value, path });
            if want == Want::First {
                return Ok(found);
            }
        }
    }
    if found.is_empty() {
        return Err(Error::boxed(
            ErrorKind::MissingAttr,
            format!(
                "flake '{loc}' does not provide attribute {}",
                show_attr_paths(&candidates)
            ),
            Pos::NONE,
        ));
    }
    Ok(found)
}

/// installables.cc:completeFlakeRefWithFragment for the flake at `loc`.
pub fn complete_in_flake(
    ev: &mut Evaluator,
    loc: &str,
    p: Prefixes,
    fragment: &str,
) -> Option<Vec<String>> {
    let fr = flake_ref(loc, &cwd()).ok()?;
    let outputs = flake::outputs(ev, &fr).ok()?;
    Some(complete_fragment(ev, outputs, p, fragment))
}

/// The `-A` completion of `prefix` under the root `input`.
pub fn complete_in_input(ev: &mut Evaluator, input: &Input, prefix: &str) -> Option<Vec<String>> {
    let cwd = cwd();
    let root = match input {
        Input::Expr(e) => ev.eval_string(e, &cwd).ok()?,
        Input::File(f) => {
            let p = lookup_file_arg(ev, f, &cwd).ok()?;
            ev.eval_file(&p, Pos::NONE).ok()?
        }
        Input::Flake(_) => return None,
    };
    let args = ev.empty_attrs();
    Some(complete_attr_path(ev, root, args, prefix))
}

/// Names with a dot or a quote in them are left out: nothing quotes them.
fn complete_fragment(
    ev: &mut Evaluator,
    outputs: Word,
    p: Prefixes,
    fragment: &str,
) -> Vec<String> {
    if fragment.contains('"') {
        return Vec::new();
    }
    let (lead, rest) = match fragment.strip_prefix('.') {
        Some(r) => (".", r),
        None => ("", fragment),
    };
    let system = ev.current_system();
    let mut prefixes = Vec::new();
    if lead.is_empty() {
        match p {
            Prefixes::DevShell => prefixes.push(format!("devShells.{system}.")),
            Prefixes::App => prefixes.push(format!("apps.{system}.")),
            Prefixes::Package | Prefixes::PackageSet => {}
        }
        prefixes.push(format!("packages.{system}."));
        prefixes.push(format!("legacyPackages.{system}."));
    }
    prefixes.push(String::new());
    let split = rest.rfind('.').map_or(0, |i| i + 1);
    let (head, last) = rest.split_at(split);
    let mut out: Vec<String> = Vec::new();
    for prefix in prefixes {
        let dir = format!("{prefix}{head}");
        let Ok(path) = flake::parse_attr_path(dir.trim_end_matches('.')) else {
            continue;
        };
        let Ok(Some(v)) = flake::select(ev, outputs, &path) else {
            continue;
        };
        let Some(attrs) = ev.force(v).ok().and_then(|w| w.as_attrs()) else {
            continue;
        };
        out.extend(child_names(ev, attrs, last).map(|n| format!("{lead}{head}{n}")));
    }
    out.sort();
    out.dedup();
    out
}

fn child_names<'a>(
    ev: &'a Evaluator,
    attrs: &'static AttrsObj,
    last: &'a str,
) -> impl Iterator<Item = &'a str> {
    attrs
        .iter()
        .filter_map(|a| from_utf8(ev.interner.name(a.sym)).ok())
        .filter(move |n| n.starts_with(last) && !n.contains(['.', '"']))
}

fn complete_attr_path(ev: &mut Evaluator, root: Word, args: Word, prefix: &str) -> Vec<String> {
    if prefix.contains('"') {
        return Vec::new();
    }
    let (head, last) = prefix.split_at(prefix.rfind('.').map_or(0, |i| i + 1));
    let dir = head.trim_end_matches('.');
    let walk = |ev: &mut Evaluator| -> EvalResult<Option<&'static AttrsObj>> {
        let v = if dir.is_empty() {
            root
        } else {
            find_along_attr_path(ev, root, dir, args)?
        };
        Ok(ev.auto_call(v, args)?.as_attrs())
    };
    let Ok(Some(attrs)) = walk(ev) else {
        return Vec::new();
    };
    let mut out: Vec<String> = child_names(ev, attrs, last)
        .map(|n| format!("{head}{n}"))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// attr-path.cc:findAlongAttrPath. Auto-calls at every step, selects an
/// attribute by name or a list element by index. Every command that takes
/// `-A` or an attr-path fragment goes through this, so a file whose top
/// level is a function is called with `--arg`/`--argstr` the same way
/// everywhere (docs/reference/commands.md).
pub fn find_along_attr_path(
    ev: &mut Evaluator,
    root: Word,
    attr_path: &str,
    args: Word,
) -> EvalResult<Word> {
    let mut v = root;
    let path = flake::parse_attr_path(attr_path)
        .map_err(|e| Error::boxed(ErrorKind::Parse, e.to_string(), Pos::NONE))?;
    for attr in path {
        v = ev.auto_call(v, args)?;
        match attr.parse::<u32>() {
            Ok(idx) => {
                let Some(l) = v.as_list() else {
                    return Err(Error::boxed(
                        ErrorKind::Type,
                        format!(
                            "the expression selected by the selection path '{attr_path}' should be a list"
                        ),
                        Pos::NONE,
                    ));
                };
                let cells = l.cells();
                let Some(cell) = cells.get(idx as usize) else {
                    return Err(Error::boxed(
                        ErrorKind::MissingAttr,
                        format!("list index {idx} in selection path '{attr_path}' is out of range"),
                        Pos::NONE,
                    ));
                };
                v = cell.get();
            }
            Err(_) => {
                let Some(attrs) = v.as_attrs() else {
                    return Err(Error::boxed(
                        ErrorKind::Type,
                        format!(
                            "the expression selected by the selection path '{attr_path}' should be a set"
                        ),
                        Pos::NONE,
                    ));
                };
                if attr.is_empty() {
                    return Err(Error::boxed(
                        ErrorKind::Eval,
                        format!("empty attribute name in selection path '{attr_path}'"),
                        Pos::NONE,
                    ));
                }
                let sym = ev.sym(attr.as_bytes());
                let Some(a) = attrs.get(sym) else {
                    return Err(Error::boxed(
                        ErrorKind::MissingAttr,
                        format!("attribute '{attr}' in selection path '{attr_path}' not found"),
                        Pos::NONE,
                    ));
                };
                v = a.cell.get();
            }
        }
    }
    Ok(v)
}

fn parse_drv(p: &[u8]) -> EvalResult<StorePath> {
    StorePath::parse(&String::from_utf8_lossy(p))
        .map_err(|e| Error::boxed(ErrorKind::Eval, e.0, Pos::NONE))
}

fn forced_string(ev: &mut Evaluator, w: Word, ctx: &str) -> EvalResult<String> {
    let s = ev.force_string(w, Pos::NONE, ctx)?;
    Ok(String::from_utf8_lossy(s.bytes).into_owned())
}

/// A list of strings, `not_list` when the value is something else.
fn string_list(ev: &mut Evaluator, w: Word, not_list: &str, ctx: &str) -> EvalResult<Vec<String>> {
    let w = ev.force(w)?;
    let Some(l) = w.as_list() else {
        return Err(Error::boxed(ErrorKind::Type, not_list, Pos::NONE));
    };
    let cells: Vec<Word> = l.cells().iter().map(Cell::get).collect();
    cells
        .into_iter()
        .map(|c| forced_string(ev, c, ctx))
        .collect()
}

/// Flake output selection requires a string when the type tag is present.
fn is_derivation(ev: &mut Evaluator, attrs: &'static AttrsObj) -> EvalResult<bool> {
    let Some(t) = attrs.get(ev.s.type_) else {
        return Ok(false);
    };
    let t = ev.force_string(
        t.cell.get(),
        Pos::NONE,
        "while evaluating the 'type' attribute",
    )?;
    Ok(t.bytes == b"derivation")
}

/// The `drvPath` of a derivation attrset.
fn drv_of(ev: &mut Evaluator, attrs: &'static AttrsObj) -> EvalResult<StorePath> {
    let Some(dp) = attrs.get(ev.s.drv_path) else {
        return Err(Error::boxed(
            ErrorKind::MissingAttr,
            "derivation without a 'drvPath' attribute",
            Pos::NONE,
        ));
    };
    let dp = ev.force_string(dp.cell.get(), Pos::NONE, "while evaluating 'drvPath'")?;
    parse_drv(dp.bytes)
}

/// The `outputName` of a derivation attrset.
fn output_name(
    ev: &mut Evaluator,
    attrs: &'static AttrsObj,
    drv: &StorePath,
) -> EvalResult<String> {
    let sym = ev.sym(b"outputName");
    let Some(on) = attrs.get(sym) else {
        return Err(Error::boxed(
            ErrorKind::MissingAttr,
            format!("derivation '{drv}' lacks an 'outputName' attribute"),
            Pos::NONE,
        ));
    };
    forced_string(ev, on.cell.get(), "while evaluating 'outputName'")
}

/// The derivations a build result names: an attrset with `drvPath`, a string
/// with derivation context, or a list of those. `!out!drv` context also names
/// the wanted output.
pub fn drv_roots(
    ev: &mut Evaluator,
    v: Word,
    roots: &mut Vec<(StorePath, Option<String>)>,
) -> EvalResult<()> {
    let bad = |msg: String| Error::boxed(ErrorKind::Eval, msg, Pos::NONE);
    let v = ev.force(v)?;
    if let Some(attrs) = v.as_attrs() {
        if attrs.get(ev.s.drv_path).is_none() {
            return Err(bad(
                "expression evaluated to an attrset without 'drvPath'".into()
            ));
        }
        let p = drv_of(ev, attrs)?;
        if !p.is_derivation() {
            return Err(bad(format!("'{p}' is not a derivation path")));
        }
        roots.push((p, None));
        return Ok(());
    }
    if let Some(s) = v.as_string() {
        let mut found = false;
        for c in s.ctx {
            match c {
                Ctx::Built { drv, output } => {
                    let (layers, root) = runtime::split_built(drv);
                    if !layers.is_empty() {
                        return Err(bad(
                            "iets: the output of a dynamic derivation is not an installable"
                                .to_string(),
                        ));
                    }
                    let out = String::from_utf8_lossy(output).into_owned();
                    roots.push((parse_drv(root)?, Some(out)));
                    found = true;
                }
                Ctx::DrvDeep(drv) => {
                    roots.push((parse_drv(drv)?, None));
                    found = true;
                }
                Ctx::Opaque(_) | Ctx::Impure(_) => {}
            }
        }
        if !found {
            return Err(bad(format!(
                "string '{}' has no derivation in its context",
                String::from_utf8_lossy(s.bytes)
            )));
        }
        return Ok(());
    }
    if let Some(l) = v.as_list() {
        for c in l.cells() {
            drv_roots(ev, c.get(), roots)?;
        }
        return Ok(());
    }
    Err(bad(
        "expression must evaluate to a derivation, a string with derivation context, or a list of those".into(),
    ))
}

/// What `iets build` builds. A derivation, a string with derivation context
/// or a list is [`drv_roots`]. Any other attrset is a tree for
/// [`get_drvs_at`], entered at its member named after the current system when
/// it has one: that is how a flake lays out `checks` and `packages`.
pub fn roots_of(
    ev: &mut Evaluator,
    v: Word,
    args: Word,
    attr: &str,
    roots: &mut Vec<(StorePath, Option<String>)>,
) -> EvalResult<()> {
    let v = ev.auto_call(v, args)?;
    let Some(tree) = v.as_attrs().filter(|a| a.get(ev.s.drv_path).is_none()) else {
        return drv_roots(ev, v, roots);
    };
    let system = ev.current_system();
    let sym = ev.sym(system.as_bytes());
    let (v, attr) = match tree.get(sym) {
        Some(a) => (a.cell.get(), join_attr(attr, system.as_bytes())),
        None => (v, attr.to_string()),
    };
    let mut found = Vec::new();
    get_drvs_at(ev, v, args, &mut found, &mut HashSet::new(), &attr)?;
    roots.extend(found.into_iter().map(|r| (r.drv, None)));
    Ok(())
}

/// get-drvs.cc:getDerivations. A derivation is one root; an attrset is walked
/// in lexicographic name order and recursed into only with
/// `recurseForDerivations = true`; a list is always walked.
pub fn get_drvs(
    ev: &mut Evaluator,
    v: Word,
    args: Word,
    out: &mut Vec<Root>,
    seen: &mut HashSet<(String, String)>,
) -> EvalResult<()> {
    get_drvs_at(ev, v, args, out, seen, "")
}

/// [`get_drvs`], telling every derivation it finds which attribute path it was
/// reached by (`attr` is the path already walked, from `-A`).
pub fn get_drvs_at(
    ev: &mut Evaluator,
    v: Word,
    args: Word,
    out: &mut Vec<Root>,
    seen: &mut HashSet<(String, String)>,
    attr: &str,
) -> EvalResult<()> {
    let mut named = Vec::new();
    let walked = get_drvs_named(ev, v, args, &mut named, seen, attr);
    // what the walk found before an error is in `seen` too
    out.extend(named.into_iter().map(|(root, _)| root));
    walked
}

/// [`get_drvs_at`] with the attribute path each root was reached at. One
/// derivation can be reached at several paths, one per output: the record
/// of the derivation keeps only the first.
pub fn get_drvs_named(
    ev: &mut Evaluator,
    v: Word,
    args: Word,
    out: &mut Vec<(Root, String)>,
    seen: &mut HashSet<(String, String)>,
    attr: &str,
) -> EvalResult<()> {
    let v = ev.auto_call(v, args)?;
    if one_derivation(ev, v, out, seen, attr)? {
        return Ok(());
    }
    if let Some(attrs) = v.as_attrs() {
        let mut named: Vec<_> = attrs
            .iter()
            .map(|a| (ev.interner.name(a.sym), a.sym, a.cell.get()))
            .collect();
        named.sort_by_key(|&(name, _, _)| name);
        let entries: Vec<_> = named
            .into_iter()
            .map(|(_, sym, child)| (sym, child))
            .collect();
        let recurse_sym = ev.sym(b"recurseForDerivations");
        for (sym, child) in entries {
            let name = ev.interner.name(sym);
            if !is_attr_path_component(name) {
                continue;
            }
            let sub = join_attr(attr, name);
            let child = ev.force(child)?;
            if one_derivation(ev, child, out, seen, &sub)? {
                continue;
            }
            let Some(ca) = child.as_attrs() else { continue };
            let Some(r) = ca.get(recurse_sym) else {
                continue;
            };
            if ev.force_bool(
                r.cell.get(),
                r.pos,
                "while evaluating the attribute `recurseForDerivations`",
            )? {
                get_drvs_named(ev, child, args, out, seen, &sub)?;
            }
        }
        return Ok(());
    }
    if let Some(l) = v.as_list() {
        for c in l.cells() {
            get_drvs_named(ev, c.get(), args, out, seen, attr)?;
        }
        return Ok(());
    }
    Err(Error::boxed(
        ErrorKind::Type,
        "expression does not evaluate to a derivation (or a set or list of those)",
        Pos::NONE,
    ))
}

/// `a.b` from `a` and `b`; `b` alone when the prefix is empty.
fn join_attr(prefix: &str, name: &[u8]) -> String {
    let name = String::from_utf8_lossy(name);
    if prefix.is_empty() {
        name.into_owned()
    } else {
        format!("{prefix}.{name}")
    }
}

/// True when `v` was a derivation and is now in `out`, or was a duplicate.
fn one_derivation(
    ev: &mut Evaluator,
    v: Word,
    out: &mut Vec<(Root, String)>,
    seen: &mut HashSet<(String, String)>,
    attr: &str,
) -> EvalResult<bool> {
    let Some(attrs) = v.as_attrs() else {
        return Ok(false);
    };
    if !ev.is_derivation(v)? {
        return Ok(false);
    }
    let drv = drv_of(ev, attrs)?;
    let output = output_name(ev, attrs, &drv)?;
    if output.is_empty() {
        return Err(Error::boxed(
            ErrorKind::Eval,
            format!("derivation '{drv}' lacks an 'outputName' attribute"),
            Pos::NONE,
        ));
    }
    ev.drv.set_attr(&drv, attr);
    if seen.insert((drv.to_string(), output.clone())) {
        out.push((Root { drv, output }, attr.to_string()));
    }
    Ok(true)
}

/// get-drvs.cc:isAttrPathComponent: `[A-Za-z_][A-Za-z0-9-_+]*`.
fn is_attr_path_component(name: &[u8]) -> bool {
    let Some((first, rest)) = name.split_first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || *first == b'_') {
        return false;
    }
    rest.iter()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'+'))
}

/// Use the same lossless byte encoding as command-line paths so placeholder
/// substitution and the tracing cache can keep working with strings.
fn program_part(ev: &mut Evaluator, w: Word, ctx: &str) -> EvalResult<String> {
    let s = ev.force_string(w, Pos::NONE, ctx)?;
    Ok(argv::encode_bytes(s.bytes))
}

/// The program a flake output names, and the derivation output that holds it.
pub struct App {
    pub drv: StorePath,
    pub output: String,
    pub out_path: String,
    /// `<out_path>/bin/<mainProgram>`, decoded with `argv::os` at execution.
    pub program: String,
}

/// app.cc:InstallableValue::toApp for an output that must be a derivation, as
/// `nix fmt` requires of `formatter.<system>`: the program is
/// `outPath/bin/<mainProgram>`, and `mainProgram` is `meta.mainProgram`, else
/// `pname`, else `name` without its version (names.cc:DrvName).
pub fn to_app(ev: &mut Evaluator, v: Word, attr_path: &str) -> EvalResult<App> {
    let v = ev.force(v)?;
    let missing = |what: &str| {
        Error::boxed(
            ErrorKind::MissingAttr,
            format!("attribute '{attr_path}.{what}' missing"),
            Pos::NONE,
        )
    };
    let Some(attrs) = v.as_attrs() else {
        return Err(missing("type"));
    };
    if attrs.get(ev.s.type_).is_none() {
        return Err(missing("type"));
    }
    if !is_derivation(ev, attrs)? {
        return Err(Error::boxed(
            ErrorKind::Eval,
            format!("attribute '{attr_path}' should have type 'derivation'"),
            Pos::NONE,
        ));
    }
    let drv = drv_of(ev, attrs)?;
    let output = output_name(ev, attrs, &drv)?;
    let out_path = match attrs.get(ev.s.out_path) {
        Some(a) => program_part(ev, a.cell.get(), "while evaluating 'outPath'")?,
        None => return Err(missing("outPath")),
    };
    let name = match attrs.get(ev.s.name) {
        Some(a) => program_part(ev, a.cell.get(), "while evaluating 'name'")?,
        None => return Err(missing("name")),
    };
    let main = main_program(ev, attrs)?.unwrap_or_else(|| drv_pname(&name).to_string());
    Ok(App {
        drv,
        output,
        program: format!("{out_path}/bin/{main}"),
        out_path,
    })
}

/// What `nix run` runs: the program, and what its string context names,
/// which is realised first.
pub struct Program {
    /// The derivation outputs to build.
    pub roots: Vec<Root>,
    /// The store paths that are not outputs: a copied file, a flake's tree.
    /// `build::register_sources` puts them in the store.
    pub sources: Vec<StorePath>,
    /// The executable path in `argv`'s lossless encoding.
    pub program: String,
}

impl Program {
    /// app.cc:resolveString: the program with the placeholder of each
    /// content-addressed root replaced by the path the build gave it.
    /// `built` is one output path per root, in the order of `roots`.
    pub fn resolved(&self, built: &[String]) -> String {
        let mut program = self.program.clone();
        for (r, path) in self.roots.iter().zip(built) {
            if let Some(name) = r.drv.name().strip_suffix(".drv") {
                let placeholder = downstream_placeholder(&r.drv, name, &r.output);
                program = program.replace(&placeholder, path);
            }
        }
        program
    }
}

/// app.cc:InstallableValue::toApp. `path` is the attribute path the value was
/// found at: under `apps` or `defaultApp` it must be an app, anywhere else a
/// derivation. The errors are those of eval-cache.cc's `getAttr` and
/// `getStringWithContext`. An app whose `program` has every output of a
/// `.drv` in its context is left to Nix.
pub fn to_program(ev: &mut Evaluator, v: Word, path: &[String]) -> EvalResult<Program> {
    let at = path.join(".");
    let sub = |name: &str| match at.is_empty() {
        true => name.to_string(),
        false => format!("{at}.{name}"),
    };
    let missing = |name: &str| {
        Error::boxed(
            ErrorKind::MissingAttr,
            format!("attribute '{}' does not exist", sub(name)),
            Pos::NONE,
        )
    };
    let not_a_string = |name: &str, w: Word| {
        Error::boxed(
            ErrorKind::Type,
            format!(
                "'{}' is not a string but {}",
                sub(name),
                w.value_type().name()
            ),
            Pos::NONE,
        )
    };
    let v = ev.force(v)?;
    let Some(a) = v.as_attrs().and_then(|a| a.get(ev.s.type_)) else {
        return Err(missing("type"));
    };
    let t = ev.force(a.cell.get())?;
    let Some(ty) = t.as_string() else {
        return Err(not_a_string("type", t));
    };
    let expected: &[u8] = match path.first().map(String::as_str) {
        Some("apps" | "defaultApp") => b"app",
        _ => b"derivation",
    };
    if ty.bytes != expected {
        return Err(Error::boxed(
            ErrorKind::Eval,
            format!(
                "attribute '{at}' should have type '{}'",
                String::from_utf8_lossy(expected)
            ),
            Pos::NONE,
        ));
    }
    if expected == b"derivation" {
        let app = to_app(ev, v, &at)?;
        return Ok(Program {
            roots: vec![Root {
                drv: app.drv,
                output: app.output,
            }],
            sources: Vec::new(),
            program: app.program,
        });
    }
    let program_sym = ev.sym(b"program");
    let Some(p) = v.as_attrs().and_then(|a| a.get(program_sym)) else {
        return Err(missing("program"));
    };
    let p = ev.force(p.cell.get())?;
    let (bytes, ctx): (&[u8], &[Ctx]) = match p.view() {
        Value::String(s) => (s.bytes, s.ctx),
        Value::Path(p) => (p.path, &[]),
        _ => return Err(not_a_string("program", p)),
    };
    let unsupported = |what: &str| {
        Error::boxed(
            ErrorKind::Unsupported,
            format!("the program of the app '{at}' has {what} in its string context"),
            Pos::NONE,
        )
    };
    let program = argv::encode_bytes(bytes);
    let (mut roots, mut sources) = (Vec::new(), Vec::new());
    for c in ctx {
        match c {
            Ctx::Built { drv, output } => {
                let (layers, root) = runtime::split_built(drv);
                if !layers.is_empty() {
                    return Err(unsupported("the output of a dynamic derivation"));
                }
                roots.push(Root {
                    drv: parse_drv(root)?,
                    output: String::from_utf8_lossy(output).into_owned(),
                });
            }
            Ctx::DrvDeep(_) => return Err(unsupported("every output of a derivation")),
            Ctx::Opaque(p) => sources.push(parse_drv(p)?),
            Ctx::Impure(_) => {}
        }
    }
    // eval-cache.cc:getStringWithContext gives a path the context of the
    // tree it is in; `toString ./x` in a flake has none and Nix runs it too,
    // because its flake trees are in the store. Here a tree is in memory,
    // whatever else the context names; `register_sources` leaves an output
    // alone.
    if let Some(held) = cachefs::output_of_program(&program) {
        sources.push(parse_drv(held.as_bytes())?);
    }
    Ok(Program {
        roots,
        sources,
        program,
    })
}

fn drv_pname(s: &str) -> &str {
    let (pname, _) = parse_drv_name_bytes(s.as_bytes());
    &s[..pname.len()]
}

/// `meta.mainProgram`, else `pname`; `None` when neither is there.
fn main_program(ev: &mut Evaluator, attrs: &'static AttrsObj) -> EvalResult<Option<String>> {
    let meta_sym = ev.sym(b"meta");
    let main_sym = ev.sym(b"mainProgram");
    if let Some(m) = attrs.get(meta_sym) {
        let meta = ev.force(m.cell.get())?;
        if let Some(ma) = meta.as_attrs()
            && let Some(mp) = ma.get(main_sym)
        {
            return Ok(Some(program_part(
                ev,
                mp.cell.get(),
                "while evaluating 'meta.mainProgram'",
            )?));
        }
    }
    let pname_sym = ev.sym(b"pname");
    match attrs.get(pname_sym) {
        Some(p) => Ok(Some(program_part(
            ev,
            p.cell.get(),
            "while evaluating 'pname'",
        )?)),
        None => Ok(None),
    }
}

/// One installable's derivation and the outputs it installs.
pub struct Install {
    pub drv: StorePath,
    pub outputs: Vec<String>,
}

/// The derivation a value names, with no output selection
/// (installables.cc:Installable::toDerivations, which ignores the outputs).
/// `what` names the installable in the error a non-derivation gets.
pub fn to_derivation(ev: &mut Evaluator, v: Word, what: &str) -> EvalResult<StorePath> {
    let v = ev.force(v)?;
    let not_a_drv = || {
        Error::boxed(
            ErrorKind::Unsupported,
            format!("the installable '{what}' is not a derivation"),
            Pos::NONE,
        )
    };
    let Some(attrs) = v.as_attrs() else {
        return Err(not_a_drv());
    };
    if !is_derivation(ev, attrs)? {
        return Err(not_a_drv());
    }
    drv_of(ev, attrs)
}

/// The derivation a value names and its outputs to install
/// (get-drvs.cc:queryOutputs, installable-flake.cc:toDerivedPaths):
/// `outputSpecified` picks one, else `meta.outputsToInstall`, else every
/// output for an attr-path installable and `out` for a flake one. `what` names
/// the installable in the error a non-derivation gets.
pub fn to_install(ev: &mut Evaluator, v: Word, what: &str, flake: bool) -> EvalResult<Install> {
    let v = ev.force(v)?;
    let unsupported = |msg: String| Error::boxed(ErrorKind::Unsupported, msg, Pos::NONE);
    let not_a_drv = || unsupported(format!("the installable '{what}' is not a derivation"));
    let Some(attrs) = v.as_attrs() else {
        return Err(not_a_drv());
    };
    if !is_derivation(ev, attrs)? {
        return Err(not_a_drv());
    }
    let drv = drv_of(ev, attrs)?;

    let specified_sym = ev.sym(b"outputSpecified");
    let specified = match attrs.get(specified_sym) {
        Some(a) => ev.force_bool(
            a.cell.get(),
            a.pos,
            "while evaluating the 'outputSpecified' attribute of a derivation",
        )?,
        None => false,
    };
    if specified {
        let o = output_name(ev, attrs, &drv)?;
        return Ok(Install {
            drv,
            outputs: vec![o],
        });
    }
    let meta_sym = ev.sym(b"meta");
    if let Some(m) = attrs.get(meta_sym) {
        let meta = ev.force(m.cell.get())?;
        let to_install_sym = ev.sym(b"outputsToInstall");
        if let Some(ma) = meta.as_attrs()
            && let Some(oti) = ma.get(to_install_sym)
        {
            let mut outputs = string_list(
                ev,
                oti.cell.get(),
                "this derivation has bad 'meta.outputsToInstall'",
                "while evaluating 'meta.outputsToInstall'",
            )?;
            outputs.sort();
            return Ok(Install { drv, outputs });
        }
    }
    if flake {
        return Ok(Install {
            drv,
            outputs: vec!["out".into()],
        });
    }
    let outputs_sym = ev.sym(b"outputs");
    let mut outputs = match attrs.get(outputs_sym) {
        Some(o) => string_list(
            ev,
            o.cell.get(),
            "the 'outputs' attribute of a derivation is not a list",
            "while evaluating the name of an output of a derivation",
        )?,
        None => Vec::new(),
    };
    if outputs.is_empty() {
        outputs.push("out".into());
    }
    outputs.sort();
    Ok(Install { drv, outputs })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuilding_an_equal_derivation_keeps_its_first_attribute() {
        let mut ev = Evaluator::new();
        let src = br#"{
          a = derivation { name = "same"; system = "test"; builder = "/bin/test"; };
          z = derivation { name = "same"; system = "test"; builder = "/bin/test"; };
        }"#;
        let ir = ev.compile_source(b"/aliases.nix", src, b"/", None).unwrap();
        let root = ev.eval(ev.root_env, ir).unwrap();
        let args = ev.empty_attrs();
        let mut roots = Vec::new();
        roots_of(&mut ev, root, args, "", &mut roots).unwrap();
        assert_eq!(roots.len(), 1);
        let info = ev.drv.drvs.get(&roots[0].0).unwrap();
        assert_eq!(info.attr.as_deref(), Some("a"));
        let (file, offset) = ev.file_of(info.pos.unwrap()).unwrap();
        assert_eq!(file.line_col(offset).0, 2);
    }

    /// A root found before the walk fails is kept with the `seen` entry that
    /// stops a later walk from adding it again.
    #[test]
    fn a_failed_walk_keeps_the_roots_it_found() {
        let mut ev = Evaluator::new();
        let src = br#"let d = derivation { name = "d"; system = "test"; builder = "/bin/test"; };
          in [ [ d (throw "bad") ] [ d ] ]"#;
        let ir = ev.compile_source(b"/partial.nix", src, b"/", None).unwrap();
        let both = ev.eval(ev.root_env, ir).unwrap();
        let both = ev.force(both).unwrap().as_list().unwrap().cells();
        let (failing, good) = (both[0].get(), both[1].get());
        let args = ev.empty_attrs();
        let (mut out, mut seen) = (Vec::new(), HashSet::new());
        assert!(get_drvs(&mut ev, failing, args, &mut out, &mut seen).is_err());
        assert_eq!(out.len(), 1);
        get_drvs(&mut ev, good, args, &mut out, &mut seen).unwrap();
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn the_name_a_program_takes_from_a_derivation_name() {
        assert_eq!(drv_pname("treefmt-2.0.0"), "treefmt");
        assert_eq!(drv_pname("nixfmt"), "nixfmt");
        // a dash before a letter is part of the name
        assert_eq!(drv_pname("nixfmt-tree"), "nixfmt-tree");
        assert_eq!(drv_pname("apache-httpd-2.0.48"), "apache-httpd");
        assert_eq!(drv_pname("fmt-e2e-1.0"), "fmt-e2e");
        assert_eq!(drv_pname("x-"), "x-");
    }

    #[test]
    fn default_and_fragment_attr_paths() {
        assert_eq!(
            attr_paths(Prefixes::DevShell, "", "x86_64-linux"),
            [
                "devShells.x86_64-linux.default",
                "devShell.x86_64-linux",
                "packages.x86_64-linux.default",
                "defaultPackage.x86_64-linux"
            ]
        );
        assert_eq!(
            attr_paths(Prefixes::DevShell, "ci", "x86_64-linux"),
            [
                "devShells.x86_64-linux.ci",
                "packages.x86_64-linux.ci",
                "legacyPackages.x86_64-linux.ci",
                "ci"
            ]
        );
        assert_eq!(
            attr_paths(Prefixes::Package, "", "s"),
            ["packages.s.default", "defaultPackage.s"]
        );
        assert_eq!(
            attr_paths(Prefixes::Package, "hello", "s"),
            ["packages.s.hello", "legacyPackages.s.hello", "hello"]
        );
        assert_eq!(
            attr_paths(Prefixes::PackageSet, "", "s"),
            ["packages.s", "legacyPackages.s"]
        );
        assert_eq!(
            attr_paths(Prefixes::PackageSet, "sub", "s"),
            ["packages.s.sub", "legacyPackages.s.sub", "sub"]
        );
        assert_eq!(
            attr_paths(Prefixes::App, "", "s"),
            [
                "apps.s.default",
                "defaultApp.s",
                "packages.s.default",
                "defaultPackage.s"
            ]
        );
        assert_eq!(
            attr_paths(Prefixes::App, "hello", "s"),
            [
                "apps.s.hello",
                "packages.s.hello",
                "legacyPackages.s.hello",
                "hello"
            ]
        );
        for p in [
            Prefixes::Package,
            Prefixes::DevShell,
            Prefixes::PackageSet,
            Prefixes::App,
        ] {
            assert_eq!(attr_paths(p, ".a.b", "s"), ["a.b"]);
        }
        assert_eq!(
            show_attr_paths(&["a".into(), "b".into(), "c".into()]),
            "'a', 'b' or 'c'"
        );
    }
}
