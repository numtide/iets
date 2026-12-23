//! Experimental features, and the warnings of the store side.

use crate::builtins::messages;
use crate::error::{Class, Failed};
use crate::vm::Vm;

pub(crate) fn warn(text: &str) {
    messages::write(format!("warning: {text}\n").as_bytes());
}

impl Vm {
    pub fn has_feature(&self, name: &str) -> bool {
        let is_on = |name: &str| self.options.features.iter().any(|feature| feature == name);
        is_on(name) || name == "fetch-tree" && is_on("flakes")
    }

    /// Fails if an experimental feature is off. `reason` can be empty.
    pub fn need_feature(&mut self, name: &str, reason: &str) -> Result<(), Failed> {
        if self.has_feature(name) {
            return Ok(());
        }
        let reason = if reason.is_empty() { String::new() } else { format!(" ({reason})") };
        let msg = format!(
            "experimental Nix feature '{name}' is disabled{reason}; add '--extra-experimental-features {name}' to enable it"
        );
        Err(self.failed(Class::Eval, msg))
    }

    /// A warning without a position.
    pub fn warn(&mut self, text: &str) {
        if !self.error.is_quiet {
            warn(text);
        }
    }
}
