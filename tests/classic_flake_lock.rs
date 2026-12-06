//! `nix flake lock` and `nix flake update` under iets write the `flake.lock`
//! that Nix writes, byte for byte, and an evaluation without a lock gives
//! what Nix gives.
#![cfg(unix)]

mod e2e;
mod hermetic;

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use e2e::classic::Farm;
use e2e::{Checks, Store, git, git_commit, ok, stderr, stdout};

fn write(p: &Path, text: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

/// A git flake at `dir` with one commit.
fn repo(dir: &Path, flake: &str) {
    write(&dir.join("flake.nix"), flake);
    git(dir, &["init", "-q"]);
    git(dir, &["add", "-A"]);
    git_commit(dir, "first", "2024-01-02T03:04:05Z");
}

struct T<'a> {
    farm: Farm<'a>,
    c: Checks,
    top: String,
    /// iets may hand the command to Nix.
    fallback: bool,
}

impl<'a> T<'a> {
    fn new(s: &'a Store, top: &str) -> T<'a> {
        T {
            farm: Farm::new(s),
            c: Checks::default(),
            top: top.to_string(),
            fallback: false,
        }
    }

    fn lock_path(&self) -> String {
        format!("{}/flake.lock", self.top)
    }

    fn run(&self, ours: bool, args: &[&str]) -> Output {
        let mut c = match ours {
            true => self.farm.ours("nix"),
            false => self.farm.real("nix"),
        };
        if !self.fallback {
            c.env("IETS_NIX_FALLBACK", "never");
        }
        c.args(args).current_dir(&self.top).output().unwrap()
    }

    /// iets refuses `args` and leaves no lock behind: with the fallback,
    /// Nix does the work.
    fn refused(&mut self, label: &str, args: &[&str]) {
        let _ = fs::remove_file(self.lock_path());
        let o = self.run(true, args);
        self.c.check(
            label,
            !o.status.success()
                && stderr(&o).contains("iets: falling back to nix")
                && !Path::new(&self.lock_path()).exists(),
            stderr(&o),
        );
    }

    /// Each side runs `args` on the same starting lock, `before`; the locks
    /// they leave are compared.
    fn same_lock(&mut self, label: &str, before: Option<&str>, args: &[&str]) -> String {
        let mut left = Vec::new();
        for ours in [false, true] {
            match before {
                Some(text) => fs::write(self.lock_path(), text).unwrap(),
                None => {
                    let _ = fs::remove_file(self.lock_path());
                }
            }
            let o = self.run(ours, args);
            let lock = fs::read_to_string(self.lock_path()).unwrap_or_default();
            left.push((o.status.code(), lock, stderr(&o)));
        }
        let (real, ours) = (&left[0], &left[1]);
        self.c.check(
            label,
            real.0 == ours.0 && real.1 == ours.1,
            format!(
                "nix ({:?}):\n{}\n{}\niets ({:?}):\n{}\n{}",
                real.0, real.1, real.2, ours.0, ours.1, ours.2
            ),
        );
        real.1.clone()
    }
}

fn store() -> Option<Store> {
    let s = Store::start_with(&[])?;
    let conf = s.dir().join("xdg/iets");
    fs::create_dir_all(&conf).unwrap();
    fs::write(conf.join("iets.toml"), "pure = false\n").unwrap();
    Some(s)
}

const EVAL: [&str; 6] = [
    "eval",
    "--raw",
    "--impure",
    "--option",
    "eval-cache",
    "false",
];

#[test]
fn flake_lock_and_update_write_the_lock_of_nix() {
    let Some(s) = store() else {
        return;
    };
    let w = |rel: &str| format!("{}/{rel}", s.dir().display());

    let lib = w("lib");
    repo(
        Path::new(&lib),
        "{ outputs = { self }: { greeting = \"hello-\" + self.shortRev; }; }\n",
    );
    write(
        Path::new(&w("sub/flake.nix")),
        "{ outputs = { self }: { value = \"sub\"; }; }\n",
    );
    write(Path::new(&w("data/file")), "data\n");
    write(
        Path::new(&w("mid/flake.nix")),
        &format!(
            "{{\n  inputs.lib.url = \"git+file://{lib}\";\n  outputs = {{ self, lib }}: {{ value = \"mid-\" + lib.greeting; }};\n}}\n"
        ),
    );
    let top = w("top");
    write(
        Path::new(&format!("{top}/flake.nix")),
        &format!(
            r#"{{
  inputs.lib.url = "git+file://{lib}";
  inputs.sub.url = "path:{sub}";
  inputs.data = {{ url = "path:{data}"; flake = false; }};
  inputs.mid = {{ url = "path:{mid}"; inputs.lib.follows = "lib"; }};
  outputs = {{ self, lib, sub, data, mid }}: {{
    v = builtins.toJSON [ lib.greeting sub.value mid.value (builtins.readFile (data + "/file")) ];
  }};
}}
"#,
            sub = w("sub"),
            data = w("data"),
            mid = w("mid"),
        ),
    );
    let mut t = T::new(&s, &top);

    let first = t.same_lock("a new lock", None, &["flake", "lock"]);
    t.same_lock(
        "a lock that is up to date",
        Some(&first),
        &["flake", "lock"],
    );

    fs::write(format!("{lib}/more"), "more\n").unwrap();
    git(Path::new(&lib), &["add", "-A"]);
    git_commit(Path::new(&lib), "second", "2024-02-03T04:05:06Z");
    t.same_lock(
        "lock keeps the old commit",
        Some(&first),
        &["flake", "lock"],
    );
    let updated = t.same_lock(
        "update one input",
        Some(&first),
        &["flake", "update", "lib"],
    );
    t.c.check("the update moved the lock", updated != first, &updated);
    t.same_lock("update all inputs", Some(&first), &["flake", "update"]);

    let other = w("other");
    write(
        Path::new(&format!("{other}/flake.nix")),
        "{ outputs = { self }: { value = \"other\"; }; }\n",
    );
    let flag = format!("path:{other}");
    t.same_lock(
        "override an input",
        Some(&first),
        &["flake", "lock", "--override-input", "sub", &flag],
    );

    // flake.cc:lockFlake: an evaluation writes the lock it had to compute
    let r = format!("path:{top}#v");
    let eval = EVAL;
    let written = t.same_lock(
        "an evaluation writes a new lock",
        None,
        &[&eval[..], &[&r]].concat(),
    );
    t.c.check(
        "the evaluation wrote the lock",
        written == updated,
        &written,
    );
    t.same_lock(
        "an evaluation writes a stale lock again",
        Some(&first.replace("sub", "gone")),
        &[&eval[..], &[&r]].concat(),
    );

    let _ = fs::remove_file(t.lock_path());
    let args = [&eval[..], &["--no-write-lock-file", &r]].concat();
    let (real, ours) = (t.run(false, &args), t.run(true, &args));
    t.c.check(
        "an evaluation with --no-write-lock-file",
        real.status.success() && stdout(&real) == stdout(&ours),
        format!(
            "nix: {} {}\niets: {} {}",
            stdout(&real),
            stderr(&real),
            stdout(&ours),
            stderr(&ours)
        ),
    );
    t.c.check(
        "--no-write-lock-file wrote no lock",
        !Path::new(&t.lock_path()).exists(),
        "",
    );

    // git.cc:putFile: in a Git working tree the new lock is made known to
    // Git, so `self` has it
    let tracked = w("tracked");
    repo(
        Path::new(&tracked),
        &format!(
            "{{\n  inputs.sub.url = \"path:{}\";\n  outputs = {{ self, sub }}: {{ v = sub.value + \"-\" + self.narHash; }};\n}}\n",
            w("sub")
        ),
    );
    t.top = tracked.clone();
    let r = format!("{tracked}#v");
    let args = [&eval[..], &[&r]].concat();
    let mut seen = Vec::new();
    for ours in [false, true] {
        let _ = fs::remove_file(t.lock_path());
        git(Path::new(&tracked), &["reset", "-q"]);
        let o = t.run(ours, &args);
        let status = stdout(&git(Path::new(&tracked), &["status", "--porcelain"]));
        seen.push((stdout(&o), status, stderr(&o)));
    }
    t.c.check(
        "a new lock in a git working tree",
        !seen[0].0.is_empty() && seen[0].0 == seen[1].0 && seen[0].1 == seen[1].1,
        format!("nix: {:?}\niets: {:?}", seen[0], seen[1]),
    );
}

/// A flake without inputs at `dir/name`, whose `v` is `value`. Gives its
/// directory.
fn leaf(dir: &str, name: &str, value: &str) -> String {
    let at = format!("{dir}/{name}");
    write(
        Path::new(&format!("{at}/flake.nix")),
        &format!("{{ outputs = {{ self }}: {{ v = \"{value}\"; }}; }}\n"),
    );
    at
}

#[test]
fn the_lock_file_and_the_fallback_are_those_of_nix() {
    let Some(s) = store() else {
        return;
    };
    let w = |rel: &str| format!("{}/{rel}", s.dir().display());
    let root = s.dir().display().to_string();
    let (a, b) = (leaf(&root, "a", "a"), leaf(&root, "b", "b"));
    let uses_a =
        format!("{{ inputs.a.url = \"path:{a}\"; outputs = {{ self, a }}: {{ v = a.v; }}; }}\n");
    let top = w("top");
    let mut t = T::new(&s, &top);

    // git.cc:putFile: `git add` that fails fails the command
    repo(Path::new(&top), &uses_a);
    let index_lock = format!("{top}/.git/index.lock");
    fs::write(&index_lock, "").unwrap();
    t.same_lock("a failed git add", None, &["flake", "lock"]);
    fs::remove_file(&index_lock).unwrap();

    // lockfile.cc:LockedNode: a lock entry that fixes no tree. A lock
    // that Git does not track is not in the tree of a working tree.
    t.top = w("plain");
    write(Path::new(&format!("{}/flake.nix", t.top)), &uses_a);
    let loose = format!(
        r#"{{
  "nodes": {{
    "a": {{
      "locked": {{
        "path": "{a}",
        "type": "path"
      }},
      "original": {{
        "path": "{a}",
        "type": "path"
      }}
    }},
    "root": {{
      "inputs": {{
        "a": "a"
      }}
    }}
  }},
  "root": "root",
  "version": 7
}}
"#
    );
    t.same_lock(
        "a lock entry without a hash",
        Some(&loose),
        &["flake", "lock"],
    );

    // lockfile.cc:isUnlocked: a relative path is part of its parent's tree
    let rel = w("rel");
    leaf(&rel, "child", "child");
    write(
        Path::new(&format!("{rel}/flake.nix")),
        "{ inputs.child.url = \"path:./child\"; outputs = { self, child }: { v = child.v; }; }\n",
    );
    t.top = rel.clone();
    let r = format!("path:{rel}#v");
    let written = t.same_lock(
        "an evaluation writes a lock with a relative input",
        None,
        &[&EVAL[..], &[&r]].concat(),
    );
    t.c.check(
        "the lock with a relative input",
        written.contains("\"parent\": []"),
        &written,
    );

    // flake.cc:lockFlake reads a pinned revision, not the working tree
    let pinned = w("pinned");
    let decl = |input: &str| {
        format!("{{ inputs.x.url = \"path:{input}\"; outputs = {{ self, x }}: {{ v = x.v; }}; }}\n")
    };
    repo(Path::new(&pinned), &decl(&a));
    let rev = stdout(&git(Path::new(&pinned), &["rev-parse", "HEAD"]));
    write(Path::new(&format!("{pinned}/flake.nix")), &decl(&b));
    git(Path::new(&pinned), &["add", "-A"]);
    git_commit(Path::new(&pinned), "second", "2024-02-03T04:05:06Z");
    t.top = pinned.clone();
    let at_rev = format!("git+file://{pinned}?rev={}", rev.trim());
    let lock_args = ["flake", "lock", at_rev.as_str()];
    let r = format!("{at_rev}#v");
    let eval_args = [&EVAL[..], &[&r]].concat();
    t.refused("lock a pinned revision", &lock_args);
    t.refused("evaluate a pinned revision", &eval_args);
    t.fallback = true;
    let locked = t.same_lock("lock a pinned revision with Nix", None, &lock_args);
    t.c.check("the lock of the revision", locked.contains(&a), &locked);
    let _ = fs::remove_file(t.lock_path());
    git(Path::new(&pinned), &["reset", "-q"]);
    let (real, ours) = (t.run(false, &eval_args), t.run(true, &eval_args));
    t.c.check(
        "evaluate a pinned revision with Nix",
        real.status.success() && stdout(&real) == "a" && stdout(&ours) == "a",
        format!("nix: {}\niets: {}", stderr(&real), stderr(&ours)),
    );

    // a Git working tree with changes is an input iets does not lock
    let dirty = w("dirty");
    repo(Path::new(&dirty), "{ outputs = { self }: { v = 1; }; }\n");
    fs::write(format!("{dirty}/more"), "more\n").unwrap();
    git(Path::new(&dirty), &["add", "-A"]);
    t.top = w("uses-dirty");
    write(
        Path::new(&format!("{}/flake.nix", t.top)),
        &format!("{{ inputs.d.url = \"git+file://{dirty}\"; outputs = {{ self, d }}: {{ }}; }}\n"),
    );
    t.fallback = false;
    t.refused("update with a dirty input", &["flake", "update"]);
    t.fallback = true;
    t.same_lock(
        "update with a dirty input with Nix",
        None,
        &["flake", "update"],
    );
}

/// flake.cc:computeLocks, case by case.
#[test]
fn the_lock_graph_is_that_of_nix() {
    let Some(s) = store() else {
        return;
    };
    let w = |rel: &str| format!("{}/{rel}", s.dir().display());
    let root = s.dir().display().to_string();
    let other = leaf(&root, "other", "other");
    let mut t = T::new(&s, &w("lib"));
    let flake = |dir: &str, text: &str| write(Path::new(&format!("{dir}/flake.nix")), text);

    // an update of all inputs keeps the pins of an input's own lock
    let lib = w("lib");
    repo(Path::new(&lib), "{ outputs = { self }: { v = 1; }; }\n");
    let mid = w("mid");
    flake(
        &mid,
        &format!(
            "{{ inputs.lib.url = \"git+file://{lib}\"; outputs = {{ self, lib }}: {{ }}; }}\n"
        ),
    );
    t.top = mid.clone();
    t.run(false, &["flake", "lock"]);
    fs::write(format!("{lib}/more"), "more\n").unwrap();
    git(Path::new(&lib), &["add", "-A"]);
    git_commit(Path::new(&lib), "second", "2024-02-03T04:05:06Z");
    t.top = w("top");
    flake(
        &t.top,
        &format!("{{ inputs.mid.url = \"path:{mid}\"; outputs = {{ self, mid }}: {{ }}; }}\n"),
    );
    let all = t.same_lock("update all without a lock", None, &["flake", "update"]);
    t.c.check(
        "the pin of mid's lock",
        all.contains("\"revCount\": 1"),
        &all,
    );

    // --override-input replaces a `follows`
    flake(
        &t.top,
        &format!(
            "{{ inputs.b.url = \"path:{other}\"; inputs.a.follows = \"b\"; outputs = {{ self, a, b }}: {{ }}; }}\n"
        ),
    );
    let flag = format!("path:{}", leaf(&root, "x", "x"));
    t.same_lock(
        "override a follows",
        None,
        &["flake", "lock", "--override-input", "a", &flag],
    );

    // the command line names the `original` of an input without a url;
    // a formal of `outputs` is `flake:NAME`
    flake(
        &t.top,
        "{ inputs.foo.flake = false; outputs = { self, foo, bar }: { }; }\n",
    );
    let args = [
        "--override-input",
        "foo",
        &flag,
        "--override-input",
        "bar",
        &flag,
    ];
    t.same_lock(
        "override inputs without a url",
        None,
        &[&["flake", "lock"][..], &args].concat(),
    );

    // a flake's override of an input's input: its relative path is read
    // from that flake, and the input's own declaration says `flake`
    let deep = w("deep");
    leaf(&deep, "c", "c");
    flake(
        &deep,
        &format!(
            "{{ inputs.c.url = \"path:./c\"; inputs.o.url = \"path:{other}\"; outputs = {{ self, c, o }}: {{ }}; }}\n"
        ),
    );
    leaf(&t.top, "c2", "c2");
    flake(
        &t.top,
        &format!(
            "{{\n  inputs.deep.url = \"path:{deep}\";\n  inputs.deep.inputs.c.url = \"path:./c2\";\n  inputs.deep.inputs.o = {{ url = \"path:{other}\"; flake = false; }};\n  outputs = {{ self, deep }}: {{ }};\n}}\n"
        ),
    );
    t.same_lock("override an input's input", None, &["flake", "lock"]);

    // an input's own lock names a relative input from its own root, so
    // Nix locks that input again
    let rel = w("rel");
    leaf(&rel, "c", "c");
    flake(
        &rel,
        "{ inputs.c.url = \"path:./c\"; outputs = { self, c }: { v = c.v; }; }\n",
    );
    let top = t.top.clone();
    t.top = rel.clone();
    t.run(false, &["flake", "lock"]);
    t.top = top;
    flake(
        &t.top,
        &format!("{{ inputs.rel.url = \"path:{rel}\"; outputs = {{ self, rel }}: {{ }}; }}\n"),
    );
    t.same_lock(
        "an input's lock with a relative input",
        None,
        &["flake", "lock"],
    );

    // a relative input is read from the flake's own directory
    let sub = w("sub");
    leaf(&format!("{sub}/pkg"), "child", "child");
    flake(
        &format!("{sub}/pkg"),
        "{ inputs.child.url = \"path:./child\"; outputs = { self, child }: { }; }\n",
    );
    flake(
        &t.top,
        &format!("{{ inputs.p.url = \"path:{sub}?dir=pkg\"; outputs = {{ self, p }}: {{ }}; }}\n"),
    );
    t.same_lock("a relative input under dir", None, &["flake", "lock"]);

    // flake.cc: a flake that is its own input
    flake(
        &t.top,
        "{ inputs.me = { type = \"path\"; path = \".\"; }; outputs = { self, me }: { }; }\n",
    );
    t.same_lock("a circular import", None, &["flake", "lock"]);
    let o = t.run(true, &["flake", "lock"]);
    t.c.check(
        "the circular import is named",
        stderr(&o).contains("found circular import of flake 'path:.'"),
        stderr(&o),
    );

    // `inputs.self` sets attributes of the flake's own tree
    let own = w("own");
    repo(
        Path::new(&own),
        &format!(
            "{{ inputs.self.submodules = true; inputs.o.url = \"path:{other}\"; outputs = {{ self, o }}: {{ }}; }}\n"
        ),
    );
    t.top = own.clone();
    t.same_lock("inputs.self", None, &["flake", "lock"]);
}

/// `git daemon` on a free port of 127.0.0.1, serving the repositories in
/// `base`. It stops on drop.
struct GitDaemon(Child, u16);

impl GitDaemon {
    fn start(base: &Path) -> GitDaemon {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        // `git daemon` would leave its `git-daemon` child behind on a kill
        let exec = stdout(&ok(Command::new("git").arg("--exec-path")));
        let child = Command::new(Path::new(exec.trim()).join("git-daemon"))
            .args(["--reuseaddr", "--export-all", "--listen=127.0.0.1"])
            .arg(format!("--port={port}"))
            .arg(format!("--base-path={}", base.display()))
            .arg(base)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "git daemon did not start");
            thread::sleep(Duration::from_millis(20));
        }
        GitDaemon(child, port)
    }
}

impl Drop for GitDaemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// An HTTP server that answers each request with `body`, and a `Link`
/// header to `/v1.tar.gz` for `/latest.tar.gz`.
fn tarball_server(body: Vec<u8>) -> String {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let rev = "0123456789abcdef0123456789abcdef01234567";
    let link = format!(
        "link: <{base}/v1.tar.gz?rev={rev}&revCount=7&lastModified=1234567890>; rel=\"immutable\"\r\n"
    );
    thread::spawn(move || {
        for conn in server.incoming() {
            let Ok(mut conn) = conn else { return };
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && conn.read(&mut b).unwrap_or(0) == 1 {
                head.push(b[0]);
            }
            let head = String::from_utf8_lossy(&head).to_lowercase();
            let extra = match head.split(' ').nth(1) {
                Some("/latest.tar.gz") => &link,
                _ => "",
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = conn.write_all(&[reply.as_bytes(), &body].concat());
        }
    });
    base
}

/// The fetchers: what the lock records of a fetched tree, and the checks
/// on the way.
#[test]
fn fetched_inputs_lock_as_nix_locks_them() {
    let Some(s) = store() else {
        return;
    };
    let w = |rel: &str| format!("{}/{rel}", s.dir().display());
    let top = w("top");
    let mut t = T::new(&s, &top);
    let flake = |text: &str| write(Path::new(&format!("{top}/flake.nix")), text);

    // git.cc: the options of a Git input select its tree, and the lock
    // keeps them
    let lib = w("lib");
    write(Path::new(&format!("{lib}/dropped")), "dropped\n");
    write(
        Path::new(&format!("{lib}/.gitattributes")),
        "dropped export-ignore\n",
    );
    repo(Path::new(&lib), "{ outputs = { self }: { v = 1; }; }\n");
    flake(&format!(
        r#"{{
  inputs.a.url = "git+file://{lib}?exportIgnore=1";
  inputs.b = {{ type = "git"; url = "file://{lib}"; shallow = true; name = "named"; }};
  inputs.c = {{ type = "git"; url = "file://{lib}"; submodules = false; exportIgnore = false; lfs = false; }};
  inputs.d = {{ type = "git"; url = "file://{lib}"; allRefs = true; ref = "main"; }};
  outputs = {{ self, ... }}: {{ }};
}}
"#
    ));
    t.same_lock("the options of a Git input", None, &["flake", "lock"]);

    // fetchers.cc:Input::checkLocks: a declared narHash must match. Nix
    // exits 102 (docs/reference/divergences.md).
    let data = w("data");
    write(Path::new(&format!("{data}/file")), "data\n");
    let wrong = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    for (what, input) in [
        (
            "file",
            format!("type = \"file\"; url = \"file://{data}/file\";"),
        ),
        ("path", format!("type = \"path\"; path = \"{data}\";")),
        ("git", format!("type = \"git\"; url = \"file://{lib}\";")),
    ] {
        flake(&format!(
            "{{ inputs.i = {{ {input} narHash = \"{wrong}\"; flake = false; }}; outputs = {{ self, i }}: {{ }}; }}\n"
        ));
        let _ = fs::remove_file(t.lock_path());
        let (real, ours) = (
            t.run(false, &["flake", "lock"]),
            t.run(true, &["flake", "lock"]),
        );
        t.c.check(
            &format!("a wrong narHash of a {what} input"),
            !real.status.success()
                && !ours.status.success()
                && stderr(&ours).contains("NAR hash mismatch")
                && !Path::new(&t.lock_path()).exists(),
            format!("nix: {}\niets: {}", stderr(&real), stderr(&ours)),
        );
    }

    // a remote repository goes through the fetcher of fetchGit: its clone
    // cache, its lock and its transports
    let served = w("served");
    fs::create_dir_all(&served).unwrap();
    git(Path::new(&served), &["init", "-q", "--bare", "r.git"]);
    let bare = format!("{served}/r.git");
    git(
        Path::new(&lib),
        &["push", "-q", &bare, "HEAD:refs/heads/main"],
    );
    git(
        Path::new(&bare),
        &["symbolic-ref", "HEAD", "refs/heads/main"],
    );
    fs::write(format!("{lib}/two"), "two\n").unwrap();
    git(Path::new(&lib), &["add", "-A"]);
    git_commit(Path::new(&lib), "second", "2024-02-03T04:05:06Z");
    git(
        Path::new(&lib),
        &["push", "-q", &bare, "HEAD:refs/heads/dev"],
    );
    let daemon = GitDaemon::start(Path::new(&served));
    let r = format!("git://127.0.0.1:{}/r.git", daemon.1);
    flake(&format!(
        r#"{{
  inputs.a.url = "{r}";
  inputs.b.url = "{r}?ref=dev";
  inputs.c = {{ type = "git"; url = "{r}"; shallow = true; exportIgnore = true; }};
  outputs = {{ self, ... }}: {{ }};
}}
"#
    ));
    let remote = t.same_lock("a remote Git input", None, &["flake", "lock"]);
    t.c.check(
        "the lock of the remote",
        remote.contains("\"ref\": \"refs/heads/main\"") && remote.contains("\"revCount\": 2"),
        &remote,
    );
    drop(daemon);

    // GIT_ALLOW_PROTOCOL holds whatever the user's git config allows
    let mark = w("mark");
    flake(&format!(
        "{{ inputs.e = {{ type = \"git\"; url = \"ext::sh -c touch% {mark}\"; }}; outputs = {{ self, e }}: {{ }}; }}\n"
    ));
    let o = t
        .farm
        .ours("nix")
        .env("IETS_NIX_FALLBACK", "never")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "protocol.allow")
        .env("GIT_CONFIG_VALUE_0", "always")
        .args(["flake", "lock"])
        .current_dir(&top)
        .output()
        .unwrap();
    t.c.check(
        "an ext:: transport",
        !o.status.success() && !Path::new(&mark).exists(),
        stderr(&o),
    );

    // tarball.cc: the immutable URL a server names is the input
    let linked = w("linked");
    write(
        Path::new(&format!("{linked}/flake.nix")),
        "{ outputs = { self }: { v = \"linked\"; }; }\n",
    );
    let archive = w("linked.tar.gz");
    ok(Command::new("tar")
        .arg("-C")
        .arg(s.dir())
        .args(["-czf", &archive, "linked"]));
    let base = tarball_server(fs::read(&archive).unwrap());
    flake(&format!(
        "{{ inputs.t.url = \"{base}/latest.tar.gz\"; outputs = {{ self, t }}: {{ }}; }}\n"
    ));
    let linked = t.same_lock("a tarball with an immutable link", None, &["flake", "lock"]);
    t.c.check(
        "the lock names the immutable URL",
        linked.contains("v1.tar.gz") && linked.contains("\"revCount\": 7"),
        &linked,
    );
}

/// A registry file with one entry: `named` stands for `to`.
fn registry(at: &Path, to: &str) {
    fs::write(
        at,
        format!(
            r#"{{"flakes":[{{"from":{{"id":"named","type":"indirect"}},"to":{{"path":"{to}","type":"path"}}}}],"version":2}}"#
        ),
    )
    .unwrap();
}

/// registry.cc:lookupInRegistries: flake.cc looks an input up in the global
/// registry (`flake-registry`) only, and a flake of `--override-input` in
/// the user and system registries too.
#[test]
fn a_name_is_looked_up_in_the_registries_of_nix() {
    let (Some(global), Some(system)) = (store(), Store::start_with(&[("flake-registry", "")]))
    else {
        return;
    };
    let top = |s: &Store| format!("{}/top", s.dir().display());
    let mut ts = [
        T::new(&global, &top(&global)),
        T::new(&system, &top(&system)),
    ];
    // the harness names `conf/registry.json` in `flake-registry`; `conf` is
    // $NIX_CONF_DIR and `xdg` is $XDG_CONFIG_HOME
    let cases = [
        (0, "conf/registry.json", "global"),
        (1, "conf/registry.json", "system"),
        (1, "xdg/nix/registry.json", "user"),
    ];
    for (i, file, label) in cases {
        let t = &mut ts[i];
        let dir = t.farm.s.dir().to_path_buf();
        let other = leaf(&dir.display().to_string(), "other", "other");
        let empty = r#"{"flakes":[],"version":2}"#;
        fs::write(dir.join("conf/registry.json"), empty).unwrap();
        write(&dir.join(file), "");
        registry(&dir.join(file), &other);
        let flake = |text: &str| write(Path::new(&format!("{}/flake.nix", top(t.farm.s))), text);
        flake("{ outputs = { self, named }: { }; }\n");
        let found = t.same_lock(
            &format!("a name in the {label} registry"),
            None,
            &["flake", "lock"],
        );
        t.c.check(
            &format!("the {label} registry for an input"),
            found.contains(&other) == (label == "global"),
            &found,
        );
        flake("{ inputs.x.url = \"path:/nonexistent\"; outputs = { self, x }: { }; }\n");
        let args = ["flake", "lock", "--override-input", "x", "flake:named"];
        let found = t.same_lock(&format!("an override in the {label} registry"), None, &args);
        t.c.check(
            &format!("the {label} registry for an override"),
            found.contains(&other),
            &found,
        );
    }
}
