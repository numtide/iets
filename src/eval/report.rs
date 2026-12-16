//! An error's frames turned into text, once it reaches a user. The unwind
//! records facts (`Frame`); this is where they become lines.

use super::{Error, Evaluator, Frame, Pos};
use crate::compile::ir::AttrElemIr;
use crate::log::{self, TraceLine};
use crate::sys;
use std::env;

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
        let trace = e
            .trace
            .iter()
            .map(|f| self.trace_line(f, &at, rewrite))
            .collect();
        log::Report {
            pos: at(e.pos),
            trace,
            hint: e.hint.clone(),
            cwd: cwd(),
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
