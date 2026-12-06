//! Classic mode: iets installed under Nix's own command names, with an exec
//! fallback to the real binary for everything it does not implement.
//! See `docs/reference/classic.md`.

pub mod build;
pub mod develop;
pub mod drvshow;
pub mod fmt;
pub mod instantiate;
pub mod nix;
pub mod run;
pub mod shell;

use crate::session::exit;
use crate::sys::process;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::process::Command;

use crate::cli::{EvalArgs, EvalFlags, abs_path, eval_flag, full_includes, jobs};
use crate::config::{self, Config};
use crate::eval::{self, EvalConfig, EvalResult, Evaluator, Pos};
use crate::remote::worker::{Options, Transport, default_socket};
use crate::runtime::Word;
use crate::session::Session;
use crate::settings::{NixFallback, builders};
use crate::{api, argv, ignored, lint, log, nixbin};

/// The command names iets answers to when it is installed as classic Nix.
pub const NAMES: &[&str] = &[
    "nix-instantiate",
    "nix-build",
    "nix-eval-jobs",
    "nix-shell",
    "nix",
];

/// Runs the classic command `name`. `argv` is everything after `argv[0]`.
pub fn dispatch(name: &str, argv: &[String]) -> i32 {
    log::set_classic();
    if Session::current().settings().nix_fallback == NixFallback::Always {
        fallback(name, argv, "nix-fallback is always");
    }
    match name {
        "nix-instantiate" => instantiate::main(argv),
        "nix-build" => build::main(argv),
        "nix-shell" => shell::main(argv),
        "nix-eval-jobs" => jobs::cmd_eval_jobs(argv),
        _ => nix::main(argv),
    }
}

/// Execs the real `name` with the same arguments. `nix-fallback = never` makes
/// this an error instead, so a test can see which cases fall back.
pub fn fallback(name: &str, argv: &[String], reason: &str) -> ! {
    log::line(&format!("iets: falling back to {name}: {reason}"));
    if Session::current().settings().nix_fallback == NixFallback::Never {
        log::line(&format!("iets: nix-fallback is never, not running {name}"));
        exit(1)
    }
    let Some(real) = nixbin::real(name) else {
        eprintln!("iets: cannot fall back to {name}: not found on PATH");
        exit(1)
    };
    let mut cmd = Command::new(&real);
    cmd.args(argv.iter().map(|a| argv::os(a)));
    let e = process::exec(&mut cmd, name);
    eprintln!("iets: cannot exec '{}': {e}", real.display());
    exit(1)
}

/// The flags `nix-instantiate` and `nix-build` share (`MixEvalArgs` plus the
/// settings aliases of `LegacyArgs`).
#[derive(Default)]
pub struct Common {
    pub flags: EvalFlags,
    pub files: Vec<String>,
    /// `-E`: the positional arguments are expressions, not paths.
    pub from_args: bool,
    pub quiet: bool,
}

/// A cursor over the command line; a flag without its value falls back, because
/// the real nix reports that better than a second usage message would.
pub struct Argv<'a> {
    pub all: &'a [String],
    pub i: usize,
}

impl Argv<'_> {
    pub fn value(&mut self, flag: &str) -> Result<String, String> {
        self.i += 1;
        self.all
            .get(self.i)
            .cloned()
            .ok_or_else(|| format!("'{flag}' requires an argument"))
    }

    /// `-j` and `--cores` set a setting, so the value is the setting's: an
    /// integer in a 32-bit field, and `auto` for `max-jobs`.
    fn number(&mut self, flag: &str, setting: &str) -> Result<String, String> {
        let v = self.value(flag)?;
        config::check_value(setting, &v)
            .map(|()| v.clone())
            .map_err(|e| e.to_string())
    }
}

/// command.cc:MixEnvironment: the flags of `nix develop` and `nix run` that
/// change the environment of the program they start.
#[derive(Default)]
pub struct MixEnvironment {
    ignore: bool,
    keep: Vec<String>,
    set: Vec<(String, String)>,
    unset: Vec<String>,
}

impl MixEnvironment {
    /// `Ok(true)`: consumed. `Ok(false)`: not one of ours. `Err`: a usage
    /// error, in Nix's words.
    pub fn flag(&mut self, a: &mut Argv, s: &str) -> Result<bool, String> {
        match s {
            "-i" | "--ignore-env" | "--ignore-environment" => self.ignore = true,
            "-k" | "--keep" | "--keep-env-var" => self.keep.push(a.value(s)?),
            "-u" | "--unset" | "--unset-env-var" => {
                let name = a.value(s)?;
                if self.set.iter().any(|(n, _)| *n == name) {
                    return Err(format!(
                        "Cannot unset environment variable '{name}' that is set with '--set-env-var'"
                    ));
                }
                self.unset.push(name);
            }
            "-s" | "--set-env-var" => {
                let name = a.value(s)?;
                let value = a.value(s)?;
                if self.unset.contains(&name) {
                    return Err(format!(
                        "Cannot set environment variable '{name}' that is unset with '--unset-env-var'"
                    ));
                }
                if self.set.iter().any(|(n, _)| *n == name) {
                    return Err(format!(
                        "Duplicate definition of environment variable '{name}' with '--set-env-var' is ambiguous"
                    ));
                }
                self.set.push((name, value));
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The checks `setEnviron` makes before it changes anything.
    pub fn check(&self) -> Result<(), String> {
        if self.ignore && !self.unset.is_empty() {
            return Err("--unset-env-var does not make sense with --ignore-env".into());
        }
        if !self.ignore && !self.keep.is_empty() {
            return Err("--keep-env-var does not make sense without --ignore-env".into());
        }
        Ok(())
    }

    /// `setEnviron` on `env`: `--ignore-env` first, then the variables that
    /// are set, then those that are unset.
    pub fn apply(&self, mut env: BTreeMap<OsString, OsString>) -> BTreeMap<OsString, OsString> {
        if self.ignore {
            env.retain(|k, _| self.keep.iter().any(|n| OsStr::new(n) == k));
        }
        for (n, v) in &self.set {
            env.insert(n.into(), v.into());
        }
        for n in &self.unset {
            env.remove(OsStr::new(n));
        }
        env
    }
}

/// `Ok(true)`: consumed. `Ok(false)`: not one of ours. `Err`: fall back.
pub fn common_flag(c: &mut Common, a: &mut Argv, s: &str) -> Result<bool, String> {
    if eval_flag(&mut c.flags, s, || a.value(s))? {
        return Ok(true);
    }
    let set = &mut c.flags.overrides;
    match s {
        "-E" | "--expr" => c.from_args = true,
        "-j" | "--max-jobs" => set.push(("max-jobs".into(), a.number(s, "max-jobs")?)),
        "--cores" => set.push(("cores".into(), a.number(s, "cores")?)),
        "-k" => set.push(("keep-going".into(), "true".into())),
        "-K" => set.push(("keep-failed".into(), "true".into())),
        "--quiet" => c.quiet = true,
        "-v" | "--verbose" => ignored::flag("--verbose", ignored::ONE_LOG_LEVEL),
        // `--indirect` does nothing in Nix either (nix-build.cc: "obsolete").
        // Only nix-instantiate has the GC warning, and it takes that flag itself.
        "--no-gc-warning" | "--indirect" => {}
        _ => match config::flag(s) {
            Some((name, Some(v))) => set.push((name.into(), v.into())),
            Some((name, None)) => set.push((name.into(), a.value(s)?)),
            None => return Ok(false),
        },
    }
    Ok(true)
}

/// Where the builds go, from the `store` setting. `system` is the `system=`
/// default a `grpc://` URL takes.
pub fn transport_of(store: &str, system: &str) -> Result<Transport, String> {
    match store {
        "auto" | "" | "daemon" => Ok(Transport::Unix(default_socket())),
        s if s.starts_with("unix://") || s.starts_with("ssh-ng://") || s.starts_with("grpc://") => {
            Transport::parse_checked(s, system)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("cannot parse the store URL '{s}'"))
        }
        s => Err(format!(
            "store '{s}' is not supported; iets speaks the worker protocol and grpc:// only"
        )),
    }
}

/// `Config::load` plus the transport and `SetOptions` values it implies. The
/// build target is `--store` or `--option store` when the command line gave
/// one, else the `builder` setting, else nix.conf's `store` (docs/reference/settings.md).
pub fn settings(c: &Common) -> Result<(Config, Transport, Options), String> {
    settings_with(c, true)
}

/// `settings` for a command that builds nothing on a builder: a shell, whose
/// inputs belong in the local store where it runs, and `nix-instantiate`.
/// The `builder` setting is skipped; `--store` still wins.
pub fn shell_settings(c: &Common) -> Result<(Config, Transport, Options), String> {
    settings_with(c, false)
}

fn settings_with(c: &Common, use_builder: bool) -> Result<(Config, Transport, Options), String> {
    // a nix.conf Nix itself refuses is no reason to hand it to Nix: it stops
    // at the same value with the same text (config-impl.hh:151)
    let cfg = Config::read(&c.flags.overrides).unwrap_or_else(|e| exit(e.report()));
    if let Some(name) = cfg.left_to_nix() {
        return Err(format!("the setting '{name}' is not implemented"));
    }
    cfg.announce();
    let url = if use_builder {
        let flag = store_given(c).then(|| cfg.store());
        // Classic mode addresses one store, as the tool it stands in for
        // does. Placing across several is `iets build`'s (docs/reference/classic.md).
        let specs = builders(flag.as_deref(), &cfg);
        if let [first, rest @ ..] = specs.as_slice()
            && !rest.is_empty()
        {
            let names: Vec<&str> = rest.iter().map(|s| s.url.as_str()).collect();
            log::line(&format!(
                "warning: classic mode builds on one place: using '{}', ignoring {}",
                first.url,
                names.join(", ")
            ));
        }
        specs
            .first()
            .map(|s| s.url.clone())
            .unwrap_or_else(|| cfg.store())
    } else {
        cfg.store()
    };
    let transport = transport_of(&url, &cfg.system())?;
    if matches!(transport, Transport::Grpc(_)) {
        config::note_grpc(&c.flags.overrides);
    }
    let options = Options::try_from(&cfg).map_err(|e| e.to_string())?;
    Ok((cfg, transport, options))
}

/// `--store` names the store the outputs belong to. Without it the builder
/// stands in for the local store, as a build hook does, so outputs come back
/// even under `--no-link`.
pub fn store_given(c: &Common) -> bool {
    c.flags.overrides.iter().any(|(k, _)| k == "store")
}

/// The local daemon, where GC roots, out-links and `--add-root` registrations
/// go whatever `builder` says (docs/reference/classic.md).
pub fn local() -> Transport {
    Transport::Unix(default_socket())
}

/// The evaluator configuration: the search path, the `system` setting and
/// `pure-eval`.
pub fn eval_config(c: &Common, cfg: &Config) -> EvalConfig {
    eval_config_with(c, cfg, &EvalArgs::new())
}

/// `eval_config` with the IR cache of a command's own cache flags: the
/// default one is not opened, which would make its directory.
pub fn eval_config_with(c: &Common, cfg: &Config, cache: &EvalArgs) -> EvalConfig {
    let pure = c
        .flags
        .pure
        .unwrap_or_else(|| cfg.bool("pure-eval").ok().flatten().unwrap_or(false));
    let cwd = api::cwd();
    let entry = match (c.from_args, c.files.first()) {
        (false, Some(f)) => eval::dir_of(&abs_path(f, &cwd)).to_vec(),
        _ => cwd,
    };
    // the root alone feeds the provenance fallback
    EvalConfig::new()
        .system(&cfg.system())
        .pure(pure)
        .search_path(full_includes(&c.flags.includes))
        .ir_cache(cache.ir_cache())
        .lints(lint::Config::off())
        .lint_root(&entry)
}

/// `ec` that builds imports on `transport` with the command's own `options`.
pub fn building(ec: EvalConfig, transport: &Transport, options: &Options) -> EvalConfig {
    ec.builds(true)
        .builder_transport(transport.clone())
        .builder_options(Some(options.clone()))
}

/// Nix reads `--file -` from stdin. Delegate before looking up a cached result.
pub(super) fn check_file(file: Option<&str>) -> Result<(), String> {
    if file == Some("-") {
        return Err("reading the expression from stdin is not implemented".into());
    }
    Ok(())
}

/// `lookupFileArg`: `<name>` goes through the search path, anything else is a
/// path relative to the working directory.
pub fn lookup_file_arg(ev: &mut Evaluator, f: &str, cwd: &[u8]) -> EvalResult<Vec<u8>> {
    if f.len() > 2 && f.starts_with('<') && f.ends_with('>') {
        let entries = ev.search_path().to_vec();
        return ev.find_file(&entries, &f.as_bytes()[1..f.len() - 1], Pos::NONE);
    }
    Ok(abs_path(f, cwd))
}

/// One of the positional arguments, evaluated: an expression under `-E`,
/// otherwise a file (a directory resolves to its `default.nix`).
pub fn eval_input(ev: &mut Evaluator, c: &Common, file: &str, cwd: &[u8]) -> EvalResult<Word> {
    if c.from_args {
        ev.eval_string(file, cwd)
    } else {
        let p = lookup_file_arg(ev, file, cwd)?;
        ev.eval_file(&p, Pos::NONE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag(line: &[&str]) -> Result<bool, String> {
        let all: Vec<String> = line.iter().map(|s| s.to_string()).collect();
        let mut a = Argv { all: &all, i: 0 };
        nix::global_flag(&mut Common::default(), &mut a, &all[0])
    }

    /// An import builds on the command's store as its URL says, not on the
    /// display name, which drops the SSH parameters.
    #[test]
    fn an_import_builds_on_the_whole_store_url() {
        let url =
            "ssh-ng://u@host:2222?remote-program=/opt/nix/bin/nix-daemon&ssh-key=/k&compress=true";
        let t = transport_of(url, config::DEFAULT_SYSTEM).unwrap();
        assert!(matches!(
            &t,
            Transport::Ssh {
                port: Some(2222),
                key: Some(_),
                compress: true,
                ..
            }
        ));
        let ev = building(EvalConfig::new(), &t, &Options::default()).build();
        let builder = format!("{:?}", ev.realise.builder());
        assert_eq!(builder, format!("Transport({t:?})"));
    }

    #[test]
    fn every_setting_is_a_flag() {
        let set = |line: &[&str]| {
            let all: Vec<String> = line.iter().map(|s| s.to_string()).collect();
            let (mut c, mut a) = (Common::default(), Argv { all: &all, i: 0 });
            let took = common_flag(&mut c, &mut a, &all[0]);
            (took, a.i, c.flags.overrides)
        };
        for (line, values, name, value) in [
            (&["--store", "daemon"][..], 1, "store", "daemon"),
            (&["--extra-substituters", "s"], 1, "extra-substituters", "s"),
            (&["--keep-going"], 0, "keep-going", "true"),
            (&["--no-keep-going"], 0, "keep-going", "false"),
            (&["--relaxed-sandbox"], 0, "sandbox", "relaxed"),
        ] {
            let want = vec![(name.to_string(), value.to_string())];
            assert_eq!(set(line), (Ok(true), values, want), "{line:?}");
        }
        // `--no-` is for Booleans, `--extra-` for lists, and an alias has no flag
        for f in ["--no-store", "--extra-store", "--build-cores"] {
            assert_eq!(set(&[f, "x"]), (Ok(false), 0, vec![]), "{f}");
        }
    }

    #[test]
    fn a_flag_with_no_effect_is_noted_and_one_that_holds_is_not() {
        assert_eq!(flag(&["--accept-flake-config"]), Ok(true));
        assert_eq!(flag(&["--eval-store", "auto"]), Ok(true));
        assert!(flag(&["--eval-store", "ssh-ng://b"]).is_err());
        assert_eq!(
            flag(&["--extra-experimental-features", "nix-command flakes"]),
            Ok(true)
        );
        assert_eq!(
            flag(&["--experimental-features", "parse-toml-timestamps"]),
            Ok(true)
        );
        let all = vec!["-v".to_string()];
        let mut a = Argv { all: &all, i: 0 };
        for f in ["-v", "--verbose", "--no-gc-warning", "--indirect"] {
            assert_eq!(common_flag(&mut Common::default(), &mut a, f), Ok(true));
        }
        let noted = ignored::noted("ignored-flag");
        for f in ["--accept-flake-config", "--eval-store", "--verbose"] {
            assert_eq!(noted.iter().filter(|n| *n == f).count(), 1, "{f}");
        }
        for f in [
            "-v",
            "--no-gc-warning",
            "--indirect",
            "--extra-experimental-features",
        ] {
            assert!(!noted.iter().any(|n| n == f), "{f}");
        }
    }
}
