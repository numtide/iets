//! An error's frames turned into text, once it reaches a user. The unwind
//! records facts (`Frame`); this is where they become lines.

use super::{Detail, Error, ErrorKind, Evaluator, FileInfo, Frame, Pos, ir_pos};
use crate::compile::ir::{AttrElemIr, Ir, IrRef, ParamIr};
use crate::log::{self, TraceLine};
use crate::runtime::{EnvObj, Word};
use crate::store::source::Src;
use crate::syntax::ast::{BinOp, Expr, ExprId, Span};
use crate::syntax::symbol::{FxHashMap, FxHashSet, Sym};
use crate::sys;
use crate::{print, provenance, suggest};
use std::rc::Rc;
use std::{env, ptr};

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
}

/// The longest block of frames a repeat may span: a recursion through a
/// few functions repeats its frames in blocks of a few.
const MAX_PERIOD: usize = 8;

/// A trace of at most this many lines, repeats counted once, is shown whole.
const SHORT_TRACE: usize = 12;

/// The frames nearest the error, which a longer trace always shows.
const NEAREST: usize = 3;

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
    project: Option<Vec<u8>>,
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
        let project = self.project.as_deref();
        *(self.mine.entry(f.base)).or_insert_with(|| ev.in_project(&f.path, project))
    }

    /// The source of `f`, read once. `None` when it cannot be read, or has
    /// changed since it was compiled: its lines would not be the ones the
    /// positions count.
    fn source(&mut self, f: &FileInfo, pos: Pos) -> Option<Rc<[u8]>> {
        let ev = self.ev;
        let read = || {
            let src: Rc<[u8]> = match &f.text {
                Some(t) => Rc::from(&**t),
                None => ev.read_source(&f.path, pos).ok()?.into(),
            };
            (FileInfo::line_table(&src) == f.line_starts).then_some(src)
        };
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
        let src = self.source(f, pos)?;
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
    /// working directory as `./rest`.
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
        // the file by another one
        let evaluated = |p: Pos| {
            let shown = at(p)?;
            let read = self.describe_pos(p);
            (read != shown).then_some((shown, read))
        };
        let all = log::show_trace();
        let mut cx = Cx::new(self);
        let frames = kept(e, all);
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
        let mut hidden = 0;
        let mut hidden_in = Trees::default();
        let mut trace = Vec::with_capacity(steps.len());
        // the frames so far, a repeated block counted as often as it came
        let mut frames = 0;
        for ((s, mine), show) in steps.iter().zip(mine).zip(show) {
            frames += match s {
                Step::Frame(_) => 1,
                Step::Repeat { period, times } => period * times,
                Step::Cycle => 0,
            };
            match (s, show) {
                (Step::Frame(f), false) => {
                    hidden += 1;
                    for (shown, read) in positions(f).into_iter().filter_map(evaluated) {
                        hidden_in.add(&shown, &read);
                    }
                }
                (Step::Repeat { period, times }, false) => hidden += period * times,
                (Step::Frame(f), true) => {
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
                (Step::Repeat { period, times }, true) => {
                    trace.push(TraceLine::new("repeat", repeated(*period, *times), None))
                }
                (Step::Cycle, _) => {
                    // a cycle's frames are the ones before its end, all shown
                    let msg = match frames {
                        0 => continue,
                        1 => "(the frame above forms the cycle)".to_string(),
                        n => format!("(the {n} frames above form the cycle)"),
                    };
                    trace.push(TraceLine::new("cycle", msg, None))
                }
            }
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
        let sources = match rich && provenance::enabled() {
            true => trees.0.into_iter().map(|t| self.source_line(t)).collect(),
            false => Vec::new(),
        };
        log::Report {
            pos: at(e.pos),
            evaluated: read.map(|(_, r)| r),
            trace,
            hint: e.hint.clone(),
            // an eval-jobs error is read away from this directory, so its
            // paths stay whole: `shorten` leaves a path under `/` as it is
            cwd: match rich {
                true => cwd(),
                false => Some("/".to_string()),
            },
            hidden,
            hidden_in: hidden_in.0.into_iter().map(|(label, _)| label).collect(),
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
        let (_, ast) = f.parsed(|| self.source_of(f, e.pos))?;
        let (id, span) = ast.node_at(off, kind)?;
        match ast.expr(id) {
            Expr::Assert { cond, .. } => Some(ast.span(*cond)),
            _ => Some(span),
        }
    }

    /// The source of the file `f`, for parsing it again.
    fn source_of(&self, f: &FileInfo, pos: Pos) -> Option<Vec<u8>> {
        match &f.text {
            Some(t) => Some(t.to_vec()),
            None => self.read_source(&f.path, pos).ok(),
        }
    }

    /// What the report can say about the values an error is about, each
    /// with where the value was defined.
    fn notes(&self, e: &Error) -> Vec<(String, Pos)> {
        match e.detail() {
            Detail::Assert { env, cond } => self.assert_notes(e, env.0, cond).unwrap_or_default(),
            Detail::Concat { env, parts, failed } => (parts.iter())
                .take(usize::from(*failed) + 1)
                .filter_map(|p| self.operand_note(env.0, p, &[], Pos::NONE))
                .collect(),
            Detail::Operand { env, subject, path } => {
                let note = self.operand_note(env.0, subject, path, e.pos);
                note.into_iter().collect()
            }
            _ => Vec::new(),
        }
    }

    /// The value of each operand of a failed comparison in an `assert`,
    /// when the operand is not a literal and already has one.
    fn assert_notes(
        &self,
        e: &Error,
        env: &'static EnvObj,
        cond: IrRef,
    ) -> Option<Vec<(String, Pos)>> {
        let (f, off) = self.file_of(e.pos)?;
        let (src, ast) = f.parsed(|| self.source_of(f, e.pos))?;
        let (id, _) = ast.node_at(off, |x| matches!(x, Expr::Assert { .. }))?;
        let Expr::Assert { cond: c, .. } = ast.expr(id) else {
            return None;
        };
        let Expr::Binary { op, lhs, rhs } = ast.expr(*c) else {
            return None;
        };
        // the compiler turns `a > b` into `b < a`, and `a <= b` into `b >= a`
        let (l, r) = match (op, cond) {
            (BinOp::Eq, Ir::Eq(l, r, _))
            | (BinOp::Ne, Ir::Ne(l, r, _))
            | (BinOp::Lt, Ir::Lt(l, r, _))
            | (BinOp::Ge, Ir::Ge(l, r, _)) => (l, r),
            (BinOp::Gt, Ir::Lt(r, l, _)) | (BinOp::Le, Ir::Ge(r, l, _)) => (l, r),
            _ => return None,
        };
        let note = |x: ExprId, ir: IrRef| {
            if matches!(ir, Ir::Const(_)) {
                return None;
            }
            let w = forced(Evaluator::peek(env, ir)?)?;
            let span = ast.span(x);
            let text = String::from_utf8_lossy(src.get(span.start as usize..span.end as usize)?);
            let value = print::show_value_short(self, w);
            Some((format!("'{}' is {value}", clip(&text)), Pos::NONE))
        };
        Some(
            [note(*lhs, *l), note(*rhs, *r)]
                .into_iter()
                .flatten()
                .collect(),
        )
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
        let (src, ast) = f.parsed(|| self.source_of(f, pos))?;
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
        let (src, ast) = f.parsed(|| self.source_of(f, pos))?;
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

/// The frames a report shows: a lazy value's only with `--show-trace`,
/// and then not one at the error's position or at that of another kind
/// of frame next to it, which says where it is already. Never the frame
/// of the builtin that raised the error where the error says it is, nor
/// that of iets's own lazy import, which no file calls.
fn kept(e: &Error, all: bool) -> Vec<&Frame> {
    let t = &e.trace;
    let said = |j: Option<usize>, pos: Pos| match j.and_then(|j| t.get(j)) {
        Some(Frame::Thunk { .. }) | None => false,
        Some(f) => positions(f).contains(&pos),
    };
    let keep = |(i, f): &(usize, &Frame)| match f {
        Frame::Thunk { pos } => {
            all && *pos != e.pos && !said(i.checked_sub(1), *pos) && !said(Some(i + 1), *pos)
        }
        Frame::Builtin { site, .. } if *i == 0 && *site == e.pos => false,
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
/// one. A longer trace shows the contexts a program gave, the command's
/// input, the `NEAREST` frames, the frames in the project (`mine`), and
/// the repeat counts of shown frames.
fn shown(steps: &[Step], mine: &[bool], all: bool) -> Vec<bool> {
    if all || steps.len() <= SHORT_TRACE {
        return vec![true; steps.len()];
    }
    // the frames of a cycle, which come before its end
    let cycle = steps
        .iter()
        .position(|s| matches!(s, Step::Cycle))
        .unwrap_or(0);
    let mut show = Vec::with_capacity(steps.len());
    let mut frames = 0;
    for (i, s) in steps.iter().enumerate() {
        let keep = match s {
            Step::Frame(f) => {
                frames += 1;
                // what the program was doing, which no other frame says
                let context = matches!(
                    f,
                    Frame::Text { .. } | Frame::Entry { .. } | Frame::Derivation { .. }
                );
                context || frames <= NEAREST || mine[i] || i < cycle
            }
            // a repeat line counts the frames just above it: all or none
            Step::Repeat { period, .. } => {
                let keep = show[i - period..].iter().any(|s| *s);
                if keep {
                    show[i - period..].fill(true);
                }
                keep
            }
            Step::Cycle => true,
        };
        show.push(keep);
    }
    // the line that says what is not shown takes as much room as one frame
    let hidden: usize = (steps.iter().zip(&show))
        .map(|(s, keep)| match (s, keep) {
            (Step::Frame(_), false) => 1,
            (Step::Repeat { period, times }, false) => period * times,
            _ => 0,
        })
        .sum();
    if hidden < 2 {
        return vec![true; steps.len()];
    }
    show
}

fn repeated(period: usize, times: usize) -> String {
    let what = match period {
        1 => "previous frame".to_string(),
        p => format!("previous {p} frames"),
    };
    let s = if times == 1 { "" } else { "s" };
    format!("({what} repeated {times} more time{s})")
}
