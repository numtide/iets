//! `nix flake lock` and `nix flake update` under iets write the `flake.lock`
//! that Nix writes, byte for byte, and an evaluation without a lock gives
//! what Nix gives.
#![cfg(unix)]

mod e2e;
mod hermetic;

use std::fs;
use std::path::Path;
use std::process::Output;

use e2e::classic::Farm;
use e2e::{Checks, Store, git, git_commit, stderr, stdout};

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
}

impl T<'_> {
    fn lock_path(&self) -> String {
        format!("{}/flake.lock", self.top)
    }

    fn run(&self, ours: bool, args: &[&str]) -> Output {
        let mut c = match ours {
            true => self.farm.ours("nix"),
            false => self.farm.real("nix"),
        };
        c.env("IETS_NIX_FALLBACK", "never")
            .args(args)
            .current_dir(&self.top)
            .output()
            .unwrap()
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

#[test]
fn flake_lock_and_update_write_the_lock_of_nix() {
    let Some(s) = Store::start_with(&[]) else {
        return;
    };
    let conf = s.dir().join("xdg/iets");
    fs::create_dir_all(&conf).unwrap();
    fs::write(conf.join("iets.toml"), "pure = false\n").unwrap();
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
    let mut t = T {
        farm: Farm::new(&s),
        c: Checks::default(),
        top: top.clone(),
    };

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
    let eval = [
        "eval",
        "--raw",
        "--impure",
        "--option",
        "eval-cache",
        "false",
    ];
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
