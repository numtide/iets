//! git follows links, `gitdir:` files, alternates and includes by itself, so
//! a confined evaluation opens no repository that the tree supplies
//! (docs/explanation/pure-eval-and-local-sources.md).
#![cfg(unix)]

use iets_e2e::{e2e, hermetic};

use e2e::git;
use hermetic::{Iets, bin, stderr, stdout};
use rstest::rstest;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Output;
use tempfile::{TempDir, tempdir};

const LOCK: &str = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;
const SECRET: &str = "the secret";

/// `outside`, a repository with a secret, beside `project`, whose marker is
/// an `iets.toml`.
struct Work {
    dir: TempDir,
    rev: String,
}

fn write(p: &Path, text: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

/// Commits all of `dir`, which becomes a repository.
fn commit(dir: &Path) -> String {
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", "c"]);
    stdout(&git(dir, &["rev-parse", "HEAD"]))
}

fn flake(dir: &Path, outputs: &str) {
    write(
        &dir.join("flake.nix"),
        &format!("{{ outputs = {{ self }}: {{ {outputs} }}; }}"),
    );
    write(&dir.join("flake.lock"), LOCK);
}

impl Work {
    fn new() -> Work {
        let dir = tempdir().unwrap();
        let mut w = Work {
            dir,
            rev: String::new(),
        };
        write(&w.at("project/iets.toml"), "");
        write(&w.at("outside/secret"), SECRET);
        flake(&w.at("outside"), "v = builtins.readFile ./secret;");
        w.rev = commit(&w.at("outside"));
        w
    }

    /// With the links resolved: an allowed root and a URL are text.
    fn at(&self, rel: &str) -> PathBuf {
        fs::canonicalize(self.dir.path()).unwrap().join(rel)
    }

    fn link(&self, target: &str, at: &str) {
        fs::create_dir_all(self.at(at).parent().unwrap()).unwrap();
        symlink(self.at(target), self.at(at)).unwrap();
    }

    fn text(&self, template: &str) -> String {
        template
            .replace("@D@", self.at("").to_str().unwrap().trim_end_matches('/'))
            .replace("@REV@", &self.rev)
    }

    /// `iets eval ARGS` in the directory `cwd`.
    fn eval(&self, iets: &Iets, cwd: &str, args: &[&str]) -> Output {
        (iets.cmd())
            .args(["eval", "--no-cache", "--raw"])
            .args(args.iter().map(|a| self.text(a)))
            .env("GIT_CONFIG_GLOBAL", self.at("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("IETS_CACHE_DIR", self.at("cache"))
            .current_dir(self.at(cwd))
            .output()
            .unwrap()
    }

    /// The hash of the tree of `outside`.
    fn nar_hash(&self, iets: &Iets) -> String {
        let tree = r#"(builtins.fetchTree { type = "git"; url = "file://@D@/outside"; rev = "@REV@"; }).narHash"#;
        let o = self.eval(iets, "project", &["--impure", "-E", tree]);
        assert!(o.status.success(), "{}", stderr(&o));
        // a cache that holds the tree would answer in place of git; a lazy
        // local commit read may not have created the cache directory at all
        if self.at("cache").exists() {
            fs::remove_dir_all(self.at("cache")).unwrap();
        }
        stdout(&o)
    }

    /// A bare repository at `project/r` with the refs and objects of
    /// `outside`, given by `how`.
    fn repository(&self, how: &str) {
        let r = |p: &str| format!("project/r/{p}");
        let config = |p: &str| {
            write(&self.at(&format!("{p}/HEAD")), "ref: refs/heads/main\n");
            write(&self.at(&format!("{p}/config")), "[core]\nbare = true\n");
        };
        let refs = |p: &str| write(&self.at(&format!("{p}/refs/heads/main")), &self.rev);
        match how {
            "links" => {
                config("project/r");
                self.link("outside/.git/refs", &r("refs"));
                self.link("outside/.git/objects", &r("objects"));
            }
            "a link for each prefix" => {
                config("project/r");
                refs("project/r");
                for name in e2e::ls(&self.at("outside/.git/objects")) {
                    let from = format!("outside/.git/objects/{name}");
                    self.link(&from, &r(&format!("objects/{name}")));
                }
            }
            "alternates" => {
                config("project/r");
                refs("project/r");
                let objects = self.at("outside/.git/objects").display().to_string();
                write(&self.at(&r("objects/info/alternates")), &objects);
            }
            "commondir" => {
                let common = self.at("outside/.git").display().to_string();
                write(&self.at(&r("HEAD")), "ref: refs/heads/main\n");
                write(&self.at(&r("commondir")), &common);
            }
            "gitdir" => {
                let text = format!("gitdir: {}\n", self.at("outside/.git").display());
                write(&self.at(&r(".git")), &text);
            }
            "a linked .git" => self.link("outside/.git", &r(".git")),
            "a suffix" => self.link("outside", "project/r.git"),
            _ => unreachable!(),
        }
    }
}

const FETCH_GIT: &str = r#"builtins.readFile "${builtins.fetchGit { url = "file://@D@/project/r"; ref = "main"; rev = "@REV@"; }}/secret""#;
const FETCH_TREE: &str = r#"builtins.readFile "${builtins.fetchTree { type = "git"; url = "file://@D@/project/r"; rev = "@REV@"; }}/secret""#;
const GET_FLAKE: &str = r#"(builtins.getFlake "git+file://@D@/project/r?rev=@REV@").v"#;
const RESTRICTED: [&str; 6] = [
    "--impure",
    "--option",
    "restrict-eval",
    "true",
    "-I",
    "@D@/project",
];

#[rstest]
#[case::links("links")]
#[case::deep_links("a link for each prefix")]
#[case::alternates("alternates")]
#[case::commondir("commondir")]
#[case::gitdir("gitdir")]
#[case::dot_git("a linked .git")]
#[case::suffix("a suffix")]
fn a_repository_of_the_tree_is_not_opened(
    bin: Iets,
    #[case] how: &str,
    #[values(FETCH_GIT, FETCH_TREE, GET_FLAKE)] expr: &str,
) {
    let w = Work::new();
    w.repository(how);
    // no repository is at the path that getFlake gets
    if (how, expr) != ("a suffix", GET_FLAKE) {
        let o = w.eval(&bin, "project", &["--impure", "-E", expr]);
        assert_eq!(stdout(&o), SECRET, "the case is wrong: {}", stderr(&o));
    }
    let named = [&RESTRICTED[..5], &["@D@/project/r"]].concat();
    for confined in [&["--pure-eval"][..], &RESTRICTED, &named] {
        let o = w.eval(&bin, "project", &[confined, &["-E", expr]].concat());
        assert!(!o.status.success(), "{}", stdout(&o));
        assert!(stderr(&o).contains("is forbidden in"), "{}", stderr(&o));
    }
}

/// A commit can hold a bare repository, and so can the project folder that
/// its source archive makes.
#[rstest]
fn a_project_that_is_a_bare_repository_is_not_opened(
    bin: Iets,
    #[values(FETCH_GIT, FETCH_TREE, GET_FLAKE)] expr: &str,
) {
    let w = Work::new();
    w.repository("links");
    fs::rename(w.at("project/iets.toml"), w.at("project/r/iets.toml")).unwrap();
    let o = w.eval(&bin, "project/r", &["--impure", "-E", expr]);
    assert_eq!(stdout(&o), SECRET, "the case is wrong: {}", stderr(&o));
    let o = w.eval(&bin, "project/r", &["-E", expr]);
    assert!(stderr(&o).contains("is forbidden in"), "{}", stderr(&o));
}

#[rstest]
#[case::relative("../outside")]
#[case::relative_file("file:../outside")]
#[case::relative_git("git+file:../outside")]
fn a_relative_url_is_checked(bin: Iets, #[case] url: &str) {
    let w = Work::new();
    let expr = format!(
        r#"builtins.readFile "${{builtins.fetchGit {{ url = "{url}"; rev = "@REV@"; }}}}/secret""#
    );
    for confined in [&["--pure-eval"][..], &RESTRICTED] {
        let o = w.eval(&bin, "project", &[confined, &["-E", &expr]].concat());
        assert!(stderr(&o).contains("is forbidden in"), "{}", stderr(&o));
    }
}

/// `fetchTree` gives the URL to git as it is when it has a `narHash`.
#[rstest]
fn a_relative_url_with_a_hash_is_not_opened(bin: Iets) {
    let w = Work::new();
    // git starts in the clone
    let url = format!("{}{}", "../".repeat(30), w.text("@D@/outside"));
    let expr = HASHED
        .replace("file://@D@/outside", &url)
        .replace("@HASH@", &w.nar_hash(&bin));
    let o = w.eval(&bin, "project", &["--impure", "-E", &expr]);
    assert_eq!(stdout(&o), SECRET, "the case is wrong: {}", stderr(&o));
    fs::remove_dir_all(w.at("cache")).unwrap();
    for confined in [&["--pure-eval"][..], &RESTRICTED] {
        let o = w.eval(&bin, "project", &[confined, &["-E", &expr]].concat());
        assert!(!o.status.success(), "{}", stdout(&o));
    }
}

/// The user chose the mirror, but not what is beside it.
#[rstest]
#[case::a_repository("r", true)]
#[case::dots("../outside", false)]
#[case::escaped_dots("%2e%2E/outside", false)]
fn a_mirror_of_the_user_is_opened(
    bin: Iets,
    #[case] name: &str,
    #[case] permitted: bool,
    #[values("file://", "")] scheme: &str,
) {
    let w = Work::new();
    let hash = w.nar_hash(&bin);
    let mirror = w.text("@D@/mirror/r");
    git(&w.at("outside"), &["clone", "-q", "--bare", ".", &mirror]);
    let config = format!("[url \"{scheme}@D@/mirror/\"]\ninsteadOf = https://git.invalid/\n");
    write(&w.at("gitconfig"), &w.text(&config));
    let url = format!("https://git.invalid/{name}");
    let uris = [&RESTRICTED[..], &["--option", "allowed-uris", "git+https:"]].concat();
    for expr in [FETCH_GIT, HASHED] {
        let expr = expr
            .replace("file://@D@/project/r", &url)
            .replace("file://@D@/outside", &url)
            .replace("@HASH@", &hash);
        for confined in [&["--pure-eval"][..], &uris] {
            let o = w.eval(&bin, "project", &[confined, &["-E", &expr]].concat());
            assert_eq!(o.status.success(), permitted, "{url}: {}", stderr(&o));
            assert_eq!(stdout(&o) == SECRET, permitted, "{url}");
        }
    }
}

#[rstest]
fn an_input_in_the_tree_of_a_flake_is_not_opened(bin: Iets) {
    let w = Work::new();
    w.repository("gitdir");
    let input = format!(
        r#"{{"type":"git","url":"file://@D@/project/r","rev":"@REV@","narHash":"{}","revCount":1,"lastModified":1}}"#,
        w.nar_hash(&bin)
    );
    write(
        &w.at("project/flake.nix"),
        &w.text(r#"{ inputs.r.url = "git+file://@D@/project/r"; outputs = { self, r }: { inherit (r) v; }; }"#),
    );
    let lock = r#"{"nodes":{"r":{"locked":@I@,"original":{"type":"git","url":"file://@D@/project/r"}},"root":{"inputs":{"r":"r"}}},"root":"root","version":7}"#;
    write(
        &w.at("project/flake.lock"),
        &w.text(&lock.replace("@I@", &input)),
    );
    let o = w.eval(&bin, "project", &["--impure", ".#v"]);
    assert_eq!(stdout(&o), SECRET, "the case is wrong: {}", stderr(&o));
    let o = w.eval(&bin, "project", &[".#v"]);
    assert!(stderr(&o).contains("is forbidden in"), "{}", stderr(&o));
}

/// git goes on to the directory above when a `.git` is not a repository.
#[rstest]
#[case::plain("outside/sub")]
#[case::a_colon_above("outside/a:b/sub")]
fn git_does_not_search_above_the_project(bin: Iets, #[case] project: &str) {
    let w = Work::new();
    let expr = r#"builtins.readFile "${builtins.fetchGit { url = "file://@D@/P"; rev = "@REV@"; }}/secret""#;
    fs::create_dir_all(w.at(project).join(".git")).unwrap();
    write(&w.at(project).join("iets.toml"), "");
    let o = w.eval(&bin, project, &["-E", &expr.replace('P', project)]);
    assert!(!o.status.success(), "{}", stdout(&o));
    flake(&w.at(project), "v = self.rev or self.dirtyRev;");
    let o = w.eval(&bin, project, &[".#v"]);
    assert!(!o.status.success(), "{}", stdout(&o));
}

/// The user made these, so what their `.git` names is a part of them.
#[rstest]
#[case::plain(&[])]
#[case::linked_worktree(&["worktree", "add", "-q", "@D@/own"])]
#[case::shared(&["clone", "-q", "--shared", "@D@/main", "@D@/own"])]
#[case::reference(&["clone", "-q", "--reference", "@D@/main", "file://@D@/main", "@D@/own"])]
#[case::separate(&["clone", "-q", "--separate-git-dir", "@D@/own.git", "@D@/main", "@D@/own"])]
#[case::a_colon_above(&["clone", "-q", "@D@/main", "@D@/a:b/own"])]
#[case::linked_with_a_colon_above(&["worktree", "add", "-q", "@D@/a:b/own"])]
fn the_repository_of_the_root_is_opened(bin: Iets, #[case] make: &[&str]) {
    let w = Work::new();
    write(&w.at("main/f"), "mine");
    write(&w.at("main/sub/e.nix"), "1");
    let rev = commit(&w.at("main"));
    let own = make.last().map_or("main", |p| &p["@D@/".len()..]);
    if !make.is_empty() {
        let args: Vec<String> = make.iter().map(|a| w.text(a)).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        git(&w.at("main"), &args);
    }
    let read = |call: &str| {
        format!(r#"builtins.readFile "${{{call} url = "file://@D@/{own}"; rev = "{rev}"; }}}}/f""#)
    };
    let (fetch, tree) = (
        read("builtins.fetchGit {"),
        read(r#"builtins.fetchTree { type = "git";"#),
    );
    for expr in [&fetch, &tree] {
        for cwd in [own.to_string(), format!("{own}/sub")] {
            let o = w.eval(&bin, &cwd, &["-E", expr]);
            assert_eq!(stdout(&o), "mine", "{}", stderr(&o));
        }
    }
    let get = format!(r#"(builtins.getFlake "git+file://@D@/{own}?rev=@NEXT@").w"#);
    let outputs = |get: &str| w.text(&format!("w = \"w\"; v = {fetch}; t = {tree}; g = {get};"));
    flake(&w.at(own), &outputs("null"));
    let next = commit(&w.at(own));
    flake(&w.at(own), &outputs(&get.replace("@NEXT@", &next)));
    for (attr, want) in [(".#v", "mine"), (".#t", "mine"), (".#g", "w")] {
        let o = w.eval(&bin, own, &[attr]);
        assert_eq!(stdout(&o), want, "{attr}: {}", stderr(&o));
    }
}

/// The commit of the root has the store path of the root tree.
#[rstest]
#[case::the_working_tree(".")]
#[case::a_revision("git+file://@D@/own?rev=@OWN@")]
fn the_repository_of_the_root_is_opened_again(bin: Iets, #[case] root: &str) {
    let w = Work::new();
    write(&w.at("own/f"), "mine");
    let read = |more: &str| {
        format!(
            r#"builtins.readFile "${{builtins.fetchGit {{ url = "file://@D@/own"; rev = self.rev; {more} }}}}/f""#
        )
    };
    let v = format!("v = {} + {};", read(""), read("shallow = true;"));
    flake(&w.at("own"), &w.text(&v));
    let own = commit(&w.at("own"));
    let o = w.eval(
        &bin,
        "own",
        &[&format!("{}#v", root.replace("@OWN@", &own))],
    );
    assert_eq!(stdout(&o), "minemine", "{}", stderr(&o));
}

const WITH_SUBMODULES: &str = ".?submodules=1#v";

/// `main`, a flake that reads `s/f`, with the repository `leaf` at `s`.
fn with_submodule(w: &Work) {
    write(&w.at("leaf/f"), "leaf");
    commit(&w.at("leaf"));
    flake(&w.at("main"), "v = builtins.readFile ./s/f;");
    commit(&w.at("main"));
}

#[rstest]
fn a_submodule_of_the_root_is_read(bin: Iets) {
    let w = Work::new();
    with_submodule(&w);
    let leaf = w.text("@D@/leaf");
    let main = w.at("main");
    let file = ["-c", "protocol.file.allow=always"];
    git(
        &main,
        &[&file[..], &["submodule", "add", "-q", &leaf, "s"]].concat(),
    );
    commit(&main);
    let own = w.text("@D@/own");
    git(&main, &["worktree", "add", "-q", &own]);
    let init = ["submodule", "update", "-q", "--init"];
    git(&w.at("own"), &[&file[..], &init].concat());
    for root in ["main", "own"] {
        let o = w.eval(&bin, root, &[WITH_SUBMODULES]);
        assert_eq!(stdout(&o), "leaf", "{root}: {}", stderr(&o));
    }
}

/// `git add` takes a directory with a `.git` file as a submodule and puts the
/// file in no commit, but an archive holds it.
#[rstest]
fn a_submodule_with_another_git_directory_is_not_opened(bin: Iets) {
    let w = Work::new();
    with_submodule(&w);
    let main = w.at("main");
    write(&main.join("s/f"), "leaf");
    write(&main.join("s/.git"), &w.text("gitdir: @D@/leaf/.git\n"));
    let modules = "[submodule \"s\"]\npath = s\nurl = ../leaf\n";
    write(&main.join(".gitmodules"), modules);
    commit(&main);
    let o = w.eval(&bin, "main", &["--impure", WITH_SUBMODULES]);
    assert_eq!(stdout(&o), "leaf", "the case is wrong: {}", stderr(&o));
    let o = w.eval(&bin, "main", &[WITH_SUBMODULES]);
    assert!(
        stderr(&o).contains("is not in the one of"),
        "{}",
        stderr(&o)
    );

    fs::remove_file(main.join("s/.git")).unwrap();
    fs::rename(w.at("leaf/.git"), main.join("s/.git")).unwrap();
    let o = w.eval(&bin, "main", &[WITH_SUBMODULES]);
    assert!(stderr(&o).contains("absorbgitdirs"), "{}", stderr(&o));
    git(&main, &["submodule", "absorbgitdirs"]);
    let o = w.eval(&bin, "main", &[WITH_SUBMODULES]);
    assert_eq!(stdout(&o), "leaf", "{}", stderr(&o));

    fs::rename(main.join(".gitmodules"), w.at("modules")).unwrap();
    w.link("modules", "main/.gitmodules");
    let o = w.eval(&bin, "main", &[WITH_SUBMODULES]);
    assert!(stderr(&o).contains("is a symlink"), "{}", stderr(&o));
}

/// `git submodule` made `s`, but not what the tree has below it.
#[rstest]
fn a_submodule_of_a_submodule_is_not_opened(bin: Iets) {
    let w = Work::new();
    with_submodule(&w);
    let (main, sub) = (w.at("main"), w.at("main/s"));
    let leaf = w.text("@D@/leaf");
    let add = [
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "-q",
        &leaf,
        "s",
    ];
    git(&main, &add);
    write(&sub.join("e/secret"), SECRET);
    write(&sub.join("e/.git"), &w.text("gitdir: @D@/outside/.git\n"));
    write(
        &sub.join(".gitmodules"),
        "[submodule \"e\"]\npath = e\nurl = ./e\n",
    );
    for repo in [&sub, &main] {
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", "c"]);
    }
    let o = w.eval(&bin, "main", &["--impure", WITH_SUBMODULES]);
    assert_eq!(stdout(&o), "leaf", "the case is wrong: {}", stderr(&o));
    let o = w.eval(&bin, "main", &[WITH_SUBMODULES]);
    assert!(
        stderr(&o).contains("is not in the one of"),
        "{}",
        stderr(&o)
    );
}

/// `git status` opens the repository of each submodule, also with
/// `--ignore-submodules=all`.
#[rstest]
fn a_submodule_that_is_not_asked_for_is_not_opened(
    bin: Iets,
    #[values(None, Some("GIT_LITERAL_PATHSPECS"), Some("GIT_ICASE_PATHSPECS"))] env: Option<&str>,
) {
    let w = Work::new();
    with_submodule(&w);
    let main = w.at("main");
    write(&main.join("*/f"), "x");
    write(&main.join("*/.git"), &w.text("gitdir: @D@/leaf/.git\n"));
    flake(&main, r#"v = self.dirtyRev or "clean";"#);
    commit(&main);
    let eval = || {
        let mut c = bin.cmd();
        c.args(["eval", "--raw", ".#v"]).current_dir(&main);
        c.envs(env.map(|k| (k, "1"))).output().unwrap()
    };
    fs::write(w.at("leaf/.git/config"), "[broken").unwrap();
    for _ in ["evaluated", "cached"] {
        let o = eval();
        assert_eq!((&*stdout(&o), &*stderr(&o)), ("clean", ""));
    }
    write(&main.join("flake.lock"), &format!("{LOCK}\n"));
    let o = eval();
    assert!(stdout(&o).ends_with("-dirty"), "{}", stderr(&o));
}

#[rstest]
#[case::a_directory("s/f")]
#[case::a_file("s")]
fn a_submodule_in_place_of_a_file_is_a_change(bin: Iets, #[case] was: &str) {
    let w = Work::new();
    with_submodule(&w);
    let main = w.at("main");
    flake(&main, r#"v = self.dirtyRev or "clean";"#);
    write(&main.join(was), "x");
    let rev = commit(&main);
    let eval = || {
        let mut c = bin.cmd();
        c.args(["eval", "--raw", ".#v"]).current_dir(&main);
        c.output().unwrap()
    };
    git(&main, &["rm", "-rq", "s"]);
    git(&main, &["clone", "-q", &w.text("@D@/leaf"), "s"]);
    git(&main, &["add", "s"]);
    let dirty = format!("{rev}-dirty");
    let o = eval();
    assert_eq!(stdout(&o), dirty, "{}", stderr(&o));
    let o = eval();
    assert_eq!((stdout(&o), stderr(&o)), (dirty, String::new()));

    commit(&main);
    let o = eval();
    assert_eq!(stdout(&o), "clean", "{}", stderr(&o));
}

#[rstest]
fn the_modules_of_a_commit_include_no_file(bin: Iets) {
    let w = Work::new();
    write(&w.at("leaf/f"), "leaf");
    commit(&w.at("leaf"));
    let modules = "[submodule \"s\"]\npath = s\nurl = file://@D@/leaf\n";
    write(&w.at("modules"), &w.text(modules));
    let main = w.at("main");
    let include = w.text("[include]\npath = @D@/modules\n");
    write(&main.join(".gitmodules"), &include);
    fs::create_dir_all(&main).unwrap();
    git(
        &w.at("leaf"),
        &["worktree", "add", "-q", &w.text("@D@/main/s")],
    );
    let rev = commit(&main);
    let expr = format!(
        r#"toString (builtins.attrNames (builtins.readDir "${{builtins.fetchGit {{ url = "file://@D@/main"; rev = "{rev}"; submodules = true; }}}}/s"))"#
    );
    let o = w.eval(&bin, "main", &["--impure", "-E", &expr]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o), "");
}

const HASHED: &str = r#"builtins.readFile "${builtins.fetchTree { type = "git"; url = "file://@D@/outside"; rev = "@REV@"; narHash = "@HASH@"; }}/secret""#;

#[rstest]
#[case::fetch_git("git+file://@D@", &FETCH_GIT.replace("project/r", "outside"), true)]
#[case::fetch_tree("git+file://@D@", &FETCH_TREE.replace("project/r", "outside"), true)]
#[case::fetch_tree_with_a_hash("git+file://@D@", HASHED, true)]
#[case::get_flake("git+file://@D@", &GET_FLAKE.replace("project/r", "outside"), true)]
#[case::scheme("git+file:", &FETCH_GIT.replace("project/r", "outside"), true)]
#[case::dots("git+file://@D@/project", &FETCH_GIT.replace("/r", "/../outside"), false)]
#[case::escaped_dots("git+file://@D@/project", &FETCH_GIT.replace("/r", "/%2e%2e/outside"), false)]
fn allowed_uris_permits_a_local_repository(
    bin: Iets,
    #[case] uris: &str,
    #[case] expr: &str,
    #[case] permitted: bool,
) {
    let w = Work::new();
    let expr = &expr.replace("@HASH@", &w.nar_hash(&bin));
    let args = [
        &RESTRICTED,
        &["--option", "allowed-uris", uris, "-E", expr][..],
    ]
    .concat();
    let o = w.eval(&bin, "project", &args);
    if permitted {
        assert_eq!(stdout(&o), SECRET, "{}", stderr(&o));
    } else {
        assert!(stderr(&o).contains("is forbidden in"), "{}", stderr(&o));
    }
}
