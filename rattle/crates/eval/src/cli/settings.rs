//! The settings of Nix: `nix.conf`, `$NIX_CONFIG`, `--option NAME VALUE` and `--NAME VALUE`.

use std::collections::BTreeSet;

use nixeval::builtins::messages;
use nixeval::store::{Reference, Refused};
use nixeval::sys;
use nixeval::vm::{Lint, Options};

use crate::cli::args::Stop;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Switch,
    /// 32 bits without a sign.
    Number,
    /// 64 bits without a sign.
    Large,
    /// 64 bits with a sign.
    Signed,
    Text,
    /// `extra-NAME` adds to it.
    List,
}

/// All settings that `nix config show` of Nix 2.36.0 lists. Most of them change nothing here. A name that is not in this
/// list gives a warning.
const SETTINGS: [(Kind, &str); 6] = [
    (
        Kind::Switch,
        "abort-on-warn accept-flake-config allow-dirty allow-dirty-locks allow-import-from-derivation allow-new-privileges
        allow-symlinked-store allow-unsafe-native-code-during-evaluation always-allow-substitutes auto-allocate-uids
        auto-optimise-store builders-use-substitutes compress-build-log debugger-on-trace debugger-on-warn eval-cache
        fallback filetransfer-retry-jitter filter-syscalls fsync-metadata fsync-store-paths http2 http3 ignore-try
        keep-build-log keep-derivations keep-env-derivations keep-failed keep-going keep-outputs
        nix-shell-always-looks-for-shell-nix nix-shell-shebang-arguments-relative-to-script preallocate-contents
        print-missing pure-eval require-drop-supplementary-groups require-sigs restrict-eval run-diff-hook
        sandbox-fallback show-trace substitute sync-before-registering trace-function-calls trace-import-from-derivation
        trace-verbose trust-tarballs-from-git-forges use-case-hack use-cgroups use-registries use-sqlite-wal
        use-xdg-base-directories warn-dirty warn-short-path-literals",
    ),
    (
        Kind::Number,
        "build-hook-kill-timeout build-poll-interval cores download-speed eval-attrset-update-layer-rhs-threshold
        eval-profiler-frequency filetransfer-retry-attempts filetransfer-retry-delay
        filetransfer-retry-delay-rate-limited filetransfer-retry-max-delay id-count max-call-depth
        max-substitution-jobs narinfo-cache-meta-ttl narinfo-cache-negative-ttl narinfo-cache-positive-ttl start-id
        tarball-ttl",
    ),
    (
        Kind::Large,
        "connect-timeout download-buffer-size http-connections log-lines max-build-log-size max-free min-free
        min-free-check-interval nar-buffer-size stalled-download-timeout warn-large-path-threshold",
    ),
    (Kind::Signed, "gc-reserved-space max-silent-time timeout"),
    (
        Kind::Text,
        "bash-prompt bash-prompt-prefix bash-prompt-suffix build-dir build-users-group builders commit-lock-file-summary
        diff-hook eval-profile-file eval-profiler eval-system flake-registry json-log-path lint-absolute-path-literals
        lint-short-path-literals lint-url-literals max-jobs netrc-file post-build-hook pre-build-hook sandbox
        sandbox-build-dir sandbox-dev-shm-size ssl-cert-file store system upgrade-nix-store-path-url user-agent-suffix",
    ),
    (
        Kind::List,
        "access-tokens allowed-impure-host-deps allowed-uris allowed-users build-hook experimental-features
        external-builders extra-platforms hashed-mirrors ignored-acls impure-env nix-path plugin-files sandbox-paths
        secret-key-files substituters system-features trusted-public-keys trusted-substituters trusted-users",
    ),
];

const ALIASES: [(&str, &str); 23] = [
    ("binary-cache-public-keys", "trusted-public-keys"),
    ("binary-caches", "substituters"),
    ("binary-caches-parallel-connections", "http-connections"),
    ("build-chroot-dirs", "sandbox-paths"),
    ("build-compress-log", "compress-build-log"),
    ("build-cores", "cores"),
    ("build-fallback", "fallback"),
    ("build-keep-log", "keep-build-log"),
    ("build-max-jobs", "max-jobs"),
    ("build-max-log-size", "max-build-log-size"),
    ("build-max-silent-time", "max-silent-time"),
    ("build-sandbox-paths", "sandbox-paths"),
    ("build-timeout", "timeout"),
    ("build-use-chroot", "sandbox"),
    ("build-use-sandbox", "sandbox"),
    ("build-use-substitutes", "substitute"),
    ("commit-lockfile-summary", "commit-lock-file-summary"),
    ("download-attempts", "filetransfer-retry-attempts"),
    ("env-keep-derivations", "keep-env-derivations"),
    ("gc-keep-derivations", "keep-derivations"),
    ("gc-keep-outputs", "keep-outputs"),
    ("substitution-max-jobs", "max-substitution-jobs"),
    ("trusted-binary-caches", "trusted-substituters"),
];

const FEATURES: &str = "auto-allocate-uids blake3-hashes ca-derivations cgroups configurable-impure-env dynamic-derivations
    external-builders fetch-closure fetch-tree flakes git-hashing impure-derivations local-overlay-store mounted-ssh-store
    nix-command parse-toml-timestamps pipe-operators read-only-local-store recursive-nix verified-fetches";

/// Why a setting was not changed.
#[derive(PartialEq, Eq, Debug)]
pub enum Problem {
    Unknown,
    Invalid(String),
}

impl Problem {
    pub fn text(&self, name: &str) -> String {
        match self {
            Problem::Unknown => format!("unknown setting '{name}'"),
            Problem::Invalid(text) => text.clone(),
        }
    }
}

/// The settings that change something here.
#[derive(Debug, Default)]
pub struct Settings {
    pub pure: bool,
    pub restrict: bool,
    pub show_trace: bool,
    trace_verbose: bool,
    abort_on_warn: bool,
    refuse_outputs: bool,
    trace_outputs: bool,
    max_call_depth: Option<u32>,
    lints: [Option<Lint>; 3],
    features: Vec<String>,
    system: Option<String>,
    eval_system: String,
    /// If this is `None`, `$NIX_REMOTE` counts.
    store: Option<String>,
    /// The entries of the search path: `PATH` or `PREFIX=PATH`.
    nix_path: Vec<Vec<u8>>,
    /// Names in configuration files that Nix does not know.
    unknown: BTreeSet<String>,
}

fn warn(text: &str) {
    messages::log_warning(format!("warning: {text}").as_bytes());
}

/// The kind of a setting, and whether the value is added.
fn find(name: &str) -> Option<(&str, Kind, bool)> {
    let exact = |name: &str| {
        let (kind, known) = SETTINGS
            .iter()
            .find_map(|&(kind, names)| names.split_whitespace().find(|&n| n == name).map(|n| (kind, n)))?;
        Some((known, kind))
    };
    let name = ALIASES.iter().find(|alias| alias.0 == name).map_or(name, |alias| alias.1);
    if let Some((known, kind)) = exact(name) {
        return Some((known, kind, false));
    }
    match exact(name.strip_prefix("extra-")?) {
        Some((known, Kind::List)) => Some((known, Kind::List, true)),
        _ => None,
    }
}

/// The kind of the setting that `--NAME` changes.
pub fn kind_of(name: &str) -> Option<Kind> {
    find(name).map(|found| found.1)
}

fn switch(name: &str, value: &str) -> Result<bool, Problem> {
    match value {
        "true" | "yes" | "1" => Ok(true),
        "false" | "no" | "0" => Ok(false),
        _ => Err(Problem::Invalid(format!("Boolean setting '{name}' has invalid value '{value}'"))),
    }
}

/// `string2IntWithUnitPrefix` in N/../libutil/include/nix/util/util.hh, with its texts. A product that is too large loses
/// its high bits.
pub fn number(text: &str) -> Result<u64, String> {
    let (digits, factor) = digits_and_factor(text)?;
    let number: Option<u64> = digits.parse().ok();
    number.map(|number| number.wrapping_mul(factor)).ok_or(format!("'{digits}' is not an integer"))
}

/// `number` for the type of a setting. Of a signed number, the result is its bits.
fn number_of_kind(kind: Kind, text: &str) -> Option<u64> {
    let (digits, factor) = digits_and_factor(text).ok()?;
    match kind {
        Kind::Number => digits.parse::<u32>().ok().map(|number| u64::from(number.wrapping_mul(factor as u32))),
        Kind::Signed => digits.parse::<i64>().ok().map(|number| (number as u64).wrapping_mul(factor)),
        _ => digits.parse::<u64>().ok().map(|number| number.wrapping_mul(factor)),
    }
}

fn digits_and_factor(text: &str) -> Result<(&str, u64), String> {
    let unit = text.chars().last().filter(char::is_ascii_alphabetic).map(|unit| unit.to_ascii_uppercase());
    let shift = match unit {
        None => 0,
        Some('K') => 10,
        Some('M') => 20,
        Some('G') => 30,
        Some('T') => 40,
        Some(unit) => return Err(format!("invalid unit specifier '{unit}'")),
    };
    let digits = if unit.is_some() { &text[..text.len() - 1] } else { text };
    Ok((digits, 1 << shift))
}

fn invalid(name: &str, value: &str) -> Problem {
    Problem::Invalid(format!("setting '{name}' has invalid value '{value}'"))
}

fn lint(name: &str, value: &str) -> Result<Lint, Problem> {
    match value {
        "ignore" => Ok(Lint::Ignore),
        "warn" => Ok(Lint::Warn),
        "fatal" => Ok(Lint::Fatal),
        _ => {
            let expected = "(expected 'ignore', 'warn', or 'fatal')";
            Err(Problem::Invalid(format!("option '{name}' has invalid value '{value}' {expected}")))
        }
    }
}

impl Settings {
    /// The files of the machine and of the user, then `$NIX_CONFIG` and `$NIX_PATH`.
    pub fn from_system() -> Result<Settings, Stop> {
        let mut settings = Settings::default();
        settings.abort_on_warn =
            matches!(sys::env(b"NIX_ABORT_ON_WARN").as_deref(), Some(b"1") | Some(b"yes") | Some(b"true"));
        settings.read(&[&directory(b"NIX_CONF_DIR", b"/etc/nix")[..], b"/nix.conf"].concat())?;
        for file in user_files().into_iter().rev() {
            settings.read(&file)?;
        }
        if let Some(text) = sys::env(b"NIX_CONFIG") {
            settings.apply(&text, b"NIX_CONFIG")?;
        }
        if let Some(path) = sys::env(b"NIX_PATH") {
            // Nix joins the entries with spaces and splits them as a setting. So a space ends an entry, and no entry is empty.
            let words = |entry: Vec<u8>| -> Vec<Vec<u8>> {
                entry.split(|c| b" \t\n\r".contains(c)).filter(|word| !word.is_empty()).map(<[u8]>::to_vec).collect()
            };
            settings.nix_path = split_search_path(&path).into_iter().flat_map(words).collect();
        }
        Ok(settings)
    }

    /// The warning for a setting that `--option` did not change.
    pub fn report(&mut self, problem: Problem, name: String) {
        match problem {
            Problem::Unknown => drop(self.unknown.insert(name)),
            Problem::Invalid(text) => warn(&text),
        }
    }

    /// Nix does this after the last option.
    pub fn warn_of_unknown(&self) {
        self.unknown.iter().for_each(|name| warn(&Problem::Unknown.text(name)));
    }

    /// A file that nobody can read is no error, as in Nix.
    fn read(&mut self, path: &[u8]) -> Result<(), Stop> {
        match sys::read_file(path) {
            Ok(text) => self.apply(&text, path),
            Err(_) => Ok(()),
        }
    }

    fn apply(&mut self, text: &[u8], path: &[u8]) -> Result<(), Stop> {
        let mut pairs = Vec::new();
        collect(&String::from_utf8_lossy(text), path, &mut pairs)?;
        let has_search_path = sys::env(b"NIX_PATH").is_some();
        // Another setting can need a feature.
        let is_feature = |name: &str| name.trim_start_matches("extra-") == "experimental-features";
        pairs.sort_by_key(|pair| !is_feature(&pair.0));
        for (name, value) in pairs {
            if has_search_path && name.trim_start_matches("extra-") == "nix-path" {
                continue;
            }
            match self.set(&name, &value) {
                Err(Problem::Unknown) => drop(self.unknown.insert(name)),
                Err(Problem::Invalid(text)) => return Err(Stop::Usage(text)),
                Ok(()) => {}
            }
        }
        Ok(())
    }

    pub fn set(&mut self, name: &str, value: &str) -> Result<(), Problem> {
        let (name, kind, add) = find(name).ok_or(Problem::Unknown)?;
        match kind {
            Kind::Switch => self.set_switch(name, switch(name, value)?),
            Kind::Number | Kind::Large | Kind::Signed => {
                let number = number_of_kind(kind, value).ok_or_else(|| invalid(name, value))?;
                if name == "max-call-depth" {
                    self.max_call_depth = Some(number as u32);
                }
            }
            Kind::Text => self.set_text(name, value)?,
            Kind::List => self.set_list(name, value, add),
        }
        Ok(())
    }

    fn set_switch(&mut self, name: &str, on: bool) {
        match name {
            "pure-eval" => self.pure = on,
            "restrict-eval" => self.restrict = on,
            "show-trace" => self.show_trace = on,
            "trace-verbose" => self.trace_verbose = on,
            "abort-on-warn" => self.abort_on_warn = on,
            "allow-import-from-derivation" => self.refuse_outputs = !on,
            "trace-import-from-derivation" => self.trace_outputs = on,
            "warn-short-path-literals" => {
                let level = if on { "warn" } else { "ignore" };
                warn(&format!("'{name}' is deprecated, use 'lint-short-path-literals = {level}' instead"));
                self.lints[1].get_or_insert(if on { Lint::Warn } else { Lint::Ignore });
            }
            _ => {}
        }
    }

    fn set_text(&mut self, name: &str, value: &str) -> Result<(), Problem> {
        match name {
            "system" => self.system = Some(value.to_string()),
            "eval-system" => self.eval_system = value.to_string(),
            "store" => self.store = Some(value.to_string()),
            "max-jobs" if value != "auto" && value.parse::<u32>().is_err() => {
                let text = "configuration setting 'max-jobs' should be 'auto' or an integer";
                return Err(Problem::Invalid(text.to_string()));
            }
            "lint-url-literals" => self.lints[0] = Some(lint(name, value)?),
            "lint-short-path-literals" => self.lints[1] = Some(lint(name, value)?),
            "lint-absolute-path-literals" => self.lints[2] = Some(lint(name, value)?),
            _ => {}
        }
        Ok(())
    }

    fn set_list(&mut self, name: &str, value: &str, add: bool) {
        let words = value.split_whitespace();
        match name {
            "nix-path" => {
                let entries = words.map(|entry| entry.as_bytes().to_vec());
                if add { self.nix_path.extend(entries) } else { self.nix_path = entries.collect() }
            }
            "experimental-features" => {
                if !add {
                    self.features.clear();
                }
                for feature in words {
                    if FEATURES.split_whitespace().any(|known| known == feature) {
                        self.features.push(feature.to_string());
                        // As in `BaseSetting<std::set<ExperimentalFeature>>::parse` of Nix.
                        self.features.extend((feature == "flakes").then(|| "fetch-tree".to_string()));
                    } else {
                        warn(&format!("unknown experimental feature '{feature}'"));
                    }
                }
            }
            _ => {}
        }
    }

    /// Nix opens both stores, but it asks only the one for the evaluation.
    pub fn store(&self, eval_store: Option<&str>) -> Result<Reference, Stop> {
        let variable = || sys::env(b"NIX_REMOTE").map(|value| String::from_utf8_lossy(&value).into_owned());
        let store = self.store.clone().or_else(variable).unwrap_or("auto".to_string());
        let parse = |text: &str| {
            Reference::parse(text).map_err(|refused| match refused {
                Refused::Usage(text) => Stop::Usage(text),
                Refused::Failure(text) => Stop::Failure(text),
            })
        };
        let store = parse(&store)?;
        eval_store.map_or(Ok(store), parse)
    }

    /// `include` has the values of `-I`.
    pub fn fill(&self, options: &mut Options, include: &[Vec<u8>]) {
        options.pure = self.pure;
        options.trace_verbose = self.trace_verbose;
        options.abort_on_warn = self.abort_on_warn;
        options.refuse_outputs = self.refuse_outputs;
        options.trace_outputs = self.trace_outputs;
        options.max_call_depth = self.max_call_depth.unwrap_or(options.max_call_depth);
        let [urls, short_paths, absolute_paths] = self.lints;
        options.lint_urls = urls.unwrap_or(Lint::Ignore);
        options.lint_short_paths = short_paths.unwrap_or(Lint::Ignore);
        options.lint_absolute_paths = absolute_paths.unwrap_or(Lint::Ignore);
        options.features = self.features.clone();
        if let Some(system) = Some(&self.eval_system).filter(|system| !system.is_empty()).or(self.system.as_ref()) {
            options.system = system.as_bytes().to_vec();
        }
        if !self.pure {
            let entries = include.iter().chain(&self.nix_path).cloned().chain(channels());
            options.search_path = entries.map(|entry| search_entry(&entry)).collect();
        }
    }
}

/// The value of a variable that is not empty, or a default.
pub fn directory(variable: &[u8], default: &[u8]) -> Vec<u8> {
    sys::env(variable).filter(|value| !value.is_empty()).unwrap_or(default.to_vec())
}

/// The first one counts most.
fn user_files() -> Vec<Vec<u8>> {
    let split = |list: &[u8]| -> Vec<Vec<u8>> {
        list.split(|&c| c == b':').filter(|part| !part.is_empty()).map(<[u8]>::to_vec).collect()
    };
    if let Some(files) = sys::env(b"NIX_USER_CONF_FILES") {
        return split(&files);
    }
    let home = sys::env(b"HOME").unwrap_or_default();
    let own = sys::env(b"NIX_CONFIG_HOME")
        .unwrap_or_else(|| [&directory(b"XDG_CONFIG_HOME", &[&home[..], b"/.config"].concat())[..], b"/nix"].concat());
    let shared = sys::env(b"XDG_CONFIG_DIRS").unwrap_or(b"/etc/xdg".to_vec());
    let shared = split(&shared).into_iter().map(|dir| [&dir[..], b"/nix"].concat());
    std::iter::once(own).chain(shared).map(|dir| [&dir[..], b"/nix.conf"].concat()).collect()
}

/// The entries that Nix always adds, if they exist. `getDefaultNixPath` in N/eval-settings.cc.
fn channels() -> Vec<Vec<u8>> {
    let home = sys::env(b"HOME").unwrap_or_default();
    let root = [&directory(b"NIX_STATE_DIR", b"/nix/var/nix")[..], b"/profiles/per-user/root/channels"].concat();
    let own = [&home[..], b"/.nix-defexpr/channels"].concat();
    let nixpkgs = [&root[..], b"/nixpkgs"].concat();
    let mut entries = Vec::new();
    for (prefix, path) in [("", own), ("nixpkgs=", nixpkgs), ("", root)] {
        if sys::stat(&path).is_ok() {
            entries.push([prefix.as_bytes(), &path].concat());
        }
    }
    entries
}

fn search_entry(entry: &[u8]) -> (Vec<u8>, Vec<u8>) {
    match entry.iter().position(|&c| c == b'=') {
        Some(at) => (entry[..at].to_vec(), entry[at + 1..].to_vec()),
        None => (Vec::new(), entry.to_vec()),
    }
}

/// `parseNixPath` in N/eval-settings.cc: a colon ends an entry, but not in an URL.
fn split_search_path(text: &[u8]) -> Vec<Vec<u8>> {
    let mut entries = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let colon = |from: usize| rest[from..].iter().position(|&c| c == b':').map_or(rest.len(), |at| from + at);
        let mut end = colon(0);
        let path = rest[..end].iter().rposition(|&c| c == b'=').map_or(0, |at| at + 1);
        if end < rest.len() && is_url(&rest[path..]) {
            end = colon(end + 1);
        }
        entries.push(rest[..end].to_vec());
        rest = rest.get(end + 1..).unwrap_or_default();
    }
    entries
}

pub fn is_url(text: &[u8]) -> bool {
    const SCHEMES: [&[u8]; 7] = [b"http", b"https", b"file", b"channel", b"git", b"s3", b"ssh"];
    text.starts_with(b"channel:")
        || text.starts_with(b"flake:")
        || SCHEMES.iter().any(|scheme| text.strip_prefix(*scheme).is_some_and(|rest| rest.starts_with(b"://")))
}

/// `parseConfigFiles` in N/../libutil/configuration.cc.
fn collect(text: &str, path: &[u8], pairs: &mut Vec<(String, String)>) -> Result<(), Stop> {
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        let words: Vec<&str> = line.split_ascii_whitespace().collect();
        match &words[..] {
            [] => {}
            ["include", file] => include(file, path, true, pairs)?,
            ["!include", file] => include(file, path, false, pairs)?,
            [name, "=", value @ ..] if !matches!(*name, "include" | "!include") => {
                pairs.push((name.to_string(), value.join(" ")))
            }
            _ => {
                let place = String::from_utf8_lossy(path);
                return Err(Stop::Usage(format!("syntax error in configuration line '{line}' in \"{place}\"")));
            }
        }
    }
    Ok(())
}

fn include(file: &str, from: &[u8], must_exist: bool, pairs: &mut Vec<(String, String)>) -> Result<(), Stop> {
    let path = nixeval::files::joined(nixeval::files::parent(from), file.as_bytes());
    let path = if file.starts_with('/') { file.as_bytes().to_vec() } else { path };
    if sys::stat(&path).is_err() {
        let (path, from) = (String::from_utf8_lossy(&path), String::from_utf8_lossy(from));
        let text = format!("file \"{path}\" included from \"{from}\" not found");
        return if must_exist { Err(Stop::Failure(text)) } else { Ok(()) };
    }
    match sys::read_file(&path) {
        Ok(text) => collect(&String::from_utf8_lossy(&text), &path, pairs),
        Err(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(text: &str) -> Vec<String> {
        let entries = split_search_path(text.as_bytes());
        entries.into_iter().map(|entry| String::from_utf8(entry).unwrap()).collect()
    }

    #[test]
    fn search_paths() {
        assert_eq!(entries("a=b:c::/d:"), ["a=b", "c", "", "/d"]);
        assert_eq!(entries("n=https://x/y:b"), ["n=https://x/y", "b"]);
        assert_eq!(entries("channel:x:flake:y:z"), ["channel:x", "flake:y", "z"]);
        assert_eq!(search_entry(b"a=b=c"), (b"a".to_vec(), b"b=c".to_vec()));
    }

    #[test]
    fn values() {
        let mut settings = Settings::default();
        assert_eq!(settings.set("max-call-depth", "1k"), Ok(()));
        assert_eq!(settings.max_call_depth, Some(1024));
        assert_eq!(settings.set("show-trace", "yes"), Ok(()));
        assert!(settings.show_trace);
        assert_eq!(settings.set("extra-experimental-features", "flakes"), Ok(()));
        assert_eq!(settings.features, ["flakes", "fetch-tree"]);
        assert_eq!(settings.set("extra-pure-eval", "true"), Err(Problem::Unknown));
        assert_eq!(settings.set("extra-platforms", "a"), Ok(()));
        assert_eq!(settings.set("build-cores", "x"), Err(invalid("cores", "x")));
    }

    #[test]
    fn configuration_lines() {
        let mut pairs = Vec::new();
        collect("# a\nsystem = x  y # z\n\nsandbox =\n!include /no/such/file\n", b"/c", &mut pairs).unwrap();
        assert_eq!(pairs, [("system".to_string(), "x y".to_string()), ("sandbox".to_string(), String::new())]);
        assert_eq!(
            collect("a b", b"/c", &mut pairs),
            Err(Stop::Usage("syntax error in configuration line 'a b' in \"/c\"".to_string()))
        );
    }
}
