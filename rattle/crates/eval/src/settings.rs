//! Experimental features, and the warnings of the store side.

use crate::builtins::messages::{self, Level, Message};
use crate::error::{Class, Failed, Msg};
use crate::vm::Vm;

/// All features of Nix 2.36.0. What each one changes in an evaluation is in INTERFACES.md, "The host". A feature that is not
/// here can change the language or a derivation.
const FEATURES: [&str; 20] = [
    "auto-allocate-uids",
    "blake3-hashes",
    "ca-derivations",
    "cgroups",
    "configurable-impure-env",
    "dynamic-derivations",
    "external-builders",
    "fetch-closure",
    "fetch-tree",
    "flakes",
    "git-hashing",
    "impure-derivations",
    "local-overlay-store",
    "mounted-ssh-store",
    "nix-command",
    "parse-toml-timestamps",
    "pipe-operators",
    "read-only-local-store",
    "recursive-nix",
    "verified-fetches",
];

pub fn is_feature(name: &str) -> bool {
    FEATURES.contains(&name)
}

pub fn unknown_feature(features: &[String]) -> Option<&str> {
    features.iter().map(String::as_str).find(|name| !is_feature(name))
}

/// `reason` can be empty.
pub(crate) fn disabled_feature(name: &str, reason: &str) -> Msg {
    let reason = if reason.is_empty() { String::new() } else { format!(" ({reason})") };
    let msg = Msg::new("experimental Nix feature '").shown(name).text("' is disabled").text(&reason);
    msg.text("; add '--extra-experimental-features ").shown(name).text("' to enable it")
}

pub(crate) fn warn(text: &str) {
    if messages::shows(Level::Warning) {
        messages::write(format!("warning: {text}\n").as_bytes());
    }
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
        Err(self.failed(Class::Eval, disabled_feature(name, reason)))
    }

    /// A warning without a position.
    pub fn warn(&mut self, text: &str) {
        if messages::shows(Level::Warning) && self.may_print() {
            if native::host::is_there() { self.say(Message::Warning(text.as_bytes(), None)) } else { warn(text) }
        }
    }

    /// A message for `-v` and `-vv`.
    pub(crate) fn tell(&mut self, level: Level, text: impl FnOnce(&mut Vm) -> Vec<u8>) {
        if messages::shows(level) && self.may_print() {
            messages::log(&text(self));
        }
    }
}
