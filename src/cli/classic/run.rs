//! `nix run` and `iets run` (src/nix/run.cc): the app or the package an
//! installable names, built, brought to the local store and exec'd with the
//! arguments the user gave. See `docs/reference/classic.md`.

use std::env;
use std::mem;
use std::path::Path;
use std::process::Command;
use std::str;
use std::sync::Arc;

use super::fmt::realise;
use super::nix::{self, Nix};
use super::{MixEnvironment, building, eval_config, fallback, local, store_given};
use crate::cli::{self, Outcome, help};
use crate::sys::process;
use crate::{argv, cachefs, error, log};

const NAME: &str = "nix";

#[derive(Default)]
struct Run {
    n: Nix,
    /// What follows the installable: the arguments of the program.
    args: Vec<String>,
    env: MixEnvironment,
    print_build_logs: bool,
}

/// run.cc: the first positional argument is the installable, before or after
/// the `--`, and the others are the program's.
fn parse(argv: &[String]) -> Result<Run, String> {
    let mut r = Run::default();
    let (env, logs) = (&mut r.env, &mut r.print_build_logs);
    r.n.parse(argv, |_, a, s| match s {
        "-L" | "--print-build-logs" => {
            *logs = true;
            Ok(true)
        }
        _ => env.flag(a, s),
    })?;
    r.env.check()?;
    let mut positional = mem::take(&mut r.n.installables).into_iter();
    r.n.installables = vec![positional.next().unwrap_or_else(|| ".".into())];
    r.args = positional.collect();
    r.n.check_args_with_flake()?;
    Ok(r)
}

/// The installable on a command line that parses and gives the program no
/// arguments.
pub(super) fn installable(argv: &[String]) -> Option<Nix> {
    let r = parse(argv).ok()?;
    r.args.is_empty().then_some(r.n)
}

/// `nix run [INSTALLABLE] [ARGS...]`. `rest` is the arguments after the
/// subcommand; `argv` is the whole command line, for the fallback.
pub fn main(argv: &[String], rest: &[String]) -> i32 {
    match parse(rest) {
        Ok(r) => run(r, Some(argv)),
        Err(reason) => fallback(NAME, argv, &reason),
    }
}

/// `iets run [INSTALLABLE] [ARGS...]` (docs/reference/commands.md).
pub fn cmd_run(argv: &[String]) -> i32 {
    run(parse(argv).unwrap_or_else(|e| help::arg_error(e)), None)
}

fn run(mut r: Run, classic: Option<&[String]>) -> i32 {
    let bail = |why: String| -> i32 {
        match classic {
            Some(argv) => fallback(NAME, argv, &why),
            None => error::Error::Unsupported(why).report(),
        }
    };
    // the builder builds it and the closure comes back, so the program runs
    // from the local store (docs/reference/classic.md)
    let (cfg, transport, options) = match nix::nix_settings(&mut r.n.c, r.n.file.is_some(), true) {
        Ok(t) => t,
        Err(why) => return bail(why),
    };
    // run.cc:execProgramInStore refuses a store that is not a local one
    if store_given(&r.n.c) && transport != local() {
        return bail("'--store' names a store that is not the local one".into());
    }
    let ec = building(eval_config(&r.n.c, &cfg), &transport, &options);
    let run = r.n.run(ec, "nix run", false, false);

    if let Some(hit) = run.hit_result().as_deref().and_then(Remembered::decode)
        && hit.usable()
    {
        return exec(&hit.program, &r);
    }

    let r = Arc::new(r);
    let m = Arc::clone(&r);
    let eval_options = options.clone();
    let (app, plan) = match cli::run_reported(run, move |ev, cache| {
        let (app, plan, paths) = nix::program(ev, &m.n, &eval_options)?;
        // a content-addressed output has no path yet, so nothing can say
        // on a hit that the build still stands
        if let (Some(c), Some(paths)) = (cache, paths)
            && let Some(entry) = (Remembered {
                program: app.program.clone(),
                paths,
            })
            .encode()
        {
            c.write(ev, &entry, false);
        }
        Ok((app, plan))
    }) {
        Outcome::Failed(code) => return code,
        Outcome::Unsupported(why) => return bail(why),
        Outcome::Ok(found) => found,
    };
    let mut built = Vec::new();
    if !app.roots.is_empty() {
        let quiet = r.n.c.quiet || !r.print_build_logs;
        built = match realise(&app.roots, *plan, &transport, &options, quiet) {
            Ok(Some(paths)) => paths,
            Ok(None) => return 1,
            Err(e) => return e.report(),
        };
    }
    exec(&app.resolved(&built), &r)
}

/// The program and each source or output in its string context. A filename
/// can contain newlines, so only NUL separates paths.
struct Remembered {
    program: String,
    paths: Vec<String>,
}

impl Remembered {
    fn decode(bytes: &[u8]) -> Option<Remembered> {
        let mut lines = str::from_utf8(bytes)
            .ok()?
            .split_terminator('\0')
            .map(str::to_string);
        Some(Remembered {
            program: lines.next()?,
            paths: lines.collect(),
        })
    }

    /// Never cache a name that the OS would reject at an embedded NUL.
    fn encode(&self) -> Option<Vec<u8>> {
        if self.program.contains('\0') {
            return None;
        }
        let mut text = format!("{}\0", self.program);
        for path in &self.paths {
            text.push_str(path);
            text.push('\0');
        }
        Some(text.into_bytes())
    }

    /// A cache hit is usable while the store path that holds the program and
    /// every path in its context are still there: nothing roots them, a
    /// collection may have taken one, and a build that failed left none.
    /// The entry may only ever name paths of the store directory
    /// (`cachefs::program_of_output`).
    fn usable(&self) -> bool {
        let there =
            |p: &str| cachefs::output_of_program(p).is_some_and(|out| Path::new(&out).exists());
        there(&self.program) && self.paths.iter().all(|p| there(p))
    }
}

/// app.cc:UnresolvedApp::resolve, then run.cc:execProgramInStore: the program
/// has to be in the store; `argv[0]` is its path, the user's arguments follow,
/// the environment is `MixEnvironment`'s, and this process becomes it.
fn exec(program: &str, r: &Run) -> i32 {
    if cachefs::output_of_program(program).is_none() {
        log::line(&format!(
            "error: app program '{}' is not in the Nix store",
            argv::text(program)
        ));
        return 1;
    }
    let path = argv::os(program);
    let mut cmd = Command::new(&path);
    cmd.args(r.args.iter().map(|a| argv::os(a)))
        .env_clear()
        .envs(r.env.apply(env::vars_os().collect()));
    let e = process::exec(&mut cmd, path);
    log::line(&format!(
        "error: unable to execute '{}': {}",
        argv::text(program),
        error::io_text(&e)
    ));
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_first_positional_is_the_installable() {
        let r = parse(&args(&[".#a", "x", "--", "-y", "--", "z"])).unwrap();
        assert_eq!(r.n.installables, [".#a"]);
        assert_eq!(r.args, ["x", "-y", "--", "z"]);
        let r = parse(&args(&["--", ".#a", "--version"])).unwrap();
        assert_eq!(r.n.installables, [".#a"]);
        assert_eq!(r.args, ["--version"]);
        let r = parse(&args(&["--", "--help"])).unwrap();
        assert_eq!(r.n.installables, ["--help"]);
        assert!(r.args.is_empty());
        let r = parse(&args(&[])).unwrap();
        assert_eq!(r.n.installables, ["."]);
        assert!(r.args.is_empty());
    }

    #[test]
    fn cached_program_and_context_round_trip() {
        let entry = Remembered {
            program: "/nix/store/p/bin/x\ny\r".into(),
            paths: vec!["/nix/store/p".into(), "/nix/store/q".into()],
        };
        let back = Remembered::decode(&entry.encode().unwrap()).unwrap();
        assert_eq!((back.program, back.paths), (entry.program, entry.paths));
        let bad = Remembered {
            program: "/nix/store/p/bin/x\0y".into(),
            paths: vec![],
        };
        assert!(bad.encode().is_none());
    }

    #[test]
    fn a_flag_before_the_dashes_is_not_the_programs() {
        assert_eq!(
            parse(&args(&[".#a", "--version"])).err().unwrap(),
            "'--version' is not implemented"
        );
        assert!(parse(&args(&["-L", "--impure", ".#a"])).is_ok());
        assert_eq!(
            parse(&args(&["--arg", "x", "1", ".#a"])).err().unwrap(),
            "'--arg' and '--argstr' are incompatible with flakes"
        );
        let r = parse(&args(&["--expr", "{ }", "--arg", "x", "1", "a"])).unwrap();
        assert_eq!(r.n.installables, ["a"]);
    }

    #[test]
    fn the_environment_flags_are_checked_as_nix_checks_them() {
        let env = |a: &[&str]| parse(&args(a)).map(|r| r.env.apply(Default::default()));
        let set = env(&["-s", "A", "1", "--set-env-var", "B", "2", "-u", "C"]).unwrap();
        assert_eq!(set.len(), 2);
        assert_eq!(set.get(OsStr::new("A")).unwrap(), "1");
        for (line, why) in [
            (&["-k", "A"][..], "--keep-env-var does not make sense"),
            (&["-i", "-u", "A"], "--unset-env-var does not make sense"),
            (&["-s", "A", "1", "-s", "A", "2"], "Duplicate definition"),
            (&["-s", "A", "1", "-u", "A"], "Cannot unset"),
            (&["-u", "A", "-s", "A", "1"], "Cannot set"),
            (&["-s", "A"], "requires an argument"),
        ] {
            let e = env(line).err().unwrap();
            assert!(e.contains(why), "{line:?}: {e}");
        }
    }
}
