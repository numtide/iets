//! The tracing evaluation cache (docs/explanation/caching.md): a hit prints
//! the same output, every kind of change misses, uncacheable and failed runs
//! write nothing, and each cache flag turns off the store it names.
#![cfg(unix)]

mod hermetic;

use hermetic::{Iets, stderr, stdout};
use rstest::{fixture, rstest};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use std::{fs, io};

use tempfile::TempDir;

struct Run {
    rc: i32,
    out: String,
    /// the `cache:` lines, joined
    status: String,
    /// the `re-evaluating:` line of an invalidation
    why: String,
}

struct Work {
    dir: TempDir,
    bin: Iets,
}

#[fixture]
fn work() -> Work {
    Work {
        dir: tempfile::tempdir().unwrap(),
        bin: hermetic::bin(),
    }
}

impl Work {
    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn s(&self, rel: &str) -> String {
        self.path(rel).to_str().unwrap().to_string()
    }

    /// Give each write a distinct, old mtime. Its ctime still records the update.
    fn write(&self, rel: &str, text: &str) -> String {
        static CLOCK: AtomicU64 = AtomicU64::new(1_000_000_000);
        let p = self.path(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, text).unwrap();
        let s = p.to_str().unwrap().to_string();
        touch(CLOCK.fetch_add(1, Ordering::Relaxed), &[&s]);
        s
    }

    fn iets(&self) -> Command {
        let mut c = self.bin.cmd();
        c.env("IETS_CACHE_DIR", self.path("cache"))
            .env("CACHETEST_VAR", "one")
            .current_dir(env!("CARGO_MANIFEST_DIR"));
        c
    }

    /// `iets eval --impure --strict --timings ARGS`. The workload observes
    /// the environment and the search path, which the cache invalidates on.
    fn eval(&self, args: &[&str]) -> Run {
        self.eval_with(&[], args)
    }

    fn eval_with(&self, env: &[(&str, &str)], args: &[&str]) -> Run {
        let mut c = self.iets();
        c.envs(env.iter().copied())
            .args(["eval", "--impure", "--strict", "--timings"])
            .args(args);
        run(c)
    }
}

fn run(mut c: Command) -> Run {
    let o = c.output().unwrap();
    let err = stderr(&o);
    let lines = |p: &str| -> Vec<&str> { err.lines().filter(|l| l.starts_with(p)).collect() };
    Run {
        rc: o.status.code().unwrap_or(-1),
        out: stdout(&o),
        status: lines("cache:").join(" "),
        why: lines("re-evaluating:").join(" "),
    }
}

#[cfg(not(target_os = "wasi"))]
#[rstest]
fn eval_cache_hit_checks_the_configured_fiber_reservation(work: Work) {
    let evaluate = |workers: &str, mb: &str, extra: &[&str]| {
        work.iets()
            .env("IETS_FIBER_STACK_MB", mb)
            .args(["eval", "--workers", workers, "--json", "-E", "42"])
            .args(extra)
            .output()
            .unwrap()
    };
    let seed = evaluate("8", "2", &[]);
    assert!(seed.status.success());
    assert_eq!(seed.stdout, b"42\n");
    // Legal helper sizes and a sequential run with no helper stack can
    // still reuse the same result.
    for (workers, mb) in [("8", "4"), ("1", "32000")] {
        let hit = evaluate(workers, mb, &["--timings"]);
        assert!(hit.status.success());
        assert_eq!(hit.stdout, seed.stdout);
        assert!(stderr(&hit).contains("cache: hit"));
    }
    let overflowing_mb = (usize::MAX / (1 << 20) + 1).to_string();
    for mb in ["32000", &overflowing_mb] {
        let cached = evaluate("8", mb, &[]);
        let fresh = evaluate("8", mb, &["--no-tracing-cache"]);
        assert!(!fresh.status.success());
        assert_eq!(cached.status, fresh.status);
        assert!(cached.stdout.is_empty() && fresh.stdout.is_empty());
        assert_eq!(cached.stderr, fresh.stderr);
        assert!(stderr(&fresh).contains("cannot reserve"));
    }
    let zero = evaluate("8", "0", &[]);
    let fresh = evaluate("8", "0", &["--no-tracing-cache"]);
    assert!(fresh.status.success());
    assert_eq!(zero.status, fresh.status);
    assert_eq!(zero.stdout, fresh.stdout);
    assert_eq!(zero.stderr, fresh.stderr);
    assert!(stderr(&fresh).contains("continuing without new fibers"));
}

#[rstest]
fn invalidation_does_not_write_a_new_input_before_it_is_read(work: Work) {
    let rev = work.write("rev", "H");
    let input = work.write("data", "seed");
    let expr = r#"
      let rev = builtins.readFile (builtins.getEnv "REV");
      in if rev == "H" then "old" else builtins.readFile (builtins.getEnv "DATA")"#;
    let eval = |fresh| {
        let mut cmd = work.iets();
        cmd.env("REV", &rev)
            .env("DATA", &input)
            .args(["eval", "--raw", "--impure", "-E", expr])
            .stderr(fs::OpenOptions::new().append(true).open(&input).unwrap());
        if fresh {
            cmd.arg("--no-tracing-cache");
        }
        let result = cmd.output().unwrap();
        assert!(result.status.success());
        stdout(&result)
    };
    assert_eq!(eval(false), "old");
    work.write("rev", "M");
    let warm = eval(false);
    let recorded = fs::read_to_string(&input).unwrap();
    assert_eq!(recorded, format!("seedre-evaluating: {rev} changed\n"));
    work.write("data", "seed");
    assert_eq!(eval(true), "seed");
    assert_eq!(warm, "seed");
}

#[rstest]
#[cfg(target_os = "linux")]
fn a_failed_stdout_write_still_reports_the_invalidation(work: Work) {
    let file = work.write("value.nix", "1");
    let eval = || {
        let mut cmd = work.iets();
        cmd.args(["eval", "--workers", "1", "--impure", &file]);
        cmd
    };
    assert!(eval().output().unwrap().status.success());
    work.write("value.nix", "22");
    let out = eval()
        .stdout(fs::File::create("/dev/full").unwrap())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("write of 3 bytes"), "{err}");
    assert!(
        err.trim_end()
            .ends_with(&format!("re-evaluating: {file} changed")),
        "{err}"
    );
}

#[rstest]
fn a_pipe_receives_the_invalidation_after_evaluation(work: Work) {
    let rev = work.write("rev", "H");
    let expr = r#"if builtins.readFile (builtins.getEnv "REV") == "H" then 1
                  else builtins.trace "demand" 2"#;
    let visit = || {
        let (reader, writer) = io::pipe().unwrap();
        let status = work
            .iets()
            .env("REV", &rev)
            .args(["eval", "--workers", "1", "--impure", "-E", expr])
            .stdout(writer.try_clone().unwrap())
            .stderr(writer)
            .status()
            .unwrap();
        assert!(status.success());
        io::read_to_string(reader).unwrap()
    };
    assert_eq!(visit(), "1\n");
    work.write("rev", "M");
    assert_eq!(
        visit(),
        format!("trace: demand\n2\nre-evaluating: {rev} changed\n")
    );
}

#[rstest]
fn stderr_trace_can_change_the_value_of_a_file_read(work: Work) {
    let data = work.path("input");
    fs::write(&data, b"seed").unwrap();
    let expr = r#"builtins.trace "T" (builtins.stringLength (builtins.readFile (builtins.getEnv "FILE")))"#;
    let eval = |sink: Option<&Path>, fresh: bool| {
        let mut cmd = work.iets();
        cmd.env("FILE", &data)
            .args(["eval", "--impure", "-E", expr]);
        if fresh {
            cmd.arg("--no-tracing-cache");
        }
        if let Some(sink) = sink {
            cmd.stderr(
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(sink)
                    .unwrap(),
            );
        }
        let result = cmd.output().unwrap();
        assert!(result.status.success(), "{}", stderr(&result));
        result
    };

    let seed = eval(None, false);
    assert_eq!(stdout(&seed), "4");
    assert_eq!(stderr(&seed), "trace: T\n");
    let separate = work.path("stderr");
    assert_eq!(stdout(&eval(Some(&separate), false)), "4");
    assert!(fs::read(&separate).unwrap().is_empty());

    // The current file can have a new inode and stderr can name a hardlink.
    let replacement = work.path("new");
    fs::write(&replacement, b"seed").unwrap();
    fs::rename(replacement, &data).unwrap();
    let alias = work.path("alias");
    fs::hard_link(&data, &alias).unwrap();
    let warm = eval(Some(&alias), false);
    fs::write(&data, b"seed").unwrap();
    let native = eval(Some(&alias), true);
    assert_eq!(stdout(&native), "13");
    assert_eq!(warm.stdout, native.stdout);
}

/// A hit on a base entry that reads a file this run's stderr appends to is a
/// miss, as a primary one is: the trace the evaluation prints lands in it.
#[cfg(unix)]
#[rstest]
fn a_base_hit_that_reads_stderr_is_a_miss(work: Work) {
    let data = work.path("input");
    fs::write(&data, b"seed").unwrap();
    let expr = r#"builtins.trace "T" (builtins.stringLength (builtins.readFile (builtins.getEnv "FILE")))"#;
    let eval = |args: &[&str], sink: &Path| {
        let sink = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(sink)
            .unwrap();
        let result = work
            .iets()
            .env("FILE", &data)
            .args(["eval", "--impure"])
            .args(args)
            .args(["-E", expr])
            .stderr(sink)
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", stderr(&result));
        result
    };
    let base = work.s("stderrbase");
    assert_eq!(
        stdout(&eval(&["--cache-dir", &base], &work.path("seeding"))),
        "4"
    );
    let primary = work.s("stderrprimary");
    let layered = [
        "--cache-read-only",
        "--cache-dir",
        &primary,
        "--cache-base-dir",
        &base,
    ];
    // a base hit replays no trace
    let separate = work.path("stderr");
    assert_eq!(stdout(&eval(&layered, &separate)), "4");
    assert!(fs::read(&separate).unwrap().is_empty());
    let alias = work.path("alias");
    fs::hard_link(&data, &alias).unwrap();
    assert_eq!(stdout(&eval(&layered, &alias)), "13");
}

#[rstest]
fn explicit_arguments_apply_to_each_final_selection(work: Work) {
    let root = ["--arg", "x", "7", "-E", "{x}: x"];
    let empty = ["--arg", "x", "7", "-E", "{x}: x", "-A", ""];
    for args in [&root[..], &empty[..]] {
        let first = work.eval(args);
        assert_eq!((first.rc, first.out.as_str()), (0, "7"));
        assert!(!first.status.contains("cache: hit"));
        assert!(work.eval(args).status.contains("cache: hit"));
    }

    let result = work.eval(&[
        "--arg",
        "x",
        "7",
        "-E",
        "{ good = {x}: x; bad = {missing}: 0; }",
        "-A",
        "good",
        "-A",
        "good",
        "-A",
        "bad",
    ]);
    assert_ne!(result.rc, 0);
    assert_eq!(result.out, "7\n7");
}

/// Sets the mtime of `files` to `secs` after the epoch. BSD touch has no
/// `-d` for an ISO date.
fn touch(secs: u64, files: &[&str]) {
    for f in files {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        // a read handle, because one of them is a directory
        fs::File::open(f).unwrap().set_modified(t).unwrap();
    }
}

/// name, mtime and size of every file under `dir`
fn fingerprint(dir: &Path) -> Vec<(PathBuf, SystemTime, u64)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd {
            let e = e.unwrap();
            let m = e.metadata().unwrap();
            if m.is_dir() {
                stack.push(e.path());
            } else {
                out.push((e.path(), m.modified().unwrap(), m.len()));
            }
        }
    }
    out.sort();
    out
}

fn entries(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_type().unwrap().is_dir())
        .count()
}

const LOCK: &str = "{\"nodes\":{\"root\":{}},\"root\":\"root\",\"version\":7}\n";

/// The main workload: an import, a readDir, a getEnv and a search path.
fn main_nix(w: &Work) -> Vec<String> {
    w.write(
        "src/main.nix",
        "{ a = import ./lib.nix; b = builtins.attrNames (builtins.readDir ./dir); c = builtins.getEnv \"CACHETEST_VAR\"; d = import <inc/x.nix>; }\n",
    );
    w.write("src/lib.nix", "40 + 2\n");
    w.write("src/dir/one", "x\n");
    w.write("inc1/x.nix", "\"inc1\"\n");
    w.write("inc2/x.nix", "\"inc2\"\n");
    vec![
        "-I".into(),
        format!("inc={}", w.s("inc1")),
        w.s("src/main.nix"),
    ]
}

fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

#[rstest]
fn absence_does_not_replay_through_a_symlink_loop(work: Work) {
    let parent = work.path("ancestor");
    let expr = format!(r#"builtins.pathExists "{}/child""#, parent.display());
    let check = || work.eval(&["-E", &expr]);
    assert_eq!(check().out.trim(), "false");
    // ENOTDIR and ENOENT give pathExists the same answer.
    fs::write(&parent, "").unwrap();
    assert!(check().status.contains("cache: hit"));

    fs::remove_file(&parent).unwrap();
    symlink("ancestor", &parent).unwrap();
    let r = check();
    assert_ne!(r.rc, 0);
    assert!(r.status.contains("miss ("), "{}", r.status);
}

#[rstest]
fn store_path_revalidates_the_links_it_followed(work: Work) {
    let store = work.dir.path().canonicalize().unwrap().join("store");
    let first = store.join("00000000000000000000000000000000-first");
    let second = store.join("11111111111111111111111111111111-second");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    fs::create_dir_all(work.path("other/child")).unwrap();
    symlink(&first, work.path("pick")).unwrap();
    symlink(&second, work.path("other/pick")).unwrap();
    symlink("missing/../pick", work.path("alias")).unwrap();

    let expr = format!(r#"builtins.storePath "{}""#, work.s("alias"));
    let eval = |extra: &[&str]| {
        let mut args = vec!["--raw", "-E", &expr];
        args.extend_from_slice(extra);
        work.eval_with(&[("NIX_STORE_DIR", store.to_str().unwrap())], &args)
    };
    assert_eq!(eval(&[]).out, first.to_str().unwrap());
    assert!(eval(&[]).status.contains("cache: hit"));

    // A formerly missing component before '..' now leads into other/.
    symlink("other/child", work.path("missing")).unwrap();
    let changed = eval(&[]);
    assert_eq!(changed.out, second.to_str().unwrap());
    assert_eq!(changed.out, eval(&["--no-tracing-cache"]).out);
    assert!(changed.status.contains("miss ("), "{}", changed.status);
    assert!(eval(&[]).status.contains("cache: hit"));

    fs::remove_file(work.path("other/pick")).unwrap();
    symlink(&first, work.path("other/pick")).unwrap();
    assert_eq!(eval(&[]).out, first.to_str().unwrap());
}

#[rstest]
fn hits_and_misses(work: Work) {
    let main = main_nix(&work);
    let main = strs(&main);
    let lib = work.s("src/lib.nix");

    let r = work.eval(&main);
    assert!(
        r.rc == 0 && r.status.contains("miss (no entry)") && r.status.contains("wrote"),
        "{}",
        r.status
    );
    assert_eq!(r.why, "", "a cold run reports no invalidation");
    let first = r.out;
    let r = work.eval(&main);
    assert!(
        r.status.contains("cache: hit") && r.out == first,
        "{}",
        r.status
    );
    assert_eq!(r.why, "");

    work.write("src/lib.nix", "40 + 3\n");
    let r = work.eval(&main);
    assert!(
        r.status.contains("miss (") && r.status.contains("lib.nix changed"),
        "{}",
        r.status
    );
    assert!(r.out.contains("a = 43"));
    let changed = format!("re-evaluating: {lib} changed");
    assert_eq!(r.why, changed);
    // the same message whichever thread saw the change first
    for _ in 0..5 {
        work.write("src/lib.nix", "40 + 4\n");
        assert_eq!(work.eval(&main).why, changed);
        work.write("src/lib.nix", "40 + 3\n");
        assert_eq!(work.eval(&main).why, changed);
    }

    touch(946_684_800, &[&lib]);
    for _ in 0..2 {
        let hit = work.eval(&main);
        assert!(hit.status.contains("cache: hit"), "{}", hit.status);
        assert!(hit.out.contains("a = 43"));
    }

    work.write("src/dir/two", "y\n");
    let r = work.eval(&main);
    assert!(
        r.status.contains("miss (") && r.status.contains("directory"),
        "{}",
        r.status
    );
    assert!(r.out.contains("\"two\""));
    let dir = work.s("src/dir");
    assert_eq!(
        r.why,
        format!("re-evaluating: directory {dir} has different entries")
    );

    let r = work.eval_with(&[("CACHETEST_VAR", "two")], &main);
    assert!(
        r.status
            .contains("miss (environment variable $CACHETEST_VAR changed)"),
        "{}",
        r.status
    );
    assert!(r.out.contains("c = \"two\""));
    assert_eq!(
        r.why,
        "re-evaluating: environment variable $CACHETEST_VAR changed"
    );
    let r = work.eval(&main);
    assert!(
        r.status.contains("CACHETEST_VAR"),
        "one entry per key: {}",
        r.status
    );

    let inc2 = format!("inc={}", work.s("inc2"));
    let r = work.eval(&["-I", &inc2, main[2]]);
    assert!(
        r.status.contains("miss (no entry)") && r.out.contains("d = \"inc2\""),
        "{}",
        r.status
    );

    // a failed evaluation writes nothing, and the fixed file is no stale hit
    work.write("src/lib.nix", "throw \"boom\"\n");
    let r = work.eval(&main);
    assert!(r.rc != 0 && !r.status.contains("wrote"), "{}", r.status);
    work.write("src/lib.nix", "1\n");
    let r = work.eval(&main);
    assert!(r.rc == 0 && r.status.contains("miss ("), "{}", r.status);
}

#[rstest]
fn import_starts_following_a_link(work: Work) {
    let main = work.write(
        "main.nix",
        "builtins.seq (builtins.readFile ./entry.nix) (import ./entry.nix)",
    );
    let reader = work.write("read.nix", "builtins.readFile ./entry.nix");
    let src = "import ./value.nix";
    let entry = work.write("entry.nix", src);
    work.write("value.nix", "1");
    work.write("other/entry.nix", src);
    work.write("other/value.nix", "2");

    assert_eq!(work.eval(&[&main]).out.trim(), "1");
    assert!(work.eval(&[&main]).status.contains("cache: hit"));
    let read = work.eval(&[&reader]).out;
    fs::remove_file(&entry).unwrap();
    symlink("other/entry.nix", &entry).unwrap();
    let r = work.eval(&[&main]);
    assert_eq!(r.out.trim(), "2");
    assert!(r.status.contains("cache: miss"), "{}", r.status);
    assert!(work.eval(&[&main]).status.contains("cache: hit"));
    // Reading only the bytes still follows the link.
    let r = work.eval(&[&reader]);
    assert_eq!(r.out, read);
    assert!(r.status.contains("cache: hit"), "{}", r.status);

    // Restoring the original regular file changes the relative base back.
    fs::remove_file(&entry).unwrap();
    work.write("entry.nix", src);
    let r = work.eval(&[&main]);
    assert_eq!(r.out.trim(), "1");
    assert!(r.status.contains("cache: miss"), "{}", r.status);
}

#[rstest]
fn directory_and_explicit_default_keep_their_own_import_bases(work: Work) {
    let main = work.write("main.nix", "[ (import ./dir) (import ./dir/default.nix) ]");
    let source = work.write("other/reader.nix", "builtins.readFile ./marker");
    work.write("dir/marker", "dir");
    work.write("other/marker", "other");
    let entry = work.path("dir/default.nix");
    fs::hard_link(source, &entry).unwrap();

    // The directory import populates the native module memo before the
    // explicit import resolves the same pathname.
    let args = ["--json", &main];
    assert_eq!(work.eval(&args).out.trim(), r#"["dir","dir"]"#);
    assert!(work.eval(&args).status.contains("cache: hit"));

    // The opened source has the same inode and bytes in both cases.
    fs::remove_file(&entry).unwrap();
    symlink("../other/reader.nix", &entry).unwrap();
    let r = work.eval(&args);
    assert_eq!(r.out.trim(), r#"["dir","other"]"#);
    assert!(r.status.contains("cache: miss"), "{}", r.status);
    assert!(work.eval(&args).status.contains("cache: hit"));
}

#[rstest]
fn a_regular_file_check_preserves_the_first_observed_failure(work: Work) {
    work.write("dir/f.nix", "42");
    let adjacent = work.write("adjacent.nix", "import ./dir/f.nix");
    let reversed = work.write(
        "reversed.nix",
        "builtins.seq (builtins.readFile ./dir/f.nix) (builtins.readFileType ./dir/f.nix)",
    );
    let between = work.write(
        "between.nix",
        r#"builtins.seq (builtins.readFileType ./dir/f.nix)
             (builtins.seq (builtins.getEnv "CACHETEST_VAR") (builtins.readFile ./dir/f.nix))"#,
    );
    for main in [&adjacent, &reversed, &between] {
        assert_eq!(work.eval(&[main]).rc, 0);
        assert!(work.eval(&[main]).status.contains("cache: hit"));
    }

    fs::rename(work.path("dir"), work.path("old-dir")).unwrap();
    work.write("dir", "no longer a directory");
    for (main, reason) in [
        (&adjacent, "dir/f.nix is gone"),
        (&reversed, "dir/f.nix cannot be read"),
        (&between, "dir/f.nix is gone"),
    ] {
        let r = work.eval_with(&[("CACHETEST_VAR", "changed")], &[main]);
        assert_ne!(r.rc, 0);
        assert!(r.why.ends_with(reason), "{}", r.why);
    }
}

#[rstest]
fn import_keeps_the_target_directory_spelling(work: Work) {
    let main = work.write("main.nix", "import ./entry.nix");
    work.write("source/entry.nix", "baseNameOf (toString ./.)");
    symlink("source", work.path("alias")).unwrap();
    symlink("source/entry.nix", work.path("entry.nix")).unwrap();
    assert_eq!(work.eval(&[&main]).out.trim(), "\"source\"");
    assert!(work.eval(&[&main]).status.contains("cache: hit"));

    fs::remove_file(work.path("entry.nix")).unwrap();
    symlink("alias/entry.nix", work.path("entry.nix")).unwrap();
    let r = work.eval(&[&main]);
    assert_eq!(r.out.trim(), "\"alias\"");
    assert!(r.status.contains("cache: miss"), "{}", r.status);
}

#[rstest]
fn a_recursive_copy_reuses_its_parents_filter(work: Work) {
    work.write("data/keep", "one");
    work.write("data/hidden", "before");
    let main = work.write(
        "main.nix",
        r#"let parent = builtins.path {
             path = ./data;
             filter = p: _: baseNameOf p != "hidden";
           }; in builtins.path { path = parent; name = "copy"; }"#,
    );
    let first = work.eval(&[&main]);
    assert_eq!(first.rc, 0, "{}", first.status);
    work.write("data/hidden", "after");
    let hit = work.eval(&[&main]);
    assert!(
        hit.rc == 0 && hit.status.contains("cache: hit"),
        "{}",
        hit.status
    );
    assert_eq!(hit.out, first.out);
    work.write("data/new", "two");
    let changed = work.eval(&[&main]);
    assert!(
        changed.rc == 0 && changed.status.contains("cache: miss"),
        "{}",
        changed.status
    );
    assert_ne!(changed.out, first.out);
}

/// `cp -p` in place keeps the size, the mtime and the inode. Only ctime says
/// the bytes are new.
#[rstest]
fn a_copy_in_place_misses(work: Work) {
    let main = work.write("ctime/main.nix", "import ./lib.nix\n");
    let lib = work.write("ctime/lib.nix", "\"AAAA\"\n");
    let other = work.write("ctime/other.nix", "\"BBBB\"\n");
    touch(1_577_836_800, &[&lib, &other]);
    let cc = work.s("ctimecache");
    let c1 = work.eval(&["--cache-dir", &cc, &main]);
    assert!(
        Command::new("cp")
            .args(["-p", &other, &lib])
            .status()
            .unwrap()
            .success()
    );
    let c2 = work.eval(&["--cache-dir", &cc, &main]);
    assert_eq!(c1.out, "\"AAAA\"");
    assert_eq!(c2.out, "\"BBBB\"");
    assert!(c2.status.contains("miss ("), "{}", c2.status);
}

/// The compiled-file cache folds `builtins.currentSystem` into an entry, and
/// `--pure-eval` removes that name, so an impure run must not answer a pure one.
#[rstest]
fn a_pure_run_never_reads_an_impure_entry(work: Work) {
    let pad: String = (1..=30)
        .map(|i| format!("# comment line {i} padding padding padding padding\n"))
        .collect();
    work.write(
        "pure/lib.nix",
        &format!("{pad}{{ dflt = builtins.currentSystem or \"fallback\"; }}\n"),
    );
    work.write(
        "pure/flake.nix",
        "{ outputs = _: { dflt = (import ./lib.nix).dflt; }; }\n",
    );
    work.write("pure/flake.lock", LOCK);
    let pc = work.s("purecache");
    let flake = format!("path:{}#dflt", work.s("pure"));
    let ev = |mode: &str| {
        let mut c = work.iets();
        c.args(["eval", "--cache-dir", &pc, mode, &flake]);
        run(c).out
    };
    let p1 = ev("--pure-eval");
    fs::remove_dir_all(&pc).unwrap();
    let p2 = ev("--impure");
    let p3 = ev("--pure-eval");
    assert_eq!(p1, "\"fallback\"");
    assert_ne!(p2, "\"fallback\"");
    assert_eq!(p3, "\"fallback\"");
}

#[rstest]
fn tracing_cache_keys_on_the_resolved_store_directory(work: Work) {
    let args = ["--raw", "-E", "builtins.storeDir"];
    for (dir, legacy, expected, status) in [
        ("/store-a", "", "/store-a", "miss (no entry)"),
        ("/store-b", "", "/store-b", "miss (no entry)"),
        ("", "/store-b/", "/store-b", "cache: hit"),
        ("/store-a", "/store-b", "/store-a", "cache: hit"),
    ] {
        let r = work.eval_with(&[("NIX_STORE_DIR", dir), ("NIX_STORE", legacy)], &args);
        assert_eq!(r.rc, 0);
        assert_eq!(r.out, expected);
        assert!(r.status.contains(status), "{}", r.status);
    }
}

#[rstest]
fn ir_statistics_only_report_published_entries(work: Work) {
    let file = work.write("answer.nix", "21 * 2");
    let evaluate = |file: &str, action: &str| {
        let output = work
            .iets()
            .env("IETS_IR_MIN", "0")
            .env("IETS_IR_STATS", "1")
            .args(["eval", "--impure", "--no-tracing-cache", "-f", file])
            .output()
            .unwrap();
        let log = stderr(&output);
        assert!(output.status.success(), "{log}");
        assert_eq!(stdout(&output), "42");
        assert!(log.contains(&format!("ir-cache {action} {file} ")), "{log}");
        assert_eq!(log.contains("ir-cache store "), action == "store", "{log}");
    };
    let home = work.write("home.nix", "builtins.seq ~/example 42");
    evaluate(&home, "compile");
    evaluate(&file, "store");
    let ir = work.path("cache/ir");
    let entry = fingerprint(&ir)
        .into_iter()
        .map(|(path, _, _)| path)
        .find(|path| path.parent() != Some(ir.as_path()))
        .expect("published entry in a shard");
    fs::remove_file(&entry).unwrap();

    let lock = fs::OpenOptions::new()
        .write(true)
        .open(ir.join("lock"))
        .unwrap();
    lock.lock().unwrap();
    evaluate(&file, "compile");
    assert!(!entry.exists());
    drop(lock);
    evaluate(&file, "store");
    evaluate(&file, "load");

    // A directory at the entry's final name makes the atomic rename fail.
    fs::remove_file(&entry).unwrap();
    fs::create_dir(&entry).unwrap();
    evaluate(&file, "compile");
    fs::remove_dir(&entry).unwrap();
    evaluate(&file, "store");
    evaluate(&file, "load");
}

#[rstest]
fn uncacheable_runs_write_nothing(work: Work) {
    let clock = work.write("clock.nix", "builtins.currentTime > 0");
    let warm = work.write(
        "warm.nix",
        "builtins.seq builtins.currentTime (import ./clock.nix)",
    );
    let eval = |file: &str| work.eval_with(&[("IETS_IR_MIN", "0")], &["-f", file]);
    assert_eq!(eval(&warm).rc, 0);
    let r = eval(&clock);
    assert!(r.status.contains("not written"), "{}", r.status);
    let r = eval(&clock);
    assert!(r.status.contains("miss (no entry)"), "{}", r.status);

    let fetch =
        r#"(builtins.tryEval (builtins.fetchTarball "file:///var/empty/y.tar.gz")).success"#;
    let r = work.eval(&["-E", fetch]);
    assert!(r.rc != 0 && !r.status.contains("wrote"), "{}", r.status);

    // `nix eval` prints «error: …» for a read that failed, with exit 0, and
    // that read left no observation
    let e = work.write(
        "errs/e.nix",
        "{ b = import ./missing.nix; c = builtins.readDir ./missingdir; }\n",
    );
    let nix_eval = || {
        let mut c = work.iets();
        c.args(["nix", "eval", "--file", &e]);
        c.output().unwrap()
    };
    let e1 = nix_eval();
    work.write("errs/missing.nix", "\"B\"\n");
    fs::create_dir(work.path("errs/missingdir")).unwrap();
    let e2 = nix_eval();
    assert!(e1.status.success() && stdout(&e1).contains("«error:"));
    assert!(e2.status.success() && !stdout(&e2).contains("«error:"));
}

#[rstest]
#[case::folded_fallback(
    r#"builtins.length or { "throw$marker" = 0; "unequal$marker" = 0; }"#,
    r#"{ "unequal$marker" = 0; "throw$marker" = 0; }"#,
    "load"
)]
#[case::compiler_only_names(
    "let a = {}.${''throw''$marker''} or 0; b = {}.${''unequal''$marker''} or 0; in 1",
    "{ b = 0; a = 0; }",
    "compile"
)]
fn ir_cache_preserves_symbol_order(
    work: Work,
    #[case] src: &str,
    #[case] prefix: &str,
    #[case] action: &str,
) {
    let seed = work.write("seed.nix", src);
    let compare = work.write(
        "compare.nix",
        r#"builtins.tryEval ({ "unequal$marker" = 1; "throw$marker" = throw "forced"; }
                          == { "unequal$marker" = 2; "throw$marker" = 0; })"#,
    );
    let eval = |prefix: &str| {
        let expr = format!(
            "builtins.seq ({prefix}) (builtins.seq (import {seed}) (import {compare}).success)"
        );
        let mut c = work.iets();
        c.env("IETS_IR_MIN", "0").env("IETS_IR_STATS", "1").args([
            "eval",
            "--impure",
            "--no-tracing-cache",
            "-E",
            &expr,
        ]);
        hermetic::ok(&mut c)
    };
    // The writer encounters the mismatch first. A fresh evaluator reaches the throw.
    assert_eq!(stdout(&eval(prefix)), "true");
    let reader = eval("null");
    assert_eq!(stdout(&reader), "false");
    assert!(stderr(&reader).contains(&format!("ir-cache {action} {seed} ")));
}

#[rstest]
fn flags_that_turn_the_cache_off(work: Work) {
    let main = main_nix(&work);
    let main = strs(&main);
    work.eval(&main);
    let cache = work.path("cache");
    let before = fingerprint(&cache);
    let mut args = vec!["--no-tracing-cache"];
    args.extend(&main);
    assert_eq!(work.eval(&args).status, "");
    work.eval(&[
        "--no-tracing-cache",
        "-E",
        "import /nonexistent/nocache-probe.nix",
    ]);
    assert_eq!(
        fingerprint(&cache),
        before,
        "--no-tracing-cache touched the store"
    );
    assert_eq!(work.eval_with(&[("IETS_CACHE", "0")], &main).status, "");

    // each flag turns off the store it names, and no other
    let cases: [(&[&str], bool, bool); 4] = [
        (&[], true, true),
        (&["--no-tracing-cache"], false, true),
        (&["--no-ir-cache"], true, false),
        (&["--no-cache"], false, false),
    ];
    for (i, (flags, trace, ir)) in cases.into_iter().enumerate() {
        let dir = work.s(&format!("stores{i}"));
        let mut args = vec!["--cache-dir", &dir];
        args.extend(flags);
        args.extend(&main);
        assert_eq!(work.eval(&args).rc, 0);
        let got = (
            work.path(&format!("stores{i}/trace")).exists(),
            work.path(&format!("stores{i}/ir")).exists(),
        );
        assert_eq!(got, (trace, ir), "{flags:?}");
    }
}

/// The `builtins.wasm` memo follows the cache switch, not the tracing cache:
/// `--no-cache` and `IETS_CACHE=0` keep it in memory, and the per-cache flags
/// leave `wasm-memo` on.
#[cfg(not(target_os = "wasi"))]
#[rstest]
fn the_wasm_memo_follows_the_cache_switch(work: Work) {
    let wasm_bytes = wat::parse_str(
        r#"(module
          (import "nix_eval_v1" "input_read" (func $in (param i32 i32 i32) (result i32)))
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 1)
          (func (export "inc") (param $len i32)
            (drop (call $in (i32.const 0) (i32.const 0) (local.get $len)))
            ;; CBOR uint 41 is 0x18 0x29; add 1 to produce 0x18 0x2a (42).
            (i32.store8 (i32.const 1) (i32.add (i32.load8_u (i32.const 1)) (i32.const 1)))
            (call $out (i32.const 0) (local.get $len))))"#,
    )
    .expect("compile wat");
    let mod_path = work.path("inc.wasm");
    fs::write(&mod_path, &wasm_bytes).expect("write inc.wasm");
    let expr = format!(
        r#"(builtins.wasm {{ path = {}; function = "inc"; }}) 41"#,
        mod_path.display()
    );
    let run = |dir: &str, flags: &[&str], env: &[(&str, &str)]| {
        let o = hermetic::ok(
            work.iets()
                .envs(env.iter().copied())
                .env("IETS_STATS", "1")
                .args(["eval", "--impure", "--cache-dir", dir])
                .args(flags)
                .args(["-E", &expr]),
        );
        assert_eq!(stdout(&o), "42");
        stderr(&o)
    };
    let cases: [(&[&str], bool); 4] = [
        (&[], true),
        (&["--no-tracing-cache"], true),
        (&["--no-ir-cache"], true),
        (&["--no-cache"], false),
    ];
    for (i, (flags, memo)) in cases.into_iter().enumerate() {
        let dir = work.s(&format!("memo{i}"));
        run(&dir, flags, &[]);
        let got = work.path(&format!("memo{i}/wasm-memo")).exists();
        assert_eq!(got, memo, "{flags:?}");
    }
    let dir = work.s("memo-off");
    run(&dir, &[], &[("IETS_CACHE", "0")]);
    assert!(!work.path("memo-off/wasm-memo").exists(), "IETS_CACHE=0");

    // without the tracing cache, the second run is answered from the memo on disk
    let dir = work.s("memo-hit");
    run(&dir, &["--no-tracing-cache"], &[]);
    let err = run(&dir, &["--no-tracing-cache"], &[]);
    assert!(err.contains("hits=1 (disk=1)"), "{err}");
}

/// A guest can answer a failed `fs_read` with a value, so the failure needs
/// an observation as much as a read does: a path the guest could not read,
/// missing and then a directory, is read once it is a file.
#[cfg(not(target_os = "wasi"))]
#[rstest]
fn a_wasm_read_that_failed_is_redone_once_the_path_changes(work: Work) {
    let wasm_bytes = wat::parse_str(
        r#"(module
          (import "nix_eval_v1" "fs_read" (func $read (param i32 i32 i32 i32 i32) (result i64)))
          (import "nix_eval_v1" "output_ok" (func $out (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "x")
          ;; the result of reading `x` as a one-byte CBOR integer: 4, -1 or -2
          (func (export "code") (param i32)
            (local $r i32)
            (local.set $r (i32.wrap_i64
              (call $read (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 64) (i32.const 16))))
            (i32.store8 (i32.const 32) (select (local.get $r)
              (i32.sub (i32.const 0x1f) (local.get $r))
              (i32.ge_s (local.get $r) (i32.const 0))))
            (call $out (i32.const 32) (i32.const 1))))"#,
    )
    .expect("compile wat");
    let mod_path = work.path("read.wasm");
    fs::write(&mod_path, &wasm_bytes).expect("write read.wasm");
    fs::create_dir_all(work.path("root")).unwrap();
    let expr = format!(
        r#"(builtins.wasm {{ path = {}; function = "code"; }}) {}"#,
        mod_path.display(),
        work.s("root"),
    );
    let check = |want: &str| {
        let r = work.eval(&["-E", &expr]);
        assert_eq!(r.out.trim(), want, "{}", r.status);
        assert!(r.status.contains("wrote"), "{}", r.status);
        assert!(work.eval(&["-E", &expr]).status.contains("cache: hit"));
    };
    check("-1");
    fs::create_dir(work.path("root/x")).unwrap();
    check("-2");

    fs::remove_dir(work.path("root/x")).unwrap();
    work.write("root/x", "abcd");
    let r = work.eval(&["-E", &expr]);
    assert_eq!(r.out.trim(), "4", "{}", r.status);
    assert!(r.status.contains("miss ("), "{}", r.status);
}

#[rstest]
fn a_warm_import_preserves_the_callers_warning_order(work: Work) {
    let file = work.write("warnings.nix", "rec { zebra = /first; yak = /second; }");
    let warnings = |prior: &str, extra: &[&str]| {
        let mut cmd = work.iets();
        cmd.env("IETS_IR_MIN", "0")
            .args([
                "eval",
                "--impure",
                "--no-tracing-cache",
                "--lint-scope",
                "all",
                "--lint",
                "absolute-path-literal=warn",
                "-E",
                &format!("builtins.seq ({prior}) (builtins.seq (import {file}) 1)"),
            ])
            .args(extra);
        stderr(&hermetic::ok(&mut cmd))
    };
    let seed = warnings("{}", &[]);
    let caller = "{ yak = 1; zebra = 2; }";
    let warm = warnings(caller, &[]);
    let fresh = warnings(caller, &["--no-ir-cache"]);
    assert_ne!(seed, fresh);
    assert_eq!(warm, fresh);
}

/// A lint warning is an effect: the entry records it and a hit prints it again.
#[rstest]
fn a_lint_warning_is_replayed_on_a_hit(work: Work) {
    let url = work.write("src/url.nix", "http://z.example\n");
    let w1 = work.eval(&["--lint", "url-literal=warn", &url]);
    let w2 = work.eval(&["--lint", "url-literal=warn", &url]);
    assert!(w1.status.contains("miss"), "{}", w1.status);
    assert!(w2.status.contains("cache: hit"), "{}", w2.status);
    let o = work
        .iets()
        .args([
            "eval",
            "--impure",
            "--strict",
            "--timings",
            "--lint",
            "url-literal=warn",
            &url,
        ])
        .output()
        .unwrap();
    let err = stderr(&o);
    assert_eq!(
        err.lines()
            .filter(|l| l.starts_with("warning: [url-literal]"))
            .count(),
        1
    );
    assert!(err.contains("cache: hit"));
}

#[rstest]
fn eval_cache_preserves_builtin_deprecations(work: Work) {
    let eval = |expr| {
        work.iets()
            .args(["eval", "--workers", "1", "--timings", "-E", expr])
            .output()
            .unwrap()
    };
    let deprecated = r#"builtins.convertHash {
        hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        hashAlgo = "sha256"; toHashFormat = "base32";
    }"#;
    for _ in 0..2 {
        let o = eval(deprecated);
        assert!(o.status.success());
        assert!(stderr(&o).contains("deprecated alias"));
    }
    let explicit = r#"builtins.trace "during eval" 42"#;
    assert!(stderr(&eval(explicit)).contains("during eval"));
    let hit = eval(explicit);
    assert!(hit.status.success());
    assert!(stderr(&hit).contains("cache: hit"));
    assert!(!stderr(&hit).contains("during eval"));
}

/// The file on the command line is in the read set, not in the key.
#[rstest]
fn the_file_argument_keeps_one_entry(work: Work) {
    let kd = work.s("keycache");
    let top = work.write("key/top.nix", "import ./dep.nix\n");
    work.write("key/dep.nix", "41 + 1\n");
    let ev = || work.eval(&["--cache-dir", &kd, &top]);
    let k = ev();
    assert!(
        k.status.contains("miss (no entry)") && k.why.is_empty(),
        "{}",
        k.status
    );
    assert!(ev().status.contains("cache: hit"));
    work.write("key/top.nix", "import ./dep.nix # edited\n");
    assert_eq!(ev().why, format!("re-evaluating: {top} changed"));
    assert!(ev().status.contains("cache: hit"));
    assert_eq!(entries(&work.path("keycache/trace")), 1);
    fs::remove_file(&top).unwrap();
    let k = ev();
    assert!(k.rc != 0);
    assert_eq!(k.why, format!("re-evaluating: {top} is gone"));
}

/// A flake's directory is the key, and changes to its source tree invalidate it.
#[rstest]
fn a_flake_keeps_one_entry(work: Work) {
    let fd = work.s("flakecache");
    let fl = work.s("fl");
    work.write("fl/flake.nix", "{ outputs = _: { x = 41 + 1; }; }\n");
    work.write("fl/flake.lock", LOCK);
    let flake = format!("path:{fl}#x");
    let ev = || work.eval(&["--cache-dir", &fd, &flake]);
    let f = ev();
    assert!(
        f.rc == 0 && f.status.contains("miss (no entry)") && f.why.is_empty(),
        "{}",
        f.status
    );
    assert!(ev().status.contains("cache: hit"));
    work.write("fl/flake.nix", "{ outputs = _: { x = 40 + 2; }; }\n");
    let f = ev();
    assert_eq!(f.why, format!("re-evaluating: source tree {fl} changed"));
    assert_eq!(f.out, "42");
    work.write("fl/flake.lock", &LOCK.replace('\n', " \n"));
    assert_eq!(ev().why, format!("re-evaluating: source tree {fl} changed"));
    assert_eq!(entries(&work.path("flakecache/trace")), 1);

    // a `path:` flake's lastModified is the newest mtime of its tree
    let lm = work.s("lm");
    let nix = work.write(
        "lm/flake.nix",
        "{ outputs = { self }: { x = self.lastModified; }; }\n",
    );
    let lock = work.write("lm/flake.lock", LOCK);
    touch(1_577_836_800, &[&nix, &lock, &lm]);
    let flake = format!("path:{lm}#x");
    let f = work.eval(&["--cache-dir", &fd, &flake]);
    touch(1_609_459_200, &[&nix]);
    let g = work.eval(&["--cache-dir", &fd, &flake]);
    assert_eq!(f.out, "1577836800");
    assert_eq!(g.out, "1609459200");
    assert_eq!(
        g.why,
        format!("re-evaluating: source tree {lm} has another modification time")
    );
}

/// iets owns only the store subdirectories it makes in `--cache-dir`.
#[rstest]
fn the_cache_dir_keeps_what_it_did_not_make(work: Work) {
    let unrelated = work.write("mine/unrelated.txt", "PRECIOUS\n");
    let mine = work.s("mine");
    assert_eq!(work.eval(&["--cache-dir", &mine, "-E", "2"]).rc, 0);
    assert_eq!(fs::read_to_string(&unrelated).unwrap(), "PRECIOUS\n");
    assert!(work.path("mine/trace").exists() && work.path("mine/ir").exists());

    // a directory that is not iets's is refused, not wiped
    let notes = work.write("theirs/trace/notes.txt", "PRECIOUS\n");
    let theirs = work.s("theirs");
    let o = work
        .iets()
        .args([
            "eval",
            "--strict",
            "--timings",
            "--cache-dir",
            &theirs,
            "-E",
            "2",
        ])
        .output()
        .unwrap();
    assert!(o.status.success());
    assert!(stderr(&o).contains("is not an iets cache"));
    assert_eq!(fs::read_to_string(&notes).unwrap(), "PRECIOUS\n");

    // --ttl in days must fit in seconds
    let ttl = work.s("ttl");
    let g = work
        .iets()
        .args([
            "cache",
            "gc",
            "--cache-dir",
            &ttl,
            "--ttl",
            "213503982334602",
        ])
        .output()
        .unwrap();
    assert_eq!(g.status.code(), Some(2));
    assert!(stderr(&g).contains("--ttl wants a number of days"));
}

/// A hit prints the same output for a lang test with paths and positions.
#[rstest]
fn a_hit_prints_paths_and_positions_the_same(work: Work) {
    let t = "tests/lang/eval-okay-getattrpos.nix";
    let o1 = work.iets().args(["eval", "--strict", t]).output().unwrap();
    let r2 = work
        .iets()
        .args(["eval", "--strict", "--timings", t])
        .output()
        .unwrap();
    assert_eq!(o1.stdout, r2.stdout);
    let err = stderr(&r2);
    assert_eq!(err.lines().filter(|l| l.contains("cache: hit")).count(), 1);
}

/// search takes the same cache and worker flags as eval.
#[rstest]
fn search_uses_the_cache(work: Work) {
    let pkgs = work.write(
        "src/pkgs.nix",
        "{ }: { hello = derivation { name = \"hello-1\"; system = builtins.currentSystem; builder = \"/bin/sh\"; args = [ ]; } // { meta.description = \"greets\"; }; }\n",
    );
    let search = |dir: &str, extra: &[&str]| {
        let mut c = work.iets();
        c.args(["search", "-f", &pkgs, "--cache-dir", dir, "--timings"])
            .args(extra)
            .arg("hello");
        run(c)
    };
    let sdir = work.s("searchcache");
    let s1 = search(&sdir, &[]);
    let s2 = search(&sdir, &[]);
    assert!(s1.rc == 0 && s1.status.contains("miss"), "{}", s1.status);
    assert!(
        s2.rc == 0 && s2.status.contains("cache: hit") && s2.out == s1.out,
        "{}",
        s2.status
    );
    let before = fingerprint(&work.path("searchcache"));
    let s3 = search(&sdir, &["--no-tracing-cache"]);
    assert!(s3.rc == 0 && s3.status.is_empty() && s3.out == s1.out);
    assert_eq!(fingerprint(&work.path("searchcache")), before);
    let idir = work.s("searchcache-noir");
    assert_eq!(search(&idir, &["--no-ir-cache"]).rc, 0);
    assert!(!work.path("searchcache-noir/ir").exists());
    let env_dir = work.path("searchcache-env");
    let mut c = work.iets();
    c.env("IETS_CACHE_DIR", &env_dir)
        .args(["search", "-f", &pkgs, "--no-ir-cache", "hello"]);
    assert_eq!(run(c).rc, 0);
    assert!(!env_dir.join("ir").exists());
    let s5 = search(&sdir, &["--workers", "2"]);
    assert!(s5.rc == 0 && s5.out == s1.out);
    let o = work
        .iets()
        .args(["search", "-f", &pkgs, "--workers", "0", "hello"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("--workers wants a number >= 1"));
}

#[cfg(target_os = "linux")]
#[rstest]
fn eval_cache_retains_each_stdout_write(work: Work) {
    let eval = || {
        let mut cmd = work.iets();
        cmd.args(["eval", "--raw", "--timings", "--workers", "1"])
            .args([
                "-E",
                r#"{ a = ""; b = builtins.trace "evaluated b" "x\ny"; c = "z"; }"#,
            ])
            .args(["-A", "a", "-A", "b", "-A", "c"]);
        cmd
    };
    let seed = eval().output().unwrap();
    assert!(seed.status.success());
    assert_eq!(seed.stdout, b"x\nyz");
    assert!(stderr(&seed).contains("evaluated b"));
    let full = fs::File::options().write(true).open("/dev/full").unwrap();
    let hit = eval().stdout(full).output().unwrap();
    assert!(!hit.status.success());
    let err = stderr(&hit);
    assert!(!err.contains("evaluated b"), "{err}");
    assert!(err.contains("write of 3 bytes"), "{err}");
}

struct ReadOnlyGuard(PathBuf);

impl Drop for ReadOnlyGuard {
    fn drop(&mut self) {
        set_tree_readonly(&self.0, false);
    }
}

fn set_tree_readonly(root: &Path, readonly: bool) {
    // making it read-only must work, or a test passes on a tree it did not
    // protect; putting it back is best effort, so it hides no earlier failure
    let set = |p: &Path, mode: u32| {
        let r = fs::set_permissions(p, fs::Permissions::from_mode(mode));
        if readonly {
            r.unwrap_or_else(|e| panic!("chmod {mode:o} {}: {e}", p.display()));
        }
    };
    let mut dirs = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if readonly {
            dirs.push(dir.clone());
        } else {
            set(&dir, 0o700);
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(md) = fs::symlink_metadata(&p) else {
                continue;
            };
            if md.is_dir() {
                stack.push(p);
            } else if md.is_file() {
                set(&p, if readonly { 0o444 } else { 0o600 });
            }
        }
    }
    if readonly {
        for dir in dirs.into_iter().rev() {
            set(&dir, 0o555);
        }
    }
}

/// Git clones are a cache layer too: a pinned commit is read from an
/// existing clone without fetching, under `--cache-read-only` and from the
/// base under a writable primary, which gets no clone of its own; a cold
/// commit under `--cache-read-only` fails and says why.
#[rstest]
fn git_clones_are_read_only_and_layered(work: Work) {
    let git = |dir: &Path, args: &[&str]| {
        let mut c = Command::new("git");
        // none of the test process's `GIT_DIR` and the like
        hermetic::isolate(&mut c);
        let o = c
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.org")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.org")
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}: {}", stderr(&o));
        stdout(&o)
    };
    let repo = work.path("gitwork");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    work.write("gitwork/a", "from-git\n");
    git(&repo, &["add", "a"]);
    git(&repo, &["commit", "-q", "-m", "one"]);
    let rev = git(&repo, &["rev-parse", "HEAD"]);
    let remote = work.path("remote.git");
    git(
        &repo,
        &["clone", "-q", "--bare", ".", remote.to_str().unwrap()],
    );
    let expr = format!(
        r#"builtins.readFile ((builtins.fetchGit {{ url = "file://{}"; rev = "{rev}"; }}) + "/a")"#,
        remote.display()
    );
    // the default branch, which only a clone's own ref names
    let by_ref = format!(
        r#"builtins.readFile ((builtins.fetchGit {{ url = "file://{}"; }}) + "/a")"#,
        remote.display()
    );
    let run_on = |expr: &str, args: &[&str]| {
        work.iets()
            .env("NIX_DAEMON_SOCKET_PATH", "/nonexistent/iets-no-daemon")
            .args(["eval", "--impure", "--raw", "--no-tracing-cache"])
            .args(args)
            .args(["-E", expr])
            .output()
            .unwrap()
    };
    let run = |args: &[&str]| run_on(&expr, args);
    let seeded = work.s("gitcache");
    let seed = run(&["--cache-dir", &seeded]);
    assert!(seed.status.success(), "{}", stderr(&seed));
    assert_eq!(stdout(&seed), "from-git");
    let seed = run_on(&by_ref, &["--cache-dir", &seeded]);
    assert!(seed.status.success(), "{}", stderr(&seed));
    // a cache with the clone and not the tree the input store made of it
    let clone_only = work.s("gitcloneonly");
    let seed = run(&["--cache-dir", &clone_only]);
    assert!(seed.status.success(), "{}", stderr(&seed));
    fs::remove_dir_all(work.path("gitcloneonly/inputs")).unwrap();
    // the commits behind it, counted in a history clone of each of two caches
    let count = format!(
        r#"toString (builtins.fetchGit {{ url = "file://{}"; rev = "{rev}"; }}).revCount"#,
        remote.display()
    );
    let (hist_base, hist_primary) = (work.s("githistbase"), work.s("githistprimary"));
    for cache in [&hist_base, &hist_primary] {
        let seed = run_on(&count, &["--cache-dir", cache]);
        assert!(seed.status.success(), "{}", stderr(&seed));
        assert_eq!(stdout(&seed), "1");
    }
    // nothing but the clones can answer now
    fs::remove_dir_all(&remote).unwrap();
    let before = fingerprint(&work.path("gitcache"));

    let read_only = run(&["--cache-read-only", "--cache-dir", &seeded]);
    assert!(read_only.status.success(), "{}", stderr(&read_only));
    assert_eq!(stdout(&read_only), "from-git");
    assert_eq!(fingerprint(&work.path("gitcache")), before);

    // the commit's tree is read out of the clone and kept nowhere
    let clone_before = fingerprint(&work.path("gitcloneonly"));
    let from_clone = run(&["--cache-read-only", "--cache-dir", &clone_only]);
    assert!(from_clone.status.success(), "{}", stderr(&from_clone));
    assert_eq!(stdout(&from_clone), "from-git");
    assert_eq!(fingerprint(&work.path("gitcloneonly")), clone_before);
    assert!(!work.path("gitcloneonly/inputs").exists());

    let primary = work.s("gitprimary");
    let layered = run(&["--cache-dir", &primary, "--cache-base-dir", &seeded]);
    assert!(layered.status.success(), "{}", stderr(&layered));
    assert_eq!(stdout(&layered), "from-git");
    assert_eq!(fingerprint(&work.path("gitcache")), before);
    assert_eq!(
        entries(&work.path("gitprimary/git")),
        0,
        "no clone in the primary"
    );

    // offline, the base's ref answers what the writable primary lacks
    let primary = work.s("gitoffline");
    let offline = work
        .iets()
        .env("IETS_OFFLINE", "1")
        .env("NIX_DAEMON_SOCKET_PATH", "/nonexistent/iets-no-daemon")
        .args(["eval", "--impure", "--raw", "--no-tracing-cache"])
        .args(["--cache-dir", &primary, "--cache-base-dir", &seeded])
        .args(["-E", &by_ref])
        .output()
        .unwrap();
    assert!(offline.status.success(), "{}", stderr(&offline));
    assert_eq!(stdout(&offline), "from-git");
    assert_eq!(fingerprint(&work.path("gitcache")), before);

    // online with the remote gone, the base's branch answers a fetch that failed
    let unreachable = run_on(
        &by_ref,
        &[
            "--cache-dir",
            &work.s("gitfailed"),
            "--cache-base-dir",
            &seeded,
        ],
    );
    assert!(unreachable.status.success(), "{}", stderr(&unreachable));
    assert_eq!(stdout(&unreachable), "from-git");
    assert!(stderr(&unreachable).contains("continuing with the cached base clone"));

    // offline, a ref the writable clone holds packed needs no fetch either
    let clone = fs::read_dir(work.path("gitcache/git"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("HEAD").is_file())
        .expect("the seeded clone");

    // a primary clone that cannot be made gives way to the base's branch
    let blocked = work.path("gitblocked/git");
    fs::create_dir_all(&blocked).unwrap();
    fs::copy(work.path("gitcache/git/version"), blocked.join("version")).unwrap();
    fs::write(blocked.join(clone.file_name().unwrap()), "").unwrap();
    let args = [
        "--cache-dir",
        &work.s("gitblocked"),
        "--cache-base-dir",
        &seeded,
    ];
    let unmade = run_on(&by_ref, &args);
    assert!(unmade.status.success(), "{}", stderr(&unmade));
    assert_eq!(stdout(&unmade), "from-git");
    assert!(stderr(&unmade).contains("continuing with the cached base clone"));

    // and a primary history that cannot be locked, to the base's
    let lock = fs::read_dir(work.path("githistprimary/git"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().ends_with("-history.lock"))
        .expect("the history clone's lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    let args = ["--cache-dir", &hist_primary, "--cache-base-dir", &hist_base];
    let counted = run_on(&count, &args);
    assert!(counted.status.success(), "{}", stderr(&counted));
    assert_eq!(stdout(&counted), "1");

    git(&clone, &["pack-refs", "--all"]);
    let packed = work
        .iets()
        .env("IETS_OFFLINE", "1")
        .env("NIX_DAEMON_SOCKET_PATH", "/nonexistent/iets-no-daemon")
        .args(["eval", "--impure", "--raw", "--no-tracing-cache"])
        .args(["--cache-dir", &seeded, "-E", &by_ref])
        .output()
        .unwrap();
    assert!(packed.status.success(), "{}", stderr(&packed));
    assert_eq!(stdout(&packed), "from-git");

    // a clone whose `HEAD` is detached answers the default branch with it
    let head = git(&clone, &["rev-parse", "HEAD"]);
    fs::write(clone.join("HEAD"), format!("{head}\n")).unwrap();
    let detached = run_on(&by_ref, &["--cache-read-only", "--cache-dir", &seeded]);
    assert!(detached.status.success(), "{}", stderr(&detached));
    assert_eq!(stdout(&detached), "from-git");

    let cold = run(&["--cache-read-only", "--cache-dir", &work.s("gitcold")]);
    assert!(!cold.status.success());
    let err = stderr(&cold);
    assert!(
        err.contains(&rev) && err.contains("--cache-read-only keeps iets from fetching it"),
        "{err}"
    );
}

/// A primary entry that no longer holds, or that does not open, does not
/// hide the base's: a read-only run, which cannot replace the primary's,
/// hits the base's, and so does a writable one past a damaged entry.
#[rstest]
fn the_base_answers_past_a_primary_entry_that_fails(work: Work) {
    let run = |args: &[&str], value: &str| {
        let o = work
            .iets()
            .env("IETS_BASE_PROBE", value)
            .args(["eval", "--impure", "--raw", "--timings"])
            .args(args)
            .args(["-E", r#"builtins.getEnv "IETS_BASE_PROBE""#])
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", stderr(&o));
        (stdout(&o), stderr(&o))
    };
    let (primary, base) = (work.s("failprimary"), work.s("failbase"));
    assert_eq!(run(&["--cache-dir", &primary], "one").0, "one");
    assert_eq!(run(&["--cache-dir", &base], "two").0, "two");
    let both = ["--cache-dir", &primary, "--cache-base-dir", &base];
    let read_only = [&both[..], &["--cache-read-only"]].concat();
    let (out, err) = run(&read_only, "two");
    assert_eq!(out, "two");
    assert!(err.contains("cache: hit"), "{err}");

    // a primary entry that does not open is discarded, and the base answers
    let entry = fs::read_dir(work.path("failprimary/trace"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join("entry"))
        .find(|p| p.is_file())
        .expect("the primary's entry");
    fs::write(&entry, b"damaged").unwrap();
    let (out, err) = run(&both, "two");
    assert_eq!(out, "two");
    assert!(err.contains("cache: hit"), "{err}");
    assert!(!entry.exists(), "the damaged entry stays");
}

/// An entry from the base that read a variable is checked with the base's
/// own key, so it hits from a fresh writable primary as well as read-only.
/// The last `--cache-base-dir` given is the one used.
#[rstest]
fn a_base_entry_that_read_a_variable_hits(work: Work) {
    let base = work.s("envbase");
    let run = |args: &[&str], value: &str| {
        let o = work
            .iets()
            .env("IETS_BASE_PROBE", value)
            .args(["eval", "--impure", "--raw", "--timings"])
            .args(args)
            .args(["-E", r#"builtins.getEnv "IETS_BASE_PROBE""#])
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", stderr(&o));
        (stdout(&o), stderr(&o))
    };
    let (out, err) = run(&["--cache-dir", &base], "one");
    assert_eq!(out, "one");
    assert!(err.contains("cache: wrote"), "{err}");

    let primary = work.s("envprimary");
    let nowhere = work.s("nowhere");
    let layered = [
        "--cache-dir",
        &primary,
        "--cache-base-dir",
        &nowhere,
        "--cache-base-dir",
        &base,
    ];
    let (out, err) = run(&layered, "one");
    assert_eq!(out, "one");
    assert!(err.contains("cache: hit"), "{err}");
    let read_only = work.s("envro");
    let (_, err) = run(
        &[
            "--cache-dir",
            &read_only,
            "--cache-base-dir",
            &base,
            "--cache-read-only",
        ],
        "one",
    );
    assert!(err.contains("cache: hit"), "{err}");

    let (out, err) = run(&layered, "two");
    assert_eq!(out, "two");
    assert!(err.contains("cache: miss ("), "{err}");
}

/// A read-only `--cache-dir` that others can open is read only as far as no
/// one else can write in it: an entry others can write is skipped, and a
/// directory in it others can write refuses the store.
#[rstest]
fn a_read_only_cache_others_can_write_in_is_not_trusted(work: Work) {
    let cache = work.s("rowrite");
    let top = work.write("rw/top.nix", "40 + 2\n");
    assert_eq!(work.eval(&["--cache-dir", &cache, &top]).out, "42");
    let mode = |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
    let trace = work.path("rowrite/trace");
    let (dir, file) = {
        let mut stack = vec![trace.clone()];
        let mut found = None;
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                let ft = e.file_type().unwrap();
                if ft.is_dir() {
                    stack.push(e.path());
                } else if found.is_none() && d != trace {
                    found = Some((d.clone(), e.path()));
                }
            }
        }
        found.expect("an entry file")
    };
    let ro = || {
        work.iets()
            .args(["eval", "--impure", "--strict", "--timings"])
            .args(["--cache-dir", &cache, "--cache-read-only", &top])
            .output()
            .unwrap()
    };
    // others may open it
    mode(&trace, 0o755);
    assert!(stderr(&ro()).contains("cache: hit"), "{}", stderr(&ro()));
    mode(&file, 0o666);
    let skipped = ro();
    assert!(skipped.status.success(), "{}", stderr(&skipped));
    assert_eq!(stdout(&skipped), "42");
    assert!(
        !stderr(&skipped).contains("cache: hit"),
        "{}",
        stderr(&skipped)
    );
    // a base that holds the primary's directory does not vouch for it
    let under_base = work
        .iets()
        .args(["eval", "--impure", "--strict", "--timings"])
        .args(["--cache-dir", &cache, "--cache-base-dir", &work.s("")])
        .args(["--cache-read-only", &top])
        .output()
        .unwrap();
    assert!(under_base.status.success(), "{}", stderr(&under_base));
    assert!(
        !stderr(&under_base).contains("cache: hit"),
        "{}",
        stderr(&under_base)
    );
    mode(&file, 0o600);
    // named as the base too, it is trusted as the base is
    mode(&trace, 0o777);
    let as_base = work
        .iets()
        .args(["eval", "--impure", "--strict", "--timings"])
        .args(["--cache-dir", &cache, "--cache-base-dir", &cache])
        .args(["--cache-read-only", &top])
        .output()
        .unwrap();
    assert!(
        stderr(&as_base).contains("cache: hit"),
        "{}",
        stderr(&as_base)
    );
    assert!(
        !stderr(&as_base).contains("will not use it"),
        "{}",
        stderr(&as_base)
    );
    mode(&trace, 0o755);
    mode(&dir, 0o777);
    let refused = ro();
    assert_eq!(stdout(&refused), "42");
    assert!(
        stderr(&refused).contains("holds a directory another user owns or can write to"),
        "{}",
        stderr(&refused)
    );
    mode(&dir, 0o700);
}

#[rstest]
fn cache_read_only_and_base_dir_layering(work: Work) {
    let base = work.s("basecache");
    let overlay = work.s("overlaycache");
    let big_body = format!("{}\n41 + 1\n", "# pad\n".repeat(300));
    let dep = work.write("ro/dep.nix", &big_body);
    let top = work.write("ro/top.nix", "import ./dep.nix\n");

    // 1. Seed the base cache (trace + ir).
    let seed = work.eval(&["--cache-dir", &base, &top]);
    assert_eq!(seed.rc, 0, "{}", seed.status);
    assert_eq!(seed.out, "42");
    assert!(seed.status.contains("miss (no entry)"));
    assert_eq!(entries(&work.path("basecache/trace")), 1);
    // a hit touches its entry's directory, which `fingerprint` does not see:
    // two days old, so a touch, which waits a day between two, would show
    let entry_dirs: Vec<PathBuf> = fs::read_dir(work.path("basecache/trace"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    let old = SystemTime::now() - Duration::from_secs(2 * 86_400);
    for d in &entry_dirs {
        fs::File::open(d).unwrap().set_modified(old).unwrap();
    }
    let dir_times = || -> Vec<SystemTime> {
        let mtime = |d: &PathBuf| fs::metadata(d).unwrap().modified().unwrap();
        entry_dirs.iter().map(mtime).collect()
    };
    let dirs_before = dir_times();

    let _guard = ReadOnlyGuard(work.path("basecache"));
    set_tree_readonly(&work.path("basecache"), true);
    let base_before = fingerprint(&work.path("basecache"));

    // 3. --cache-read-only hits the 0555 base cache directly without writing anything.
    let ro_hit = work.eval(&["--cache-dir", &base, "--cache-read-only", &top]);
    assert_eq!(ro_hit.rc, 0, "{}", ro_hit.status);
    assert_eq!(ro_hit.out, "42");
    assert!(
        ro_hit.status.contains("cache: hit"),
        "expected read-only cache hit: {}",
        ro_hit.status
    );
    assert_eq!(fingerprint(&work.path("basecache")), base_before);
    assert_eq!(dir_times(), dirs_before);

    // 4. --cache-read-only on a miss writes nothing.
    let other = work.write("ro/other.nix", "20 + 22\n");
    let ro_miss = work.eval(&["--cache-dir", &base, "--cache-read-only", &other]);
    assert_eq!(ro_miss.rc, 0, "{}", ro_miss.status);
    assert_eq!(ro_miss.out, "42");
    assert!(ro_miss.status.contains("miss"));
    assert_eq!(fingerprint(&work.path("basecache")), base_before);

    // A read-only run cannot make its --cache-dir private, so it refuses one
    // that others can write to; one they can only read is used (above).
    let trace = work.path("basecache/trace");
    fs::set_permissions(&trace, fs::Permissions::from_mode(0o575)).unwrap();
    let shared = work
        .iets()
        .args([
            "eval",
            "--impure",
            "--timings",
            "--cache-read-only",
            "--cache-dir",
        ])
        .args([&base, &top])
        .output()
        .unwrap();
    fs::set_permissions(&trace, fs::Permissions::from_mode(0o555)).unwrap();
    assert_eq!(stdout(&shared), "42");
    let shared_err = stderr(&shared);
    assert!(
        shared_err.contains("is writable by other users") && !shared_err.contains("cache: hit"),
        "expected the group-writable read-only store to be refused: {shared_err}"
    );

    // 5. --cache-base-dir layers read-only base beneath writable overlay.
    // Touch dep.nix with same content -> forces SHA-256 rehash + refresh into overlay only.
    // A file written in the last two seconds is rehashed too, so count none exactly.
    touch(1_700_000_000, &[&dep]);
    let layered = work.eval(&["--cache-dir", &overlay, "--cache-base-dir", &base, &top]);
    assert_eq!(layered.rc, 0, "{}", layered.status);
    assert_eq!(layered.out, "42");
    assert!(
        layered.status.contains("cache: hit") && !layered.status.contains(" 0 rehashed"),
        "expected layered hash-verified hit from base: {}",
        layered.status
    );
    assert_eq!(fingerprint(&work.path("basecache")), base_before);
    assert_eq!(
        entries(&work.path("overlaycache/trace")),
        1,
        "refreshed entry must be written to writable overlay"
    );

    // 6. Second run hits the overlay's refreshed entry.
    let overlay_hit = work.eval(&["--cache-dir", &overlay, "--cache-base-dir", &base, &top]);
    assert_eq!(overlay_hit.rc, 0, "{}", overlay_hit.status);
    assert!(
        overlay_hit.status.contains("cache: hit"),
        "expected a hit from overlay: {}",
        overlay_hit.status
    );

    // 7. IR cache also falls back to read-only base when tracing cache is disabled.
    let overlay_ir = work.s("overlayir");
    let ir_out = work
        .iets()
        .env("IETS_IR_STATS", "1")
        .args([
            "eval",
            "--impure",
            "--no-tracing-cache",
            "--cache-dir",
            &overlay_ir,
            "--cache-base-dir",
            &base,
            &top,
        ])
        .output()
        .unwrap();
    assert!(ir_out.status.success(), "{}", stderr(&ir_out));
    assert_eq!(stdout(&ir_out), "42");
    assert!(
        stderr(&ir_out).contains("ir-cache load"),
        "expected IR load from read-only base: {}",
        stderr(&ir_out)
    );
    assert_eq!(fingerprint(&work.path("basecache")), base_before);

    // Input store (inputs/) also falls back to read-only base for locked flakes.
    set_tree_readonly(&work.path("basecache"), false);
    let tbsrc = work.path("ro-tbsrc");
    work.write("ro-tbsrc/a", "from-base-inputs\n");
    let tgz = work.path("ro-tb.tar.gz");
    let tar_status = Command::new("tar")
        // none of the developer's `TAR_OPTIONS`, which could leave a file out
        .env_remove("TAR_OPTIONS")
        .args([
            "czf",
            tgz.to_str().unwrap(),
            "-C",
            work.path("").to_str().unwrap(),
            "ro-tbsrc",
        ])
        .status()
        .unwrap();
    assert!(tar_status.success());
    let nar_hash = iets::store::nar::nar_hash(&tbsrc).unwrap().to_sri();
    let url = format!("file://{}", tgz.display());
    let fl = work.s("ro-flake");
    work.write(
        "ro-flake/flake.nix",
        &format!(
            r#"{{ inputs.tb = {{ url = "{url}"; flake = false; }}; outputs = {{ self, tb }}: {{ v = builtins.readFile (tb + "/a"); }}; }}"#
        ),
    );
    work.write(
        "ro-flake/flake.lock",
        &format!(
            r#"{{
  "nodes": {{
    "root": {{ "inputs": {{ "tb": "tb" }} }},
    "tb": {{
      "flake": false,
      "locked": {{
        "lastModified": 1,
        "narHash": "{nar_hash}",
        "type": "tarball",
        "url": "{url}"
      }},
      "original": {{ "type": "tarball", "url": "{url}" }}
    }}
  }},
  "root": "root",
  "version": 7
}}"#
        ),
    );
    let seed_fl_res = work
        .iets()
        .env("NIX_DAEMON_SOCKET_PATH", "/nonexistent/iets-no-daemon")
        .args([
            "eval",
            "--impure",
            "--raw",
            "--cache-dir",
            &base,
            &format!("{fl}#v"),
        ])
        .output()
        .unwrap();
    assert!(seed_fl_res.status.success(), "{}", stderr(&seed_fl_res));
    assert_eq!(stdout(&seed_fl_res), "from-base-inputs");
    // nothing but the base's inputs/ can answer now
    fs::remove_file(&tgz).unwrap();

    // two days old, so a touch, which waits a day between two, would show
    let old = SystemTime::now() - Duration::from_secs(2 * 86_400);
    for (f, _, _) in fingerprint(&work.path("basecache/inputs")) {
        fs::File::open(&f).unwrap().set_modified(old).unwrap();
    }
    set_tree_readonly(&work.path("basecache"), true);
    let base_fl_before = fingerprint(&work.path("basecache"));
    let overlay_fl = work.s("overlayfl");
    let ro_fl_res = work
        .iets()
        .env("IETS_OFFLINE", "1")
        .env("NIX_DAEMON_SOCKET_PATH", "/nonexistent/iets-no-daemon")
        .args([
            "eval",
            "--impure",
            "--raw",
            "--no-tracing-cache",
            "--cache-dir",
            &overlay_fl,
            "--cache-base-dir",
            &base,
            &format!("{fl}#v"),
        ])
        .output()
        .unwrap();
    assert!(ro_fl_res.status.success(), "{}", stderr(&ro_fl_res));
    assert_eq!(stdout(&ro_fl_res), "from-base-inputs");
    assert_eq!(fingerprint(&work.path("basecache")), base_fl_before);

    // Without the base, the input is cold, and a read-only run cannot store it.
    let cold = work
        .iets()
        .env("NIX_DAEMON_SOCKET_PATH", "/nonexistent/iets-no-daemon")
        .args([
            "eval",
            "--impure",
            "--raw",
            "--cache-read-only",
            "--cache-dir",
        ])
        .arg(work.s("coldcache"))
        .arg(format!("{fl}#v"))
        .output()
        .unwrap();
    assert!(!cold.status.success());
    let cold_err = stderr(&cold);
    assert!(
        cold_err.contains("cannot fetch input")
            && cold_err.contains("--cache-read-only keeps iets from storing it"),
        "{cold_err}"
    );

    // Foreign directory with no format version is refused in read-only mode.
    let bad_base = work.s("badbase");
    work.write("badbase/trace/unexpected.txt", "nope");
    let bad = work
        .iets()
        .args([
            "eval",
            "--impure",
            "--cache-dir",
            &bad_base,
            "--cache-read-only",
            &other,
        ])
        .output()
        .unwrap();
    assert!(bad.status.success());
    assert!(
        stderr(&bad).contains("is not an iets cache"),
        "expected foreign-file rejection: {}",
        stderr(&bad)
    );
    // a `--cache-dir` that is the base however spelled is the base, never
    // written: the run misses, evaluates, and leaves it as it was
    let spelled = format!("{}/../{}", work.s("ro"), "basecache");
    // writable, so a write the layering lets through would land
    set_tree_readonly(&work.path("basecache"), false);
    let base_now = fingerprint(&work.path("basecache"));
    let third = work.write("ro/third.nix", "40 + 3\n");
    let as_base = work.eval(&["--cache-dir", &spelled, "--cache-base-dir", &base, &third]);
    assert_eq!(as_base.rc, 0, "{}", as_base.status);
    assert_eq!(as_base.out, "43");
    assert_eq!(fingerprint(&work.path("basecache")), base_now);

    // as a base, it names the option that put it there
    let bad = work
        .iets()
        .args(["eval", "--impure", "--cache-base-dir", &bad_base, &other])
        .output()
        .unwrap();
    assert!(bad.status.success());
    assert!(
        stderr(&bad).contains("point --cache-base-dir"),
        "expected the base's option: {}",
        stderr(&bad)
    );
}
