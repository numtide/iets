//! Pure evaluation is the native default, and a checkout with no flake is
//! what a pure run may read (docs/explanation/flakes-and-sources.md).

mod hermetic;

use hermetic::{Iets, bin, stderr, stdout};
use rstest::{fixture, rstest};

#[cfg(unix)]
use std::ffi::OsStr;
use std::fs;
#[cfg(unix)]
use std::os::unix::{ffi::OsStrExt, fs::symlink};
use std::path::{Path, PathBuf};
use std::process::Output;
use tempfile::{TempDir, tempdir};

/// `p` resolved. A project root is the cwd's text as given, so a test runs
/// iets here and names files below it: `/var` is a link on macOS, `TEMP` a
/// short name on Windows runners.
fn resolved(p: &Path) -> PathBuf {
    iets::sys::fs::canonicalize(p).unwrap()
}

/// The evaluator's form of `p`: `/C:/...` on Windows, which keeps
/// backslashes out of the string.
fn internal(p: &Path) -> String {
    String::from_utf8(iets::sys::path_to_internal(p)).unwrap()
}

fn run(bin: &Iets, dir: &Path, args: &[&str]) -> Output {
    bin.cmd()
        .args(args)
        .current_dir(dir)
        .env("IETS_CACHE", "0")
        .output()
        .expect("run iets")
}

/// A project holding `repo/read.nix`, which reads `repo/in.txt`, and
/// `outside.txt` beside the project. The marker is an `iets.toml`: a working
/// tree would need a real SCM here, and `project::tests` covers the markers
/// that `source::scm` supplies.
fn checkout() -> TempDir {
    let d = tempdir().unwrap();
    let repo = d.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("iets.toml"), "").unwrap();
    fs::write(d.path().join("outside.txt"), "out").unwrap();
    fs::write(repo.join("in.txt"), "in").unwrap();
    fs::write(repo.join("read.nix"), "builtins.readFile ./in.txt").unwrap();
    fs::write(repo.join("up.nix"), "builtins.readFile ../outside.txt").unwrap();
    fs::write(repo.join("env.nix"), "builtins.getEnv \"IETS_TEST_VAR\"").unwrap();
    d
}

#[rstest]
fn a_read_in_the_project_is_pure_and_one_above_it_is_not(bin: Iets) {
    let d = checkout();
    let repo = d.path().join("repo");

    let o = run(&bin, &repo, &["eval", "--raw", "-f", "read.nix"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), "in");

    let o = run(&bin, &repo, &["eval", "--raw", "-f", "up.nix"]);
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let e = stderr(&o);
    assert!(
        e.contains("outside.txt' is forbidden in pure evaluation mode"),
        "{e}"
    );

    let o = run(&bin, &repo, &["eval", "--raw", "--impure", "-f", "up.nix"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), "out");
}

/// A link or a `..` that leads out of the project is read as what it reaches.
#[cfg(unix)]
#[rstest]
#[case::file_link("builtins.readFile ./file-link")]
#[case::dir_link("builtins.readFile ./dir-link/outside.txt")]
#[case::import_link("import ./nix-link")]
#[case::home_dots("builtins.readFile ~/repo/../outside.txt")]
#[case::path_exists("if builtins.pathExists ./dir-link/outside.txt then \"\" else 0")]
fn a_link_out_of_the_project_is_forbidden(bin: Iets, #[case] expr: &str) {
    let d = checkout();
    let repo = d.path().join("repo");
    fs::write(d.path().join("outside.nix"), "1").unwrap();
    symlink("../outside.txt", repo.join("file-link")).unwrap();
    symlink("..", repo.join("dir-link")).unwrap();
    symlink("../outside.nix", repo.join("nix-link")).unwrap();
    fs::write(repo.join("e.nix"), expr).unwrap();
    let o = bin
        .cmd()
        .args(["eval", "--raw", "-f", "e.nix"])
        .current_dir(&repo)
        .env("HOME", d.path())
        .env("IETS_CACHE", "0")
        .output()
        .expect("run iets");
    if expr.contains("pathExists") {
        assert!(
            stderr(&o).contains("cannot coerce an integer"),
            "{}",
            stderr(&o)
        );
        return;
    }
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let e = stderr(&o);
    assert!(e.contains("is forbidden in pure evaluation mode"), "{e}");
}

/// No marker above the entry file: its own directory is the project, so a
/// one-off expression in a scratch directory still evaluates.
#[rstest]
fn a_directory_with_no_marker_is_its_own_project(bin: Iets) {
    let d = checkout();
    let repo = d.path().join("repo");
    fs::remove_file(repo.join("iets.toml")).unwrap();
    let o = run(&bin, &repo, &["eval", "--raw", "-f", "read.nix"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), "in");
}

#[rstest]
fn the_other_purity_rules_hold_without_a_flag(bin: Iets) {
    let d = checkout();
    let repo = d.path().join("repo");

    let o = run(&bin, &repo, &["eval", "--raw", "-f", "env.nix"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), "");

    let o = run(&bin, &repo, &["eval", "-E", "builtins ? currentSystem"]);
    assert_eq!(stdout(&o), "false");
}

/// The user's file turns it off for every run; a project's file may not.
#[rstest]
fn the_pure_setting_is_the_users_alone(bin: Iets) {
    let d = checkout();
    let repo = d.path().join("repo");
    let conf = d.path().join("config/iets");
    fs::create_dir_all(&conf).unwrap();
    fs::write(conf.join("iets.toml"), "pure = false\n").unwrap();

    let o = bin
        .cmd()
        .args(["eval", "--raw", "-f", "up.nix"])
        .current_dir(&repo)
        .env("XDG_CONFIG_HOME", d.path().join("config"))
        .env("IETS_CACHE", "0")
        .output()
        .expect("run iets");
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), "out");

    fs::write(repo.join("iets.toml"), "pure = false\n").unwrap();
    let o = run(&bin, &repo, &["eval", "--raw", "-f", "read.nix"]);
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let e = stderr(&o);
    assert!(e.contains("'pure' may not be set in a project file"), "{e}");
}

/// A `narHash` locks a `path:` reference, so a pure evaluation takes it when
/// the tree matches, refuses a tree that does not, and refuses no hash at all.
#[rstest]
fn get_flake_takes_a_path_its_nar_hash_locks(bin: Iets) {
    let d = tempdir().unwrap();
    let dir = resolved(d.path());
    fs::write(dir.join("flake.nix"), "{ outputs = _: { x = 42; }; }").unwrap();
    fs::write(
        dir.join("flake.lock"),
        r#"{"nodes":{"root":{}},"root":"root","version":7}"#,
    )
    .unwrap();
    let at = internal(&dir);

    let tree = format!(r#"(builtins.fetchTree {{ type = "path"; path = "{at}"; }}).narHash"#);
    let o = run(&bin, &dir, &["eval", "--impure", "--raw", "--expr", &tree]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let hash = stdout(&o);

    let get = |query: &str| {
        let e = format!(r#"(builtins.getFlake "path:{at}{query}").x"#);
        run(&bin, &dir, &["eval", "--expr", &e])
    };
    let right = get(&format!("?narHash={hash}"));
    let wrong = get("?narHash=sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
    let unpinned = get("");

    assert_eq!(right.status.code(), Some(0), "{}", stderr(&right));
    assert_eq!(right.stdout, "42\n".as_bytes());
    assert_eq!(wrong.status.code(), Some(1), "{}", stdout(&wrong));
    let e = stderr(&wrong);
    assert!(e.contains("NAR hash mismatch"), "{e}");
    let e = stderr(&unpinned);
    assert!(e.contains("unlocked flake reference"), "{e}");

    let tree = format!(r#"builtins.fetchTree {{ type = "path"; path = "{at}"; narHash = true; }}"#);
    let o = run(&bin, &dir, &["eval", "--expr", &tree]);
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let e = stderr(&o);
    assert!(
        e.contains("input attribute 'narHash' is not a string"),
        "{e}"
    );
}

/// A UTF-8 fetch path can traverse a symlink with arbitrary target bytes.
#[cfg(unix)]
#[rstest]
#[case::project("toString ./.")]
#[case::store_copy("builtins.path { path = ./.; }")]
fn a_path_input_preserves_the_bytes_of_a_link_target(bin: Iets, #[case] root: &str) {
    let d = tempdir().unwrap();
    let dir = resolved(d.path());
    let name = OsStr::from_bytes(b"target-\xff");
    let target = dir.join(name).join("tree");
    if let Err(e) = fs::create_dir_all(&target) {
        // Some filesystems require UTF-8 names.
        assert_eq!(e.raw_os_error(), Some(libc::EILSEQ), "{e}");
        return;
    }
    let sibling = dir.join("target-\u{fffd}/tree");
    fs::create_dir_all(&sibling).unwrap();
    fs::write(target.join("value"), "target").unwrap();
    fs::write(sibling.join("value"), "sibling").unwrap();
    symlink(name, dir.join("alias")).unwrap();

    let hash = iets::store::nar::nar_hash(&target).unwrap().to_sri();
    let expr = format!(
        r#"let t = builtins.fetchTree {{ type = "path"; path = ({root}) + "/alias/tree"; narHash = "{hash}"; }};
           in builtins.readFile (t.outPath + "/value")"#
    );
    let o = run(&bin, &dir, &["eval", "--raw", "--expr", &expr]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "target");
}

const ZERO: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const FORBIDDEN: &str = "is forbidden in pure evaluation mode";

/// [`checkout`] with the links a change from a stranger could carry:
/// `out.txt` and `up` lead out of the project, `in-link.txt` and `sub-link`
/// stay in it.
#[cfg(unix)]
fn linked() -> TempDir {
    let d = checkout();
    let repo = d.path().join("repo");
    fs::create_dir(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/in.txt"), "in").unwrap();
    fs::write(repo.join("sub/one.nix"), "1").unwrap();
    fs::write(d.path().join("two.nix"), "2").unwrap();
    symlink("../outside.txt", repo.join("out.txt")).unwrap();
    symlink(d.path().join("two.nix"), repo.join("two.nix")).unwrap();
    symlink("..", repo.join("up")).unwrap();
    symlink("sub/in.txt", repo.join("in-link.txt")).unwrap();
    symlink("sub", repo.join("sub-link")).unwrap();
    d
}

/// A project is an allow list judged on the text of a path, so a link below
/// it is resolved on the text too: the kernel would follow it out
/// (docs/explanation/pure-eval-and-local-sources.md).
#[cfg(unix)]
#[rstest]
#[case::read_file("builtins.readFile ./out.txt")]
#[case::below_a_link("builtins.readFile ./up/outside.txt")]
#[case::read_dir("builtins.readDir ./up")]
#[case::file_type("builtins.readFileType ./up/outside.txt")]
#[case::hash_file(r#"builtins.hashFile "sha256" ./out.txt"#)]
#[case::find_file(r#"toString (builtins.findFile [{ path = ./.; }] "up/outside.txt")"#)]
#[case::import("import ./two.nix")]
#[case::import_below_a_link("import ./up/two.nix")]
#[case::copy_below_a_link(r#"builtins.readFile "${./up/outside.txt}""#)]
#[case::copy_below_a_link_of_a_tree(
    r#""${/. + builtins.unsafeDiscardStringContext (builtins.path { path = ./.; }) + "/up/outside.txt"}""#
)]
#[case::path(r#"builtins.readFile (builtins.path { path = ./out.txt; })"#)]
fn a_link_out_of_the_project_is_not_followed(bin: Iets, #[case] expr: &str) {
    let d = linked();
    let repo = d.path().join("repo");
    fs::write(repo.join("e.nix"), expr).unwrap();
    let o = run(&bin, &repo, &["eval", "--json", "-f", "e.nix"]);
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let e = stderr(&o);
    assert!(e.contains(FORBIDDEN), "{e}");

    let o = run(&bin, &repo, &["eval", "--json", "--impure", "-f", "e.nix"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
}

#[cfg(unix)]
#[rstest]
#[case::read_file("builtins.readFile ./in-link.txt", r#""in""#)]
#[case::below_a_link("builtins.readFile ./sub-link/in.txt", r#""in""#)]
#[case::import("import ./sub-link/one.nix", "1")]
#[case::exists_inside("builtins.pathExists ./sub-link/in.txt", "true")]
#[case::find_file(
    r#"builtins.findFile [{ path = ./.; }] "sub-link/in.txt" == ./sub/in.txt"#,
    "true"
)]
#[case::exists_outside("builtins.pathExists ./up/outside.txt", "false")]
#[case::a_link_is_copied_as_a_link(r#"builtins.readFileType "${./up}""#, r#""symlink""#)]
fn a_link_inside_the_project_is_followed(bin: Iets, #[case] expr: &str, #[case] want: &str) {
    let d = linked();
    let repo = d.path().join("repo");
    fs::write(repo.join("e.nix"), expr).unwrap();
    let o = run(&bin, &repo, &["eval", "--json", "-f", "e.nix"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), want);
}

/// A fetch from the local file system is a read: a hash says what the bytes
/// are, not where a pure evaluation may take them from. `@UP@` is the
/// directory above the project and `@REPO@` the project.
#[rstest]
#[case::fetchurl(r#"builtins.fetchurl { url = "file://@UP@/outside.txt"; sha256 = ""; }"#)]
#[case::fetchurl_of_a_missing_file(
    r#"builtins.fetchurl { url = "file://@UP@/nothing"; sha256 = ""; }"#
)]
#[case::fetch_tarball(
    r#"builtins.fetchTarball { url = "file://@UP@/outside.txt"; sha256 = "@Z@"; }"#
)]
#[case::tarball_input(
    r#"builtins.fetchTree { type = "tarball"; url = "file://@UP@/outside.txt"; narHash = "@Z@"; }"#
)]
#[case::file_input(
    r#"builtins.fetchTree { type = "file"; url = "file://@UP@/outside.txt"; narHash = "@Z@"; }"#
)]
#[case::path_input(r#"builtins.fetchTree { type = "path"; path = "@UP@"; narHash = "@Z@"; }"#)]
#[case::get_flake(r#"builtins.getFlake "path:@UP@?narHash=@Z@""#)]
#[case::fetch_git(
    r#"builtins.fetchGit { url = "file://@UP@"; rev = "0000000000000000000000000000000000000001"; }"#
)]
#[case::git_input(
    r#"builtins.fetchTree { type = "git"; url = "file://@UP@"; rev = "0000000000000000000000000000000000000001"; narHash = "@Z@"; }"#
)]
#[cfg_attr(
    unix,
    case::fetchurl_through_a_link(
        r#"builtins.fetchurl { url = "file://@REPO@/out.txt"; sha256 = ""; }"#
    )
)]
#[cfg_attr(
    unix,
    case::path_input_through_a_link(
        r#"builtins.fetchTree { type = "path"; path = "@REPO@/up"; narHash = "@Z@"; }"#
    )
)]
fn a_local_fetch_out_of_the_project_is_refused(bin: Iets, #[case] expr: &str) {
    #[cfg(unix)]
    let d = linked();
    #[cfg(not(unix))]
    let d = checkout();
    let repo = d.path().join("repo");
    let internal = |p: &Path| String::from_utf8(iets::sys::path_to_internal(p)).unwrap();
    let expr = expr
        .replace("@UP@", &internal(d.path()))
        .replace("@REPO@", &internal(&repo))
        .replace("@Z@", ZERO);
    let o = bin
        .cmd()
        .args(["eval", "--expr", &expr])
        .current_dir(&repo)
        .env("IETS_CACHE", "0")
        .env("IETS_CACHE_DIR", d.path().join("cache"))
        .output()
        .expect("run iets");
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let e = stderr(&o);
    assert!(e.contains(FORBIDDEN), "{e}");
    // neither the hash of the file nor whether it is there
    assert!(!e.contains("got"), "{e}");
    assert!(!e.contains("No such file"), "{e}");
}

/// Inside the project the same fetch is a read the evaluation may do, so it
/// goes on to the hash.
#[rstest]
fn a_local_fetch_in_the_project_reads_the_file(bin: Iets) {
    let d = checkout();
    let repo = resolved(d.path()).join("repo");
    let at = internal(&repo);
    let eval = |expr: &str| {
        bin.cmd()
            .args(["eval", "--raw", "--expr", expr])
            .current_dir(&repo)
            .env("IETS_CACHE", "0")
            .env("IETS_CACHE_DIR", d.path().join("cache"))
            .output()
            .expect("run iets")
    };
    let o = eval(&format!(
        r#"builtins.fetchurl {{ url = "file://{at}/in.txt"; sha256 = ""; }}"#
    ));
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let e = stderr(&o);
    // sha256 of "in"
    let hash = "sha256-WClnU00PkJ0Za5f55pITQnd66oe0b6Ut8WU4nbH7jM8=";
    assert!(
        e.contains("got:       sha256:1kwczfqrsf35y4nsavxlhzm7lxs22f9fdycpdccrv40g9m9nfaaq"),
        "{e}"
    );

    let o = eval(&format!(
        r#"builtins.readFile (builtins.fetchurl {{ url = "file://{at}/in.txt"; sha256 = "{hash}"; }})"#
    ));
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), "in");

    // the input store holds the file now, and the check still comes first:
    // a run with another project gets no bytes for knowing the hash
    let elsewhere = d.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let o = bin
        .cmd()
        .args(["eval", "--raw", "--expr"])
        .arg(format!(
            r#"builtins.fetchurl {{ url = "file://{at}/in.txt"; sha256 = "{hash}"; }}"#
        ))
        .current_dir(&elsewhere)
        .env("IETS_CACHE", "0")
        .env("IETS_CACHE_DIR", d.path().join("cache"))
        .output()
        .expect("run iets");
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let e = stderr(&o);
    assert!(e.contains(FORBIDDEN), "{e}");
}

/// Under a flake the root is the flake's tree, and a fetch below its
/// directory reads through that tree.
#[rstest]
fn a_local_fetch_under_a_flake_stays_in_its_tree(bin: Iets) {
    let d = tempdir().unwrap();
    let dir = resolved(d.path());
    let flake = dir.join("flake");
    fs::create_dir(&flake).unwrap();
    fs::write(dir.join("outside.txt"), "out").unwrap();
    fs::write(flake.join("in.txt"), "in").unwrap();
    let at = internal(&dir);
    let hash = "sha256-WClnU00PkJ0Za5f55pITQnd66oe0b6Ut8WU4nbH7jM8=";
    fs::write(
        flake.join("flake.nix"),
        format!(
            r#"{{ outputs = _: {{
  inside = builtins.readFile (builtins.fetchurl {{ url = "file://{at}/flake/in.txt"; sha256 = "{hash}"; }});
  outside = builtins.fetchurl {{ url = "file://{at}/outside.txt"; sha256 = ""; }};
  tree = builtins.fetchTree {{ type = "path"; path = "{at}"; narHash = "{ZERO}"; }};
}}; }}"#
        ),
    )
    .unwrap();
    let eval = |attr: &str| {
        bin.cmd()
            .args(["eval", "--raw", &format!(".#{attr}")])
            .current_dir(&flake)
            .env("IETS_CACHE", "0")
            .env("IETS_CACHE_DIR", d.path().join("cache"))
            .output()
            .expect("run iets")
    };
    let o = eval("inside");
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), "in");
    for attr in ["outside", "tree"] {
        let o = eval(attr);
        assert_eq!(o.status.code(), Some(1), "{attr}: {}", stdout(&o));
        let e = stderr(&o);
        assert!(e.contains(FORBIDDEN), "{attr}: {e}");
        assert!(!e.contains("got"), "{attr}: {e}");
    }
}

/// A store of its own in `dir/store`, a project in `dir/repo`, and a file
/// `dir/secret` outside both.
#[cfg(unix)]
struct Scratch {
    bin: Iets,
    dir: PathBuf,
    _tmp: TempDir,
}

#[cfg(unix)]
#[fixture]
fn scratch(bin: Iets) -> Scratch {
    let tmp = tempdir().unwrap();
    let dir = resolved(tmp.path());
    fs::create_dir(dir.join("store")).unwrap();
    fs::create_dir(dir.join("repo")).unwrap();
    fs::write(dir.join("secret"), "secret").unwrap();
    Scratch {
        bin,
        dir,
        _tmp: tmp,
    }
}

#[cfg(unix)]
impl Scratch {
    fn eval(&self, args: &[&str], expr: &str) -> Output {
        self.bin
            .cmd()
            .args(["eval", "--raw"])
            .args(args)
            .args(["--expr", expr])
            .current_dir(self.dir.join("repo"))
            .env("IETS_CACHE", "0")
            .env("NIX_STORE_DIR", self.dir.join("store"))
            .output()
            .expect("run iets")
    }

    /// A tree with a file `f` and a link `out` to the secret.
    fn tree(&self, at: &Path) {
        fs::create_dir(at).unwrap();
        fs::write(at.join("f"), "in").unwrap();
        symlink(self.dir.join("secret"), at.join("out")).unwrap();
    }

    /// The NAR hash of the tree at `at` and its store path under `name`.
    fn address(&self, at: &Path, name: &str) -> (String, String) {
        let e = format!(
            r#"(builtins.fetchTree {{ type = "path"; path = "{0}"; }}).narHash + " " + builtins.path {{ path = "{0}"; name = "{name}"; }}"#,
            at.display()
        );
        let o = self.eval(&["--impure"], &e);
        assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
        let out = stdout(&o);
        let (hash, path) = out.split_once(' ').unwrap();
        (hash.to_owned(), path.to_owned())
    }
}

#[cfg(unix)]
fn fetch_tree(path: &str, hash: &str) -> String {
    format!(r#"(builtins.fetchTree {{ type = "path"; path = "{path}"; narHash = "{hash}"; }})"#)
}

/// A pure evaluation may fetch a store path whose name matches its `narHash`.
#[cfg(unix)]
#[rstest]
fn a_store_path_matching_its_nar_hash_is_fetched(#[from(scratch)] s: Scratch) {
    let src = s.dir.join("src");
    s.tree(&src);
    let (hash, path) = s.address(&src, "source");
    let (_, patched) = s.address(&src, "patched");
    s.tree(Path::new(&path));
    s.tree(Path::new(&patched));

    let read = |path: &str, hash: &str, file: &str| {
        let tree = fetch_tree(path, hash);
        s.eval(
            &[],
            &format!(r#"builtins.readFile ({tree}.outPath + "/{file}")"#),
        )
    };
    let o = read(&path, &hash, "f");
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    assert_eq!(stdout(&o), "in");

    // a wrong hash, a name `fetchTree` does not give its result, and a link
    // out of the tree
    for (path, hash, file) in [
        (&path, ZERO, "f"),
        (&patched, &hash[..], "f"),
        (&path, &hash[..], "out"),
    ] {
        let o = read(path, hash, file);
        assert_eq!(o.status.code(), Some(1), "{path} {file}: {}", stdout(&o));
        let e = stderr(&o);
        assert!(e.contains(FORBIDDEN), "{path} {file}: {e}");
        assert!(!e.contains("got"), "{path} {file}: {e}");
    }

    // a missing path is reported as missing, not as forbidden
    fs::remove_dir_all(&path).unwrap();
    let o = read(&path, &hash, "f");
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let e = stderr(&o);
    assert!(!e.contains(FORBIDDEN), "{e}");
    assert!(e.contains("No such file or directory"), "{e}");
}

/// `lastModified` of a store path is 0 as in Nix, whether the tree is on disk
/// or one this evaluation holds.
#[cfg(unix)]
#[rstest]
fn a_fetched_store_path_has_no_last_modified(#[from(scratch)] s: Scratch) {
    let sub = s.dir.join("repo/sub");
    s.tree(&sub);
    let (hash, path) = s.address(&sub, "source");
    let held = fetch_tree(sub.to_str().unwrap(), &hash);
    let through_held = format!(
        "let t = {held}; in toString {}.lastModified",
        fetch_tree("${t.outPath}", &hash)
    );
    let o = s.eval(&[], &through_held);
    assert_eq!(stdout(&o), "0", "{}", stderr(&o));
    s.tree(Path::new(&path));
    let on_disk = format!("toString {}.lastModified", fetch_tree(&path, &hash));
    for e in [&through_held, &on_disk] {
        let o = s.eval(&[], e);
        assert_eq!(stdout(&o), "0", "{}", stderr(&o));
    }
}

/// A store path found on disk is read as the store holds it, so a link in it
/// that leaves what the evaluation may read is refused.
#[cfg(unix)]
#[rstest]
fn a_link_out_of_a_store_path_on_disk_is_forbidden(#[from(scratch)] s: Scratch) {
    let sub = s.dir.join("repo/sub");
    s.tree(&sub);
    let (hash, path) = s.address(&sub, "source");
    s.tree(Path::new(&path));
    let e = format!(
        r#"builtins.readFile (builtins.path {{ path = ./sub; name = "source"; sha256 = "{hash}"; }} + "/out")"#
    );
    let o = s.eval(&[], &e);
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    let e = stderr(&o);
    assert!(e.contains(FORBIDDEN), "{e}");
}

#[cfg(unix)]
#[rstest]
#[case::read_file(
    "builtins.fromJSON (builtins.readFile ./sub/value)",
    "sub/value",
    false
)]
#[case::ancestor("builtins.fromJSON (builtins.readFile ./sub/value)", "sub", false)]
#[case::import("import ./sub/value", "sub/value", false)]
#[case::import_ancestor("import ./sub/value", "sub", false)]
#[case::read_dir("builtins.readDir ./sub ? value", "sub", false)]
#[case::path_exists("builtins.pathExists ./sub/value", "sub", true)]
#[case::find_file(
    r#"(toString (builtins.findFile [{ prefix = "p"; path = ./sub; }] "p/value")) != """#,
    "sub",
    false
)]
fn a_cached_pure_read_still_checks_confinement(
    bin: Iets,
    #[case] expr: &str,
    #[case] component: &str,
    #[case] exists: bool,
) {
    let d = tempdir().unwrap();
    let root = resolved(d.path());
    let repo = root.join("project");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/value"), "true").unwrap();
    fs::write(repo.join("query.nix"), expr).unwrap();
    let eval = |extra: &[&str]| {
        bin.cmd()
            .current_dir(&repo)
            .args(["eval", "--workers", "1", "--json", "query.nix"])
            .args(extra)
            .env("IETS_CACHE_DIR", root.join("cache"))
            .output()
            .unwrap()
    };
    let inside = || {
        let first = eval(&[]);
        assert!(first.status.success(), "{}", stderr(&first));
        assert_eq!(stdout(&first), "true");
        let warm = eval(&["--timings"]);
        assert_eq!(warm.stdout, first.stdout);
        assert!(stderr(&warm).contains("cache: hit"), "{}", stderr(&warm));
    };
    let outside = || {
        let managed = eval(&[]);
        let native = eval(&["--no-cache"]);
        assert_eq!(managed.status, native.status);
        assert_eq!(managed.stdout, native.stdout);
        let err = stderr(&managed);
        let native_err = stderr(&native);
        let notice = err
            .strip_prefix(&native_err)
            .unwrap_or_else(|| panic!("{err}"));
        if !notice.is_empty() {
            assert!(notice.starts_with("re-evaluating: "), "{notice}");
            assert_eq!(notice.lines().count(), 1);
        }
        if exists {
            assert!(managed.status.success(), "{}", stderr(&managed));
            assert_eq!(stdout(&managed), "false");
        } else {
            assert_eq!(managed.status.code(), Some(1));
            assert!(stderr(&managed).contains(FORBIDDEN), "{}", stderr(&managed));
        }
    };
    inside();
    let source = repo.join(component);
    let external = root.join("outside");
    fs::rename(&source, &external).unwrap();
    symlink(&external, &source).unwrap();
    outside();
    // The resolver must read the complete symlink target.
    let permitted = repo.join("inside".repeat(42));
    fs::remove_file(&source).unwrap();
    fs::rename(&external, &permitted).unwrap();
    symlink(&permitted, &source).unwrap();
    inside();
    // Both routes have the same canonical target. The second names a link
    // outside the allow list before getting back to that target.
    symlink(&permitted, &external).unwrap();
    fs::remove_file(&source).unwrap();
    symlink(&external, &source).unwrap();
    assert_eq!(resolved(&source), permitted);
    outside();
}

#[cfg(unix)]
#[rstest]
fn a_pure_cache_hit_follows_only_the_components_its_reader_followed(bin: Iets) {
    let d = checkout();
    let repo = resolved(d.path()).join("repo");
    fs::create_dir(repo.join("dir")).unwrap();
    symlink("dir", repo.join("alias")).unwrap();
    symlink("missing", repo.join("dir/end")).unwrap();
    let eval = || {
        bin.cmd()
            .current_dir(&repo)
            .args([
                "eval",
                "--workers",
                "1",
                "--json",
                "--timings",
                "-E",
                r#"[ (builtins.pathExists ./alias/end) (builtins.readFileType ./alias/end)
                     (builtins.readFile (builtins.toFile "virtual" "ok")) ]"#,
            ])
            .output()
            .unwrap()
    };
    let first = eval();
    assert!(first.status.success(), "{}", stderr(&first));
    assert_eq!(stdout(&first), r#"[true,"symlink","ok"]"#);
    fs::remove_file(repo.join("dir/end")).unwrap();
    symlink("../../outside.txt", repo.join("dir/end")).unwrap();
    let warm = eval();
    assert_eq!(first.stdout, warm.stdout);
    assert!(stderr(&warm).contains("cache: hit"), "{}", stderr(&warm));
}
