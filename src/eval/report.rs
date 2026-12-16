//! An error's frames turned into text, once it reaches a user. The unwind
//! records facts (`Frame`); this is where they become lines.

use super::{Error, Evaluator, Frame, Pos};
use crate::compile::ir::AttrElemIr;
use crate::log::{self, TraceLine};
use crate::syntax::symbol::FxHashMap;
use crate::sys;
use std::{env, ptr};

/// The longest block of frames a repeat may span: a recursion through a
/// few functions repeats its frames in blocks of a few.
const MAX_PERIOD: usize = 8;

/// A trace of at most this many lines, repeats counted once, is shown whole.
const SHORT_TRACE: usize = 12;

/// The frames nearest the error, which a longer trace always shows.
const NEAREST: usize = 3;

/// One line of a trace whose repeats are shown once.
enum Step<'a> {
    Frame(&'a Frame),
    /// The `period` frames before it come `times` more times.
    Repeat {
        period: usize,
        times: usize,
    },
}

impl Evaluator {
    /// The report of `e`, with `msg` as its message. `at` names a position
    /// and `rewrite` maps a message from the trace as the caller mapped
    /// `msg`.
    pub fn explain(
        &self,
        e: &Error,
        msg: &str,
        at: &dyn Fn(Pos) -> String,
        rewrite: &dyn Fn(&str) -> String,
    ) -> log::Report {
        let at = |p: Pos| (!p.is_none()).then(|| at(p));
        let steps = collapse(&e.trace);
        let project = self.project_dir();
        let mut memo = FxHashMap::default();
        let mut in_project = |p: Pos| match self.file_of(p) {
            Some((f, _)) => *(memo.entry(f.base))
                .or_insert_with(|| self.in_project(&f.path, project.as_deref())),
            None => false,
        };
        let mine: Vec<bool> = (steps.iter())
            .map(|s| match s {
                Step::Frame(f) => positions(f).into_iter().any(&mut in_project),
                Step::Repeat { .. } => false,
            })
            .collect();
        let show = shown(&steps, &mine, log::show_trace());
        let mut hidden = 0;
        let mut trace = Vec::with_capacity(steps.len());
        for ((s, mine), show) in steps.iter().zip(mine).zip(show) {
            match (s, show) {
                (Step::Frame(_), false) => hidden += 1,
                (Step::Repeat { period, times }, false) => hidden += period * times,
                (Step::Frame(f), true) => trace.push(TraceLine {
                    in_project: mine,
                    ..self.trace_line(f, &at, rewrite)
                }),
                (Step::Repeat { period, times }, true) => {
                    trace.push(TraceLine::new("repeat", repeated(*period, *times), None))
                }
            }
        }
        // the command's own input alone says nothing the command line did not
        if let [t] = &trace[..]
            && t.kind == "entry"
        {
            trace.clear();
        }
        log::Report {
            pos: at(e.pos),
            trace,
            hint: e.hint.clone(),
            cwd: cwd(),
            hidden,
            ..log::Report::new(e.kind.code(), msg)
        }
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

/// `frames`, innermost first, with each run of a repeating block shown
/// once and then counted: the first block from the innermost frame on, of
/// the fewest frames, wins.
fn collapse(frames: &[Frame]) -> Vec<Step<'_>> {
    let mut out = Vec::with_capacity(frames.len());
    let mut i = 0;
    while i < frames.len() {
        let Some(p) = (1..=MAX_PERIOD).find(|&p| repeats(frames, i, p, 1)) else {
            out.push(Step::Frame(&frames[i]));
            i += 1;
            continue;
        };
        let mut k = 1;
        while repeats(frames, i, p, k + 1) {
            k += 1;
        }
        out.extend(frames[i..i + p].iter().map(Step::Frame));
        out.push(Step::Repeat {
            period: p,
            times: k,
        });
        i += p * (k + 1);
    }
    out
}

/// Whether the `p` frames from `i` come again as the `k`th block after them.
fn repeats(frames: &[Frame], i: usize, p: usize, k: usize) -> bool {
    let at = i + k * p;
    at + p <= frames.len() && (0..p).all(|j| same(&frames[i + j], &frames[at + j]))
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
        | Frame::ListIndex { pos, .. } => [*pos, Pos::NONE],
        Frame::CallSite { site } | Frame::Builtin { site, .. } => [*site, Pos::NONE],
        Frame::Entry { .. } => [Pos::NONE; 2],
    }
}

/// Which steps a report shows. A short trace, or any with `all`, shows every
/// one. A longer trace shows the contexts a program gave, the command's
/// input, the `NEAREST` frames, the frames in the project (`mine`), and
/// the repeat counts of shown frames.
fn shown(steps: &[Step], mine: &[bool], all: bool) -> Vec<bool> {
    if all || steps.len() <= SHORT_TRACE {
        return vec![true; steps.len()];
    }
    let mut show = Vec::with_capacity(steps.len());
    let mut frames = 0;
    for (i, s) in steps.iter().enumerate() {
        let keep = match s {
            Step::Frame(f) => {
                frames += 1;
                let context = matches!(f, Frame::Text { .. } | Frame::Entry { .. });
                context || frames <= NEAREST || mine[i]
            }
            Step::Repeat { period, .. } => show[i - period..].iter().any(|s| *s),
        };
        show.push(keep);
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
