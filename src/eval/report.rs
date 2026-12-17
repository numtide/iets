//! An error's frames turned into text, once it reaches a user. The unwind
//! records facts (`Frame`); this is where they become lines.

use super::{
    Detail, Error, ErrorKind, Evaluator, FileInfo, Frame, HeapEnv, PATH_SEGMENT, Pos, error_pos,
    ir_pos, own_code,
};
use crate::builtins::store_hooks;
use crate::compile::ir::{AttrElemIr, Ir, IrRef, ParamIr};
use crate::log::{self, TraceLine};
use crate::runtime::{EnvObj, Word};
use crate::store::source::Src;
use crate::syntax::ast::{Expr, Span};
use crate::syntax::symbol::{FxHashMap, FxHashSet, Sym};
use crate::sys;
use crate::{print, provenance, suggest};
use std::rc::Rc;
use std::{env, mem, ptr};

/// The trees a report's positions name by another path than the one the
/// evaluator read: each name the text gives, with the tree read, once, in
/// the order they come.
#[derive(Default)]
struct Trees(Vec<(String, String)>);

impl Trees {
    /// The tree of a position the text names `shown`, and the evaluator
    /// read as `read`: what they differ in before their longest common
    /// tail that starts at a `/`.
    fn add(&mut self, shown: &str, read: &str) {
        let tail = (shown.bytes().rev())
            .zip(read.bytes().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let from = shown.len() - tail;
        let Some(slash) = shown.as_bytes()[from..].iter().position(|b| *b == b'/') else {
            return;
        };
        let tail = shown.len() - from - slash;
        let (label, tree) = (&shown[..shown.len() - tail], &read[..read.len() - tail]);
        if !self.0.iter().any(|(l, _)| l == label) {
            self.0.push((label.to_string(), tree.to_string()));
        }
    }

    /// `msg` with the path of a file in each tree named by the tree's label,
    /// as a position names it. A tree's own path keeps its name.
    fn relabel(&self, msg: String) -> String {
        self.0.iter().fold(msg, |msg, (label, tree)| {
            let tree = format!("{tree}/");
            match msg.contains(&tree) {
                true => msg.replace(&tree, &format!("{label}/")),
                false => msg,
            }
        })
    }
}

/// The longest block of frames a repeat may span: a recursion through a
/// few functions repeats its frames in blocks of a few.
const MAX_PERIOD: usize = 8;

/// A trace of at most this many lines, repeats counted once, is shown whole.
const SHORT_TRACE: usize = 12;

/// The frames nearest the error, and nearest the command, which a longer
/// trace always shows.
const NEAREST: usize = 3;
const OUTERMOST: usize = 3;

/// At most this many frames of a longer trace are shown: the first and
/// the last half of the ones it would keep, so its middle is left out.
const MOST: usize = 20;

/// The characters of a source line the text shows; a marked line shows
/// them from `LEAD` before the mark.
const WIDTH: usize = 200;
const LEAD: usize = 80;

/// One line of a trace whose repeats are shown once.
enum Step<'a> {
    Frame(&'a Frame),
    /// The `period` frames before it come `times` more times.
    Repeat {
        period: usize,
        times: usize,
    },
    /// The frames before it form the cycle of an infinite recursion.
    Cycle,
}

/// What one report reads, once each: whether a file is in the project, and
/// the sources of the files it shows.
struct Cx<'a> {
    ev: &'a Evaluator,
    project: Option<&'a [u8]>,
    mine: FxHashMap<u32, bool>,
    sources: FxHashMap<u32, Option<Rc<[u8]>>>,
    /// The file lines the report shows, by file base and line index.
    printed: FxHashSet<(u32, usize)>,
}

impl<'a> Cx<'a> {
    fn new(ev: &'a Evaluator) -> Cx<'a> {
        Cx {
            ev,
            project: ev.project_dir(),
            mine: FxHashMap::default(),
            sources: FxHashMap::default(),
            printed: FxHashSet::default(),
        }
    }

    fn in_project(&mut self, p: Pos) -> bool {
        let ev = self.ev;
        let Some((f, _)) = ev.file_of(p) else {
            return false;
        };
        let project = self.project;
        *(self.mine.entry(f.base)).or_insert_with(|| ev.in_project(&f.path, project))
    }

    /// The source of `f`, read once. `None` when it cannot be read, or has
    /// changed since it was compiled: its lines would not be the ones the
    /// positions count.
    fn source(&mut self, f: &FileInfo) -> Option<Rc<[u8]>> {
        let ev = self.ev;
        let read = || Some(Rc::from(ev.source_of(f)?));
        self.sources.entry(f.base).or_insert_with(read).clone()
    }

    /// The lines at `pos`, with the mark over `span` or over the character
    /// at `pos`, and the bytes the mark covers. With `context`, the lines
    /// around the marked one too; without, `None` when the report already
    /// shows that line.
    fn excerpt(
        &mut self,
        pos: Pos,
        context: bool,
        span: Option<Span>,
    ) -> Option<(log::Excerpt, Span)> {
        let ev = self.ev;
        let (f, off) = ev.file_of(pos)?;
        let src = self.source(f)?;
        let starts = &f.line_starts;
        let Span { start, end } = span.unwrap_or(Span {
            start: off,
            end: off + 1,
        });
        let line = starts.partition_point(|s| *s <= start).saturating_sub(1);
        if !context && self.printed.contains(&(f.base, line)) {
            return None;
        }
        let text = |i: usize| -> &[u8] {
            let from = starts[i] as usize;
            let to = starts.get(i + 1).map_or(src.len(), |s| *s as usize);
            let l = src.get(from..to).unwrap_or_default();
            let l = l.strip_suffix(b"\n").unwrap_or(l);
            l.strip_suffix(b"\r").unwrap_or(l)
        };
        let first = if context {
            line.saturating_sub(1)
        } else {
            line
        };
        // the line after the last newline is empty and not worth a row
        let last = match context && line + 1 < starts.len() {
            true if (starts[line + 1] as usize) < src.len() => line + 1,
            _ => line,
        };
        let marked = text(line);
        let col = (start - starts[line]) as usize;
        // a file saved again with no newline at its end keeps its line
        // table, and its line may now end before the mark
        if col > marked.len() {
            return None;
        }
        let to = (end.saturating_sub(starts[line]) as usize).clamp(col, marked.len());
        let chars = |b: &[u8]| String::from_utf8_lossy(b).chars().count();
        let mut mark = (line - first, chars(&marked[..col]), chars(&marked[col..to]));
        let mut lines = Vec::with_capacity(last - first + 1);
        for i in first..=last {
            self.printed.insert((f.base, i));
            let l = String::from_utf8_lossy(text(i)).into_owned();
            lines.push(match i == line {
                true => cut_around(l, &mut mark.1, &mut mark.2),
                false => cut(l),
            });
        }
        let x = log::Excerpt {
            first_line: first as u32 + 1,
            lines,
            mark,
        };
        let span = Span {
            start,
            end: starts[line] + to as u32,
        };
        Some((x, span))
    }
}

impl Evaluator {
    /// The report of `e`, with `msg` as its message. `at` names a position
    /// and `rewrite` maps a message from the trace as the caller mapped
    /// `msg`. A `rich` report is for the terminal it runs in: it reads the
    /// files it names, for their source lines, and names a file below the
    /// working directory as `./rest`. One that is not, eval-jobs', names a
    /// position as `describe_pos` does.
    pub fn explain(
        &self,
        e: &Error,
        msg: &str,
        at: &dyn Fn(Pos) -> String,
        rewrite: &dyn Fn(&str) -> String,
        rich: bool,
    ) -> log::Report {
        let at = |p: Pos| (!p.is_none()).then(|| at(p));
        // a position by the path the evaluator read, when the text names
        // the file by another one, which only a rich report does
        let evaluated = |p: Pos| {
            if !rich {
                return None;
            }
            let shown = at(p)?;
            let read = self.describe_pos(p);
            (read != shown).then_some((shown, read))
        };
        let all = log::show_trace();
        let mut cx = Cx::new(self);
        let frames = kept(e, all, |p| {
            self.file_of(p).is_some_and(|(f, _)| own_code(&f.path))
        });
        let steps = collapse(&frames);
        let mine: Vec<bool> = (steps.iter())
            .map(|s| match s {
                Step::Frame(f) => positions(f).into_iter().any(|p| cx.in_project(p)),
                Step::Repeat { .. } | Step::Cycle => false,
            })
            .collect();
        let show = shown(&steps, &mine, all);
        // first, so a frame on the same line leaves its line out
        let shown_at = rich
            .then(|| cx.excerpt(e.pos, true, self.error_span(e)))
            .flatten();
        let read = evaluated(e.pos);
        let mut trees = Trees::default();
        if let Some((shown, r)) = &read {
            trees.add(shown, r);
        }
        // an eval-jobs error is read away from this directory, so its paths
        // stay whole: `shorten` leaves a path under `/` as it is
        let cwd = match rich {
            true => cwd(),
            false => Some("/".to_string()),
        };
        let mut hidden = 0;
        // the frames left out since the last line shown, and their trees
        let mut run = (0, Trees::default());
        let mut trace = Vec::with_capacity(steps.len());
        // the frames so far, a repeated block counted as often as it came
        let mut frames = 0;
        for ((s, mine), show) in steps.iter().zip(mine).zip(show) {
            let n = match s {
                Step::Frame(_) => 1,
                Step::Repeat { period, times } => period * times,
                Step::Cycle => 0,
            };
            frames += n;
            if !show {
                hidden += n;
                run.0 += n;
                if let Step::Frame(f) = s {
                    for (shown, read) in positions(f).into_iter().filter_map(evaluated) {
                        run.1.add(&shown, &read);
                    }
                }
                continue;
            }
            if run.0 > 0 {
                let (n, trees) = mem::take(&mut run);
                trace.push(elided(n, trees, cwd.as_deref()));
            }
            match s {
                Step::Frame(f) => {
                    let p = primary(f);
                    let excerpt = (rich && (all || cx.in_project(p)))
                        .then(|| cx.excerpt(p, false, None))
                        .flatten()
                        .map(|(x, _)| x);
                    let mut read = None;
                    for q in positions(f) {
                        if let Some((shown, r)) = evaluated(q) {
                            trees.add(&shown, &r);
                            read = read.or((q == p).then_some(r));
                        }
                    }
                    trace.push(TraceLine {
                        in_project: mine,
                        excerpt,
                        evaluated: read,
                        ..self.trace_line(f, &at, rewrite)
                    })
                }
                Step::Repeat { period, times } => {
                    trace.push(TraceLine::new("repeat", repeated(*period, *times), None))
                }
                Step::Cycle => {
                    // a cycle's frames are the ones before its end
                    let msg = match frames {
                        0 => continue,
                        1 => "(the frame above forms the cycle)".to_string(),
                        n => format!("(the {n} frames above form the cycle)"),
                    };
                    trace.push(TraceLine::new("cycle", msg, None))
                }
            }
        }
        if run.0 > 0 {
            trace.push(elided(run.0, run.1, cwd.as_deref()));
        }
        // the command's own input alone says nothing the command line did not
        if let [t] = &trace[..]
            && t.kind == "entry"
        {
            trace.clear();
        }
        let (excerpt, site) = match shown_at {
            Some((x, span)) => {
                let site = log::Site {
                    start: span.start.into(),
                    end: span.end.into(),
                    replacement: None,
                };
                (Some(x), Some(site))
            }
            None => (None, None),
        };
        let notes = match rich {
            true => self.notes(e),
            false => Vec::new(),
        };
        let notes = (notes.into_iter())
            .map(|(msg, p)| {
                if let Some((shown, r)) = evaluated(p) {
                    trees.add(&shown, &r);
                }
                log::Note { msg, pos: at(p) }
            })
            .collect();
        let named = rich && provenance::enabled();
        if named {
            // a context names a file as the positions do, now that the
            // `sources` lines say what each name stands for
            for t in &mut trace {
                t.msg = trees.relabel(mem::take(&mut t.msg));
            }
        }
        let sources = match named {
            true => trees.0.into_iter().map(|t| self.source_line(t)).collect(),
            false => Vec::new(),
        };
        log::Report {
            pos: at(e.pos),
            evaluated: read.map(|(_, r)| r),
            trace,
            hint: e.hint.clone(),
            cwd,
            hidden,
            excerpt,
            site,
            sources,
            suggestions: self.suggestions(e),
            notes,
            ..log::Report::new(e.kind.code(), msg)
        }
    }

    /// The names closest to the one the error is about, at most 3: a
    /// guess, never a hint.
    fn suggestions(&self, e: &Error) -> Vec<String> {
        let name = |s: &Sym| self.interner.name_str(*s);
        let (word, names): (Sym, Vec<&str>) = match e.detail() {
            Detail::MissingAttr { attrs, name: w } => {
                (*w, attrs.iter().map(|a| name(&a.sym)).collect())
            }
            Detail::UnexpectedArg { lam, name: w } => match &lam.param {
                ParamIr::Formals { formals, .. } => {
                    (*w, formals.iter().map(|f| name(&f.sym)).collect())
                }
                ParamIr::Ident => return Vec::new(),
            },
            Detail::Names { names, name: w } => (*w, names.iter().map(name).collect()),
            _ => return Vec::new(),
        };
        let found = suggest::closest(name(&word), names, 3);
        found.into_iter().map(str::to_string).collect()
    }

    /// The legend line of a tree: where it was fetched from, and whether
    /// the input store holds it.
    fn source_line(&self, (label, evaluated): (String, String)) -> log::SourceLine {
        let known = self.known.under(evaluated.as_bytes()).map(|(_, k)| k);
        let held = known
            .as_ref()
            .and_then(|k| k.origin.as_ref())
            .is_some_and(|o| matches!(o.at.src, Src::Spool { .. }));
        log::SourceLine {
            remote: known.and_then(|k| k.from).map(|r| r.to_string()),
            label,
            evaluated,
            held,
        }
    }

    /// What the error's mark covers: the node its kind is about, found in
    /// the file parsed again. `None` marks one character.
    fn error_span(&self, e: &Error) -> Option<Span> {
        let (f, off) = self.file_of(e.pos)?;
        let kind: fn(&Expr) -> bool = match e.kind {
            ErrorKind::MissingAttr => |x| matches!(x, Expr::Select { .. }),
            ErrorKind::UndefinedVar => |x| matches!(x, Expr::Var(_)),
            ErrorKind::Assert => |x| matches!(x, Expr::Assert { .. }),
            _ => return None,
        };
        // a builtin such as getAttr raised it where it was called, and the
        // node that starts there is the call, not a selection
        if let Some(Frame::Builtin { site, .. }) = e.trace.first()
            && *site == e.pos
        {
            return None;
        }
        let (_, ast) = f.parsed(|| self.source_of(f))?;
        let (id, span) = ast.node_at(off, kind)?;
        match ast.expr(id) {
            Expr::Assert { cond, .. } => Some(ast.span(*cond)),
            _ => Some(span),
        }
    }

    /// The source of the file `f`, read again for the report or a lint's
    /// site, when it is still the source the evaluation read
    /// (`FileInfo::holds`): its lines, spans and names are then the ones
    /// the positions count, and a file replaced since, which may be one the
    /// evaluation could not read, shows nothing. Only a regular file, opened
    /// without blocking: a FIFO the evaluation read is empty now, and a
    /// second open would wait for a writer that is gone.
    pub(crate) fn source_of(&self, f: &FileInfo) -> Option<Vec<u8>> {
        match &f.text {
            Some(t) => Some(t.to_vec()),
            None => (store_hooks::resolve(self, &f.path).read(self, true).ok())
                .filter(|src| f.holds(src)),
        }
    }

    /// What the report can say about the values an error is about, each
    /// with where the value was defined.
    fn notes(&self, e: &Error) -> Vec<(String, Pos)> {
        let note = |env: &HeapEnv, ir: IrRef| self.operand_note(env.0, ir, &[], Pos::NONE);
        match e.detail() {
            Detail::Assert {
                env,
                cond: Ir::Eq(l, r, _) | Ir::Ne(l, r, _) | Ir::Lt(l, r, _) | Ir::Ge(l, r, _),
            } => {
                // in the order they are written: the compiler swaps the
                // operands of `>` and `<=`
                let mut sides = [*l, *r];
                sides.sort_by_key(|s| error_pos(s).0);
                sides.into_iter().filter_map(|s| note(env, s)).collect()
            }
            // the first operand of a `+` made it a join of strings; the
            // operands of an interpolation in between did not fail
            Detail::Concat {
                env,
                parts,
                failed,
                join,
            } => {
                let failed = usize::from(*failed);
                let first = (*join && failed > 0).then_some(0);
                (first.into_iter().chain([failed]))
                    .filter_map(|i| note(env, parts[i]))
                    .collect()
            }
            Detail::Operand { env, subject, path } => {
                let note = self.operand_note(env.0, subject, path, e.pos);
                note.into_iter().collect()
            }
            _ => Vec::new(),
        }
    }

    /// `'cfg.port' is a string: "80"`, with where `port` was defined, for
    /// the value `ir.path` when it selects static names from a variable
    /// and each attribute on the way already has a value. With no `path`,
    /// `ir` must be such a selection or a variable; with one, `at` is the
    /// selection's position.
    fn operand_note(
        &self,
        env: &'static EnvObj,
        ir: IrRef,
        path: &[AttrElemIr],
        at: Pos,
    ) -> Option<(String, Pos)> {
        let statics = |p: &[AttrElemIr]| {
            let name = |e: &AttrElemIr| match e {
                AttrElemIr::Static(sym) => Some(*sym),
                AttrElemIr::Dynamic(_) => None,
            };
            p.iter().map(name).collect::<Option<Vec<_>>>()
        };
        let (subject, names, pos) = match (ir, path) {
            (Ir::Select1 { subject, sym, .. }, []) => (*subject, vec![*sym], ir_pos(ir)),
            (Ir::Select(s) | Ir::SelectCount(s), []) => (s.subject, statics(s.path)?, ir_pos(ir)),
            (Ir::Local { pos, .. }, []) => return self.local_note(env, ir, *pos),
            (_, []) => return None,
            (_, path) => (ir, statics(path)?, at),
        };
        let mut v = forced(Evaluator::peek(env, subject)?)?;
        let mut defined = Pos::NONE;
        for &name in &names {
            let a = v.as_attrs()?.get(name)?;
            v = forced(a.cell.get())?;
            defined = a.pos;
        }
        let (f, off) = self.file_of(pos)?;
        let (src, ast) = f.parsed(|| self.source_of(f))?;
        let (id, span) = ast.node_at(off, |x| matches!(x, Expr::Select { .. }))?;
        let text = |s: Span| {
            src.get(s.start as usize..s.end as usize)
                .map(String::from_utf8_lossy)
        };
        let source = match (path, ast.expr(id)) {
            ([], _) => text(span)?.into_owned(),
            // the names of the selection that came before the one that failed
            (_, Expr::Select { subject, .. }) => {
                let mut s = text(ast.span(*subject))?.into_owned();
                for name in names {
                    s.push('.');
                    s.push_str(self.interner.name_str(name));
                }
                s
            }
            _ => return None,
        };
        let what = v.value_type().name();
        let value = print::show_value_short(self, v);
        Some((format!("'{}' is {what}: {value}", clip(&source)), defined))
    }

    /// `'x' is a string: "80"`, with where `x` was bound, for a variable
    /// at `pos` whose slot already holds a value.
    fn local_note(&self, env: &'static EnvObj, ir: IrRef, pos: Pos) -> Option<(String, Pos)> {
        let v = forced(Evaluator::peek(env, ir)?)?;
        let (f, off) = self.file_of(pos)?;
        let (src, ast) = f.parsed(|| self.source_of(f))?;
        let (id, span) = ast.node_at(off, |x| matches!(x, Expr::Var(_)))?;
        let name = String::from_utf8_lossy(src.get(span.start as usize..span.end as usize)?);
        let defined = ast
            .binder_of(id)
            .map_or(Pos::NONE, |b| Pos(f.base + b.start));
        let what = v.value_type().name();
        let value = print::show_value_short(self, v);
        Some((format!("'{name}' is {what}: {value}"), defined))
    }

    fn trace_line(
        &self,
        f: &Frame,
        at: &dyn Fn(Pos) -> Option<String>,
        rewrite: &dyn Fn(&str) -> String,
    ) -> TraceLine {
        match f {
            Frame::Text { pos, msg } => TraceLine::new("context", rewrite(msg), at(*pos)),
            Frame::Call { lam, name, site } => {
                let msg = match name {
                    Some(n) => format!("while calling '{}'", self.interner.name_str(*n)),
                    None => "while calling anonymous lambda".to_string(),
                };
                match site.is_none() {
                    true => TraceLine::new("call", msg, at(*lam)),
                    false => TraceLine {
                        defined: at(*lam),
                        ..TraceLine::new("call", msg, at(*site))
                    },
                }
            }
            Frame::CallSite { site } => TraceLine::new("call-site", "from call site", at(*site)),
            Frame::Builtin { name, site } => TraceLine::new(
                "builtin",
                format!("while calling the '{name}' builtin"),
                at(*site),
            ),
            Frame::Attr { pos, sym } => {
                let name = self.interner.name_str(*sym);
                let msg = format!("while evaluating the attribute '{name}'");
                TraceLine::new("attr", rewrite(&msg), at(*pos))
            }
            Frame::AttrPath { pos, path } => {
                let msg = format!(
                    "while evaluating the attribute '{}'",
                    self.static_path(path)
                );
                TraceLine::new("attr", rewrite(&msg), at(*pos))
            }
            Frame::ListIndex { pos, index } => TraceLine::new(
                "list",
                format!("while evaluating list element at index {index}"),
                at(*pos),
            ),
            Frame::Entry { what } => {
                TraceLine::new("entry", format!("while evaluating {what}"), None)
            }
            Frame::CycleEnd => unreachable!("collapse makes the end of a cycle a step"),
            Frame::Thunk { pos } => {
                TraceLine::new("thunk", "while evaluating this expression", at(*pos))
            }
            Frame::Derivation { name, pos } => TraceLine::new(
                "derivation",
                format!("while evaluating derivation '{name}'"),
                at(*pos),
            ),
        }
    }

    /// `a.b.c` of a path of static names.
    fn static_path(&self, path: &[AttrElemIr]) -> String {
        let mut out = String::new();
        for (i, e) in path.iter().enumerate() {
            if i > 0 {
                out.push('.');
            }
            if let AttrElemIr::Static(s) = e {
                out.push_str(self.interner.name_str(*s));
            }
        }
        out
    }
}

/// The working directory as positions name files.
fn cwd() -> Option<String> {
    let d = env::current_dir().ok()?;
    Some(String::from_utf8_lossy(&sys::path_to_internal(&d)).into_owned())
}

/// The frames a report shows: it leaves out a frame that says no more than
/// the text around it, or whose code no file a user can open holds.
fn kept(e: &Error, all: bool, own: impl Fn(Pos) -> bool) -> Vec<&Frame> {
    let t = &e.trace;
    let said = |j: Option<usize>, pos: Pos| match j.and_then(|j| t.get(j)) {
        Some(Frame::Thunk { .. }) | None => false,
        Some(f) => positions(f).contains(&pos),
    };
    let own_only = |f: &Frame| {
        let ps = positions(f);
        ps.iter().any(|p| !p.is_none()) && ps.iter().all(|&p| p.is_none() || own(p))
    };
    // the context `builtins.addErrorContext` added, just inside its call
    let context_before = |i: usize| {
        let before = i.checked_sub(1).and_then(|j| t.get(j));
        matches!(before, Some(Frame::Text { pos, .. }) if pos.is_none())
    };
    let keep = |(i, f): &(usize, &Frame)| match f {
        // a lazy value only with `--show-trace`, and not one at the error's
        // position or at that of the frame of another kind next to it
        Frame::Thunk { pos } => {
            all && *pos != e.pos && !said(i.checked_sub(1), *pos) && !said(Some(i + 1), *pos)
        }
        // iets's own Nix code, such as `derivationStrict` in
        // `«derivation-internal»`, unless `--show-trace`
        _ if !all && own_only(f) => false,
        // the builtin that raised the error, where the error says it is
        Frame::Builtin { site, .. } if *i == 0 && *site == e.pos => false,
        // a string part's context at the error, which only repeats its position
        Frame::Text { pos, msg } if *i == 0 && *pos == e.pos && &**msg == PATH_SEGMENT => false,
        // the call of `builtins.addErrorContext` after the context it added,
        // which says what the call was for, unless `--show-trace`
        Frame::Builtin { name, .. } if !all && *name == "__addErrorContext" => !context_before(*i),
        // iets's own lazy import, which no file calls
        Frame::Builtin { name, site } => !(*name == "importRaw" && site.is_none()),
        _ => true,
    };
    t.iter().enumerate().filter(keep).map(|(_, f)| f).collect()
}

/// `frames`, innermost first, with each run of a repeating block shown
/// once and then counted: the first block from the innermost frame on, of
/// the fewest frames, wins.
fn collapse<'a>(frames: &[&'a Frame]) -> Vec<Step<'a>> {
    let mut out = Vec::with_capacity(frames.len());
    let mut i = 0;
    while i < frames.len() {
        if let Frame::CycleEnd = frames[i] {
            out.push(Step::Cycle);
            i += 1;
            continue;
        }
        let Some(p) = (1..=MAX_PERIOD).find(|&p| repeats(frames, i, p, 1)) else {
            out.push(Step::Frame(frames[i]));
            i += 1;
            continue;
        };
        let mut k = 1;
        while repeats(frames, i, p, k + 1) {
            k += 1;
        }
        out.extend(frames[i..i + p].iter().copied().map(Step::Frame));
        out.push(Step::Repeat {
            period: p,
            times: k,
        });
        i += p * (k + 1);
    }
    out
}

/// Whether the `p` frames from `i` come again as the `k`th block after them.
fn repeats(frames: &[&Frame], i: usize, p: usize, k: usize) -> bool {
    let at = i + k * p;
    at + p <= frames.len() && (0..p).all(|j| same(frames[i + j], frames[at + j]))
}

/// Two frames that would print alike: the same kind with the same facts.
fn same(a: &Frame, b: &Frame) -> bool {
    match (a, b) {
        (Frame::Text { pos: p, msg: m }, Frame::Text { pos: q, msg: n }) => p == q && m == n,
        (
            Frame::Call { lam, name, site },
            Frame::Call {
                lam: l,
                name: n,
                site: s,
            },
        ) => lam == l && name == n && site == s,
        (Frame::CallSite { site }, Frame::CallSite { site: s }) => site == s,
        (Frame::Builtin { name, site }, Frame::Builtin { name: n, site: s }) => {
            name == n && site == s
        }
        (Frame::Attr { pos, sym }, Frame::Attr { pos: p, sym: s }) => pos == p && sym == s,
        (Frame::AttrPath { pos, path }, Frame::AttrPath { pos: p, path: q }) => {
            pos == p && ptr::eq(*path, *q)
        }
        (Frame::ListIndex { pos, index }, Frame::ListIndex { pos: p, index: i }) => {
            pos == p && index == i
        }
        (Frame::Entry { what }, Frame::Entry { what: w }) => what == w,
        (Frame::CycleEnd, Frame::CycleEnd) => true,
        (Frame::Thunk { pos }, Frame::Thunk { pos: p }) => pos == p,
        (Frame::Derivation { name, pos }, Frame::Derivation { name: n, pos: p }) => {
            name == n && pos == p
        }
        _ => false,
    }
}

/// Where a frame is: a call is where it was made and where its lambda is.
fn positions(f: &Frame) -> [Pos; 2] {
    match f {
        Frame::Call { lam, site, .. } => [*site, *lam],
        Frame::Text { pos, .. }
        | Frame::Attr { pos, .. }
        | Frame::AttrPath { pos, .. }
        | Frame::ListIndex { pos, .. }
        | Frame::Thunk { pos }
        | Frame::Derivation { pos, .. } => [*pos, Pos::NONE],
        Frame::CallSite { site } | Frame::Builtin { site, .. } => [*site, Pos::NONE],
        Frame::Entry { .. } | Frame::CycleEnd => [Pos::NONE; 2],
    }
}

/// `w` when it holds a value already: the report reads values and never
/// forces one.
fn forced(w: Word) -> Option<Word> {
    if !w.is_thunk() {
        return (w != Word::EMPTY).then_some(w);
    }
    let st = w.thunk_state_cell().get();
    (!st.is_blackhole() && !w.thunk_unforced(st)).then(|| w.thunk_value())
}

/// The text of an operand as a note quotes it: at most 60 characters.
fn clip(text: &str) -> String {
    match text.chars().nth(60) {
        None => text.to_string(),
        Some(_) => text.chars().take(60).chain(['…']).collect(),
    }
}

/// The position a frame prints after `at`.
fn primary(f: &Frame) -> Pos {
    let [p, q] = positions(f);
    if p.is_none() { q } else { p }
}

/// A line of at most `WIDTH` characters, with `…` where it was cut.
fn cut(line: String) -> String {
    match line.chars().nth(WIDTH) {
        None => line,
        Some(_) => line.chars().take(WIDTH).chain(['…']).collect(),
    }
}

/// The marked line, cut to `WIDTH` characters that start `LEAD` before the
/// mark at `col`, `len` long; both are moved to the cut line.
fn cut_around(line: String, col: &mut usize, len: &mut usize) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= WIDTH {
        return line;
    }
    let from = col.saturating_sub(LEAD).min(chars.len() - WIDTH);
    let to = from + WIDTH;
    let mut out = String::new();
    if from > 0 {
        out.push('…');
    }
    out.extend(&chars[from..to]);
    if to < chars.len() {
        out.push('…');
    }
    *len = (*len).min(to.saturating_sub(*col));
    *col = *col - from + usize::from(from > 0);
    out
}

/// Which steps a report shows. A short trace, or any with `all`, shows every
/// one. A longer trace shows the `NEAREST` frames and the `OUTERMOST`
/// ones, the contexts a program gave, the frames in the project (`mine`)
/// and those of a cycle, and the repeat counts of shown frames: at most
/// `MOST` frames, unless only one would be left out. A run of one frame is
/// shown rather than counted.
fn shown(steps: &[Step], mine: &[bool], all: bool) -> Vec<bool> {
    if all || steps.len() <= SHORT_TRACE {
        return vec![true; steps.len()];
    }
    // the frames of a cycle, which come before its end
    let cycle = (steps.iter())
        .position(|s| matches!(s, Step::Cycle))
        .unwrap_or(0);
    let total = (steps.iter())
        .filter(|s| matches!(s, Step::Frame(_)))
        .count();
    let mut show = vec![false; steps.len()];
    let mut k = 0;
    for (i, s) in steps.iter().enumerate() {
        show[i] = match s {
            Step::Frame(f) => {
                k += 1;
                // what the program was doing, which no other frame says
                let context = matches!(
                    f,
                    Frame::Text { .. } | Frame::Entry { .. } | Frame::Derivation { .. }
                );
                let end = k <= NEAREST || k > total.saturating_sub(OUTERMOST);
                end || context || mine[i] || i < cycle
            }
            Step::Cycle => true,
            Step::Repeat { .. } => false,
        };
    }
    // a run of one is shown, so the cap below counts it
    show_lone_frames(steps, &mut show);
    // a repeat line counts the frames just above it: all or none
    let mut grouped = vec![false; steps.len()];
    for (i, s) in steps.iter().enumerate() {
        if let Step::Repeat { period, .. } = s {
            let keep = show[i - period..i].iter().any(|s| *s);
            show[i - period..=i].fill(keep);
            grouped[i - period..i].fill(true);
        }
    }
    // too many to keep: keep the ends of them, and leave out the middle. A
    // repeated block is one unit of its frames, kept or left out whole
    let units: Vec<(usize, usize, usize)> = (0..steps.len())
        .filter(|&i| show[i])
        .filter_map(|i| match steps[i] {
            Step::Frame(_) if !grouped[i] => Some((i, i, 1)),
            Step::Repeat { period, .. } => Some((i - period, i, period)),
            _ => None,
        })
        .collect();
    if units.iter().map(|u| u.2).sum::<usize>() > MOST {
        // the units from one end that fit in half the frames
        let half = |units: &mut dyn Iterator<Item = &(usize, usize, usize)>| {
            let mut n = 0;
            units
                .take_while(|u| {
                    n += u.2;
                    n <= MOST / 2
                })
                .count()
        };
        let front = half(&mut units.iter());
        let back = half(&mut units.iter().rev());
        for &(first, last, _) in &units[front..units.len() - back] {
            show[first..=last].fill(false);
        }
    }
    show_lone_frames(steps, &mut show);
    show
}

/// Shows each run of left-out steps that holds one frame: the line that
/// would count it takes as much room as the frame.
fn show_lone_frames(steps: &[Step], show: &mut [bool]) {
    let mut i = 0;
    while i < steps.len() {
        let start = i;
        let mut frames = 0;
        while i < steps.len() && !show[i] {
            frames += match steps[i] {
                Step::Frame(_) => 1,
                Step::Repeat { period, times } => period * times,
                Step::Cycle => 0,
            };
            i += 1;
        }
        if frames == 1 {
            show[start..i].fill(true);
        }
        i = i.max(start + 1);
    }
}

/// The line that stands for `n` frames left out, with the trees their
/// positions are in: the first two, then how many more.
fn elided(n: usize, trees: Trees, cwd: Option<&str>) -> TraceLine {
    let labels: Vec<String> = (trees.0.into_iter())
        .map(|(label, _)| log::shorten(&label, cwd))
        .collect();
    let trees = match &labels[..] {
        [] => String::new(),
        [a] => format!(" ({a})"),
        [a, b] => format!(" ({a}, {b})"),
        [a, b, rest @ ..] => format!(" ({a}, {b} and {} more)", rest.len()),
    };
    TraceLine::new("hidden", format!("{n} frames not shown{trees}"), None)
}

fn repeated(period: usize, times: usize) -> String {
    let what = match period {
        1 => "previous frame".to_string(),
        p => format!("previous {p} frames"),
    };
    let s = if times == 1 { "" } else { "s" };
    format!("({what} repeated {times} more time{s})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_keeps_a_repeated_block_whole_within_the_most_frames() {
        let frames: Vec<Frame> = (0..26).map(|i| Frame::Thunk { pos: Pos(i) }).collect();
        // frames 10 and 11 come three more times; every frame is the
        // project's, so each would be kept but for the cap
        let mut steps: Vec<Step> = frames.iter().map(Step::Frame).collect();
        steps.insert(
            11,
            Step::Repeat {
                period: 2,
                times: 3,
            },
        );
        let show = shown(&steps, &vec![true; steps.len()], false);
        let frames_shown = (steps.iter().zip(&show))
            .filter(|(s, on)| **on && matches!(s, Step::Frame(_)))
            .count();
        assert!(frames_shown <= MOST, "{frames_shown} frames shown");
        assert_eq!(show[9..=11], [show[9]; 3], "the block whole or not at all");
    }
}
