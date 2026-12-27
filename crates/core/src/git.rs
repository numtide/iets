//! The one place that starts git. A repository can come from a stranger, and
//! its config, attributes and hooks name programs that git runs. Nix reads a
//! repository with libgit2, which runs none of them, and no command that iets
//! starts from here runs one either. The user's own config counts, but not
//! its filter drivers: libgit2 does not run those. nix/ast-grep/no-other-git.yml
//! keeps every other module out.

use crate::sys::{self, OsStrExt};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Stdio};
use std::{env, fs, io};

/// The settings with a fixed name that make git run a program while it reads.
/// The `gpg` ones are git's own defaults.
const OFF: &[&str] = &[
    "core.fsmonitor=false",
    "core.hooksPath=/dev/null",
    "log.showSignature=false",
    "gpg.program=gpg",
    "gpg.x509.program=gpgsm",
    "gpg.ssh.program=ssh-keygen",
];

/// The variable that is the empty value of a `--config-env`.
const EMPTY: &str = "GIT_NO_DRIVER";

/// Whether git can open `dot`, a Git directory or a `gitdir:` file.
fn is_repository(dot: &Path) -> bool {
    let mut c = Command::new(sys::program(OsStr::new("git")));
    c.args(["rev-parse", "--resolve-git-dir"]).arg(dot);
    c.output().is_ok_and(|o| o.status.success())
}

/// Whether `dir` is a Git directory rather than a work tree: no `.git` in it,
/// and the `HEAD` and `objects` that setup.c:is_git_directory looks for.
fn is_git_dir(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join(".git")).is_err()
        && dir.join("HEAD").is_file()
        && dir.join("objects").is_dir()
}

/// The variables that move git away from the repository at `dir`. libgit2,
/// which Nix reads with, takes none of them, and `--bare` does not override
/// a `GIT_DIR` that a hook or a caller set.
const LOCATION: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

fn git(dir: &Path) -> Command {
    let mut c = Command::new(sys::program(OsStr::new("git")));
    c.arg("-C").arg(dir);
    for k in LOCATION {
        c.env_remove(k);
    }
    // git looks above `dir` when the `.git` there is not a repository
    if let Ok(real) = sys::fs::canonicalize(dir) {
        match env::join_paths(real.parent()) {
            Ok(above) => {
                c.env("GIT_CEILING_DIRECTORIES", above);
            }
            // the list cannot hold a path with a `:`
            Err(_) => {
                let dot = real.join(".git");
                if fs::symlink_metadata(&dot).is_ok() && !is_repository(&dot) {
                    c.env("GIT_DIR", dot); // git fails, and does not search
                }
            }
        }
    }
    // a partial clone would fetch a missing object, over any transport
    c.env("GIT_NO_LAZY_FETCH", "1")
        // it names the one file that `git config` would read
        .env_remove("GIT_CONFIG");
    c
}

/// git in `dir`, a repository on this machine, for a command that only reads
/// objects, refs, the index or the config. [`status`] is the one for the
/// working tree. A command that makes a diff would still run the `diff.NAME`
/// drivers, and one that writes would run the hooks that the config names.
pub fn plumbing(dir: &Path) -> Command {
    let mut c = git(dir);
    // without it `git status` rewrites the index, which direnv watches
    c.arg("--no-optional-locks");
    // A Git directory is read as one. The one `git submodule` keeps for a
    // submodule names its checkout in `core.worktree`, and git fails when
    // that is gone, as `git clean` leaves it after a checkout from before the
    // submodule. `--bare` drops the work tree; a bare repository has none.
    if is_git_dir(dir) {
        c.arg("--bare");
    }
    for setting in OFF {
        c.args(["-c", setting]);
    }
    c.env("GIT_ALLOW_PROTOCOL", "")
        // `refs/replace` gives a revision the content of another one
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    c
}

/// git in `dir`, a repository on this machine, for `git status`. It compares
/// a file of the working tree with its blob, so it runs the `filter.NAME`
/// driver of the file. git has no option against that, so this asks for the
/// names first.
pub fn status(dir: &Path) -> io::Result<Command> {
    let args = ["config", "--list", "--name-only", "-z"];
    let (code, list) = output(plumbing(dir).args(args))?;
    if code != 0 {
        return Err(io::Error::other("`git config --list` failed"));
    }
    let mut keys: Vec<&[u8]> = list
        .split(|&b| b == 0)
        .filter(|k| k.starts_with(b"filter."))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let mut c = plumbing(dir);
    for key in keys {
        // not `-c`: a name can have a `=`
        let mut arg = OsString::from("--config-env=");
        arg.push(OsStr::from_bytes(key));
        arg.push("=");
        arg.push(EMPTY);
        c.arg(arg);
    }
    c.env(EMPTY, "");
    Ok(c)
}

/// The exit status and the stdout of `c`. Its stderr is inherited.
pub fn output(c: &mut Command) -> io::Result<(i32, Vec<u8>)> {
    let out = c.stdin(Stdio::null()).stderr(Stdio::inherit()).output()?;
    Ok((out.status.code().unwrap_or(-1), out.stdout))
}

/// git in `dir`, a clone that iets made, to talk to a remote over one of
/// `protocols`. `GIT_ALLOW_PROTOCOL` wins over the user's config: `ext::` and
/// other remote helpers can run commands. The ssh command, the credentials
/// and the `insteadOf` of the user count.
pub fn transport(dir: &Path, protocols: &str) -> Command {
    let mut c = git(dir);
    c.env("GIT_ALLOW_PROTOCOL", protocols);
    c
}

/// The value that the user gives `key`, in a config file or in the
/// environment. The config of the repository in `dir` does not count.
pub fn users_value(dir: &Path, key: &str) -> Option<String> {
    let args = ["config", "-z", "--show-scope", "--get-all", key];
    let (_, out) = output(git(dir).args(args)).ok()?;
    let out = String::from_utf8(out).ok()?;
    let fields: Vec<&str> = out.split('\0').collect();
    let (pairs, _) = fields.as_chunks::<2>();
    pairs
        .iter()
        .rfind(|[scope, _]| ["system", "global", "command"].contains(scope))
        .map(|[_, value]| value.to_string())
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use crate::sys::fs::make_executable;
    use rstest::rstest;
    use std::path::PathBuf;
    use tempfile::TempDir;

    pub(crate) fn run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false", "-C"])
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Makes a repository with one commit in `dir`, and gives its revision.
    pub(crate) fn commit(dir: &Path, files: &[(&str, &str)]) -> String {
        run(dir, &["init", "-q"]);
        for (name, text) in files {
            fs::write(dir.join(name), text).unwrap();
        }
        run(dir, &["add", "-A"]);
        run(dir, &["commit", "-qm", "one"]);
        run(dir, &["rev-parse", "HEAD"])
    }

    /// A new commit with the tree of `HEAD` and a signature that no key made.
    pub(crate) fn sign_head(dir: &Path, kind: &str) {
        let head = run(dir, &["cat-file", "commit", "HEAD"]);
        let (fields, message) = head.split_once("\n\n").unwrap();
        let signature = format!("gpgsig -----BEGIN {kind}-----\n \n iQ\n -----END {kind}-----");
        let file = dir.join(".git/signed");
        fs::write(&file, format!("{fields}\n{signature}\n\n{message}\n")).unwrap();
        let add = ["hash-object", "-t", "commit", "-w", ".git/signed"];
        let signed = run(dir, &add);
        run(dir, &["update-ref", "HEAD", &signed]);
    }

    /// A program at `path` that adds its own name to the file `ran` beside it.
    pub(crate) fn program(path: &Path) {
        let text = "#!/bin/sh\necho \"${0##*/}\" >> \"${0%/*}/ran\"\n";
        fs::write(path, text).unwrap();
        make_executable(&fs::File::open(path).unwrap()).unwrap();
    }

    pub(crate) fn add_config(root: &Path, text: &str) {
        let file = root.join(".git/config");
        let own = fs::read_to_string(&file).unwrap();
        fs::write(&file, own + text).unwrap();
    }

    struct Work {
        dir: TempDir,
        root: PathBuf,
    }

    /// A repository, and beside it the program `evil`.
    fn work() -> Work {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir(&root).unwrap();
        commit(&root, &[("a", "a")]);
        program(&dir.path().join("evil"));
        Work { dir, root }
    }

    impl Work {
        fn ran(&self) -> String {
            fs::read_to_string(self.dir.path().join("ran")).unwrap_or_default()
        }

        fn evil(&self) -> String {
            self.dir.path().join("evil").display().to_string()
        }

        /// `git ARGS`, which finds `name` beside the repository before the
        /// one of this machine.
        fn with_program(&self, name: &str, args: &[&str]) {
            program(&self.dir.path().join(name));
            let path = env::var_os("PATH").unwrap();
            let dirs = [self.dir.path().to_path_buf()].into_iter();
            let path = env::join_paths(dirs.chain(env::split_paths(&path))).unwrap();
            output(plumbing(&self.root).args(args).env("PATH", path)).unwrap();
        }
    }

    #[rstest]
    #[case::pgp("PGP SIGNATURE", "gpg", "gpg")]
    #[case::openpgp("PGP SIGNATURE", "gpg \"openpgp\"", "gpg")]
    #[case::x509("SIGNED MESSAGE", "gpg \"x509\"", "gpgsm")]
    #[case::ssh("SSH SIGNATURE", "gpg \"ssh\"", "ssh-keygen")]
    fn a_signature_is_checked_with_the_default_program(
        #[case] kind: &str,
        #[case] section: &str,
        #[case] default: &str,
    ) {
        let w = work();
        sign_head(&w.root, kind);
        let signers = "[gpg \"ssh\"]\nallowedSignersFile = /dev/null\n";
        let own = format!("{signers}[{section}]\nprogram = {}\n", w.evil());
        add_config(&w.root, &own);
        w.with_program(default, &["verify-commit", "HEAD"]);
        let ran = w.ran();
        assert!(ran.starts_with(default) && !ran.contains("evil"), "{ran}");
    }

    /// `git log` prints what `gpg` says before the date that iets reads.
    #[test]
    fn a_log_checks_no_signature() {
        let w = work();
        sign_head(&w.root, "PGP SIGNATURE");
        add_config(&w.root, "[log]\nshowSignature = true\n");
        w.with_program("gpg", &["log", "-1", "--format=%ct"]);
        assert_eq!(w.ran(), "");
        let evil = format!("gpg.program={}", w.evil());
        run(&w.root, &["-c", &evil, "log"]);
        assert_ne!(w.ran(), "", "a plain git checks it");
    }

    #[test]
    fn a_hook_does_not_run() {
        let w = work();
        let hook = w.root.join(".git/hooks/reference-transaction");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::copy(w.evil(), &hook).unwrap();
        let ran = hook.with_file_name("ran");
        output(plumbing(&w.root).args(["update-ref", "refs/heads/x", "HEAD"])).unwrap();
        assert!(!ran.exists());
        let hooks = ["-c", "core.hooksPath=.git/hooks"];
        let update = ["update-ref", "refs/heads/y", "HEAD"];
        run(&w.root, &[&hooks[..], &update].concat());
        assert!(ran.exists(), "a plain git does not run the hook");
    }

    /// Either variable is enough: git before 2.45 does not know the first one.
    #[rstest]
    #[case("GIT_NO_LAZY_FETCH")]
    #[case("GIT_ALLOW_PROTOCOL")]
    fn a_missing_object_is_not_fetched(#[case] without: &str) {
        let w = work();
        let evil = w.evil();
        add_config(
            &w.root,
            &format!(
                "[core]\nrepositoryFormatVersion = 1\nsshCommand = {evil}\n\
                 [extensions]\npartialClone = o\n\
                 [remote \"o\"]\nurl = ssh://h.invalid/x\npromisor = true\n"
            ),
        );
        let ask = ["cat-file", "-e", "0123456789012345678901234567890123456789"];
        output(plumbing(&w.root).env_remove(without).args(ask)).unwrap();
        assert_eq!(w.ran(), "");
        let mut plain = Command::new("git");
        output(plain.arg("-C").arg(&w.root).args(ask)).unwrap();
        assert_ne!(w.ran(), "", "a plain git does not fetch it");
    }
}
