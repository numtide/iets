//! An error's frames turned into text, once it reaches a user. The unwind
//! records facts (`Frame`); this is where they become lines.

use super::{Error, Evaluator, Frame, Pos};
use crate::compile::ir::AttrElemIr;
use crate::log;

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
        let mut trace = Vec::with_capacity(e.trace.len());
        for f in &e.trace {
            match f {
                Frame::Text { pos, msg } => trace.push((rewrite(msg), at(*pos))),
                Frame::Call { lam, name, site } => {
                    let what = match name {
                        Some(n) => format!("while calling '{}'", self.interner.name_str(*n)),
                        None => "while calling anonymous lambda".to_string(),
                    };
                    trace.push((what, at(*lam)));
                    if !site.is_none() {
                        trace.push(("from call site".to_string(), at(*site)));
                    }
                }
                Frame::CallSite { site } => trace.push(("from call site".to_string(), at(*site))),
                Frame::Builtin { name, site } => {
                    trace.push((format!("while calling the '{name}' builtin"), at(*site)))
                }
                Frame::Attr { pos, sym } => {
                    let m = format!(
                        "while evaluating the attribute '{}'",
                        self.interner.name_str(*sym)
                    );
                    trace.push((rewrite(&m), at(*pos)));
                }
                Frame::AttrPath { pos, path } => {
                    let m = format!(
                        "while evaluating the attribute '{}'",
                        self.static_path(path)
                    );
                    trace.push((rewrite(&m), at(*pos)));
                }
                Frame::ListIndex { pos, index } => trace.push((
                    format!("while evaluating list element at index {index}"),
                    at(*pos),
                )),
            }
        }
        log::Report {
            pos: at(e.pos),
            trace,
            hint: e.hint.clone(),
            ..log::Report::new(e.kind.code(), msg)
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
