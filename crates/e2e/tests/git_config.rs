//! A repository can come from a stranger. The programs that its config names
//! never run; those of the user's own config do where Nix starts git too.
#![cfg(unix)]

use iets_e2e::{e2e, hermetic};

use e2e::git;
use hermetic::{Iets, bin, stderr, stdout};
use rstest::rstest;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::{TempDir, tempdir};

const KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// `repo`, whose one commit has a signature that no key made, and a global
/// config `user`. Each names programs that leave a file `ran-WHO-NAME`.
struct Work(TempDir);

impl Work {
    fn new() -> Work {
        let w = Work(tempdir().unwrap());
        let repo = w.repo();
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join(".gitattributes"), "* filter=x\n").unwrap();
        fs::write(repo.join("a"), "a\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "one"]);
        let commit = stdout(&git(&repo, &["cat-file", "commit", "HEAD"]));
        let signature =
            "gpgsig -----BEGIN SSH SIGNATURE-----\n U1NI\n -----END SSH SIGNATURE-----\n\n";
        let signed = commit.replacen("\n\n", &format!("\n{signature}"), 1) + "\n";
        fs::write(repo.join(".git/signed"), signed).unwrap();
        let add = ["hash-object", "-t", "commit", "-w", ".git/signed"];
        let rev = stdout(&git(&repo, &add));
        git(&repo, &["update-ref", "HEAD", &rev]);
        fs::write(w.0.path().join("user"), w.config("user")).unwrap();
        let mut own = fs::read_to_string(repo.join(".git/config")).unwrap();
        own.push_str(&w.config("repo"));
        fs::write(repo.join(".git/config"), own).unwrap();
        w
    }

    fn repo(&self) -> PathBuf {
        self.0.path().join("repo")
    }

    fn config(&self, who: &str) -> String {
        let program = |name: &str| {
            let file = self.0.path().join(format!("{who}-{name}"));
            let marker = self.0.path().join(format!("ran-{who}-{name}"));
            fs::write(&file, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
            file.display().to_string()
        };
        format!(
            "[core]\nsshCommand = {}\n[gpg \"ssh\"]\nprogram = {}\n[filter \"x\"]\nclean = {}\n",
            program("ssh"),
            program("keygen"),
            program("clean"),
        )
    }

    /// The programs that ran while iets evaluated `expr` in `repo`.
    fn ran(&self, iets: &Iets, expr: &str, env: &[(&str, &str)]) -> (Vec<String>, String) {
        let out = (iets.cmd())
            .args(["eval", "--no-cache", "--impure", "--raw", "-E", expr])
            .env("GIT_CONFIG_GLOBAL", self.0.path().join("user"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .envs(env.iter().copied())
            .current_dir(self.repo())
            .output()
            .unwrap();
        let ran = e2e::ls(self.0.path());
        let ran = ran.iter().filter_map(|n| n.strip_prefix("ran-"));
        let text = format!("{}{}", stdout(&out), stderr(&out));
        (ran.map(str::to_string).collect(), text)
    }
}

fn quoted(p: &Path) -> String {
    format!("\"{}\"", p.display())
}

#[rstest]
#[case::plain(&[])]
#[case::other_file_for_git_config(&[("GIT_CONFIG", "/dev/null")])]
fn a_working_tree_starts_no_filter(bin: Iets, #[case] env: &[(&str, &str)]) {
    let w = Work::new();
    fs::write(w.repo().join("a"), "b\n").unwrap();
    let expr = format!("(builtins.fetchGit {}).dirtyRev", quoted(&w.repo()));
    let (ran, text) = w.ran(&bin, &expr, env);
    assert!(text.contains("-dirty"), "{text}");
    assert_eq!(ran, [""; 0], "{text}");
}

#[rstest]
fn a_remote_is_reached_with_the_ssh_of_the_user(bin: Iets) {
    let w = Work::new();
    let expr = r#"(builtins.fetchGit "ssh://host.invalid/x").rev"#;
    let (ran, text) = w.ran(&bin, expr, &[]);
    assert_eq!(ran, ["user-ssh"], "{text}");
}

#[rstest]
#[case::none(&[("GIT_CONFIG_GLOBAL", "/dev/null")], &[])]
#[case::file(&[], &["user-keygen"])]
#[case::environment(
    &[
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "gpg.ssh.program"),
        ("GIT_CONFIG_VALUE_0", "../user-keygen"),
    ],
    &["user-keygen"]
)]
fn a_signature_is_checked_with_the_program_of_the_user(
    bin: Iets,
    #[case] env: &[(&str, &str)],
    #[case] want: &[&str],
) {
    let w = Work::new();
    let rev = stdout(&git(&w.repo(), &["rev-parse", "HEAD"]));
    let expr = format!(
        r#"(builtins.fetchGit {{ url = {}; rev = "{rev}"; verifyCommit = true; publicKey = "{KEY}"; }}).rev"#,
        quoted(&w.repo())
    );
    let (ran, text) = w.ran(&bin, &expr, env);
    assert!(text.contains("signature verification"), "{text}");
    assert_eq!(ran, want, "{text}");
}
