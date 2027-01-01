//! Which paths of a read set a watcher can use.
//!
//! The selection is for a watcher that compares modification times, which
//! is all a file watcher has. A consumer that can do more picks by `kind`.

use super::{Filtered, Kind, Obs};
use crate::sys;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::source::scm;

/// A watcher stats every path it holds, and a caller that writes them into
/// an environment has a size limit, so the list has a bound.
pub const MAX: usize = 500;

pub struct Watched {
    pub path: String,
    /// `content` a file the run read, `listing` a directory it listed,
    /// `absent` a path it found missing, `scm` the file a source-control
    /// query depends on, `member` a file under a tree the run copied.
    pub kind: &'static str,
}

/// The watchable paths of `obs`, in the order the run read them. `skip` names
/// roots that never change under a watcher (the Nix store, iets's own stores).
/// A tree that lies inside another tree is a path the expression copied, so
/// its members follow. An outermost tree is the flake's source, which every
/// edit changes and few shells depend on: only what the run read out of it
/// is watched. Environment variables and resolved links have no file.
pub fn watched(obs: &[Obs], skip: &[&Path]) -> Vec<Watched> {
    let kept = |b: &[u8]| {
        let p = sys::path_from_internal(b);
        (!skip.iter().any(|s| p.starts_with(s))).then_some(p)
    };
    let mut out: Vec<(PathBuf, &'static str)> = Vec::new();
    let mut trees = Vec::new();
    // a lazy root has no tree until it is hashed, so the working tree of an SCM
    // and the directory of a `flake.nix` count as one. The import of a
    // `flake.nix` asks whether it is a link before it reads what that names.
    let mut roots = HashSet::new();
    for o in obs {
        if let Some((_, dir)) = scm::owner(o) {
            roots.insert(sys::path_from_internal(dir));
        }
        match o {
            Obs::File { path: p, .. } => out.extend(kept(p).map(|p| (p, "content"))),
            Obs::ReadLink { path: p, .. } => {
                let p = sys::path_from_internal(p);
                if p.file_name().is_some_and(|n| n == "flake.nix") {
                    roots.extend(p.parent().map(Path::to_path_buf));
                }
            }
            Obs::Dir { path: p, .. } => out.extend(kept(p).map(|p| (p, "listing"))),
            // A `Stat` observed existence and kind, which an mtime does not
            // answer: a git index refresh moves `.git` while it is still a
            // directory. A `Missing` path has no mtime to churn, and its
            // creation is the change it looks like.
            Obs::Stat { path: p, kind, .. } => {
                if *kind == Kind::Missing {
                    out.extend(kept(p).map(|p| (p, "absent")))
                }
            }
            Obs::Tree { root, filtered, .. } => {
                trees.extend(kept(root).map(|r| (r, filtered.as_ref())))
            }
            o => {
                if let Some((scm, dir)) = scm::owner(o) {
                    out.extend(kept(dir).and_then(|d| scm.watch(&d)).map(|p| (p, "scm")))
                }
            }
        }
    }
    let mut seen = HashSet::new();
    out.retain(|(p, _)| p.to_str().is_some() && seen.insert(p.clone()));
    roots.extend(trees.iter().map(|(root, _)| root.clone()));
    for (root, filtered) in &trees {
        if root.ancestors().skip(1).any(|dir| roots.contains(dir)) {
            members(root, *filtered, &mut out, &mut seen);
        }
    }
    out.into_iter()
        .filter_map(|(p, kind)| {
            p.into_os_string()
                .into_string()
                .ok()
                .map(|path| Watched { path, kind })
        })
        .collect()
}

/// `p` and what the copy took below it; the directories too, because an
/// entry that comes or goes changes the copy.
fn members(
    p: &Path,
    filtered: Option<&Filtered>,
    out: &mut Vec<(PathBuf, &'static str)>,
    seen: &mut HashSet<PathBuf>,
) {
    if out.len() > MAX {
        return;
    }
    if p.to_str().is_some() && seen.insert(p.to_path_buf()) {
        out.push((p.to_path_buf(), "member"));
    }
    if !p.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return;
    }
    let mut kids: Vec<PathBuf> = fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    kids.sort();
    for k in kids {
        let name = k.as_os_str().as_encoded_bytes();
        if filtered.is_none_or(|f| f.accepted.binary_search_by(|a| (**a).cmp(name)).is_ok()) {
            members(&k, filtered, out, seen);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::Filtered;
    use tempfile::tempdir_in;

    #[test]
    fn only_the_paths_an_mtime_can_speak_for() {
        let d = tempdir_in(sys::temp_dir()).unwrap();
        for sub in [".git", "src/keep", "src/drop"] {
            fs::create_dir_all(d.path().join(sub)).unwrap();
        }
        for f in ["hook.sh", "src/keep/a", "src/drop/b"] {
            fs::write(d.path().join(f), "").unwrap();
        }
        // one component at a time, as `read_dir` names them
        let at = |p: &str| {
            p.split('/')
                .fold(d.path().to_path_buf(), |acc, c| acc.join(c))
        };
        let b = |p: &str| at(p).into_os_string().into_encoded_bytes();
        let file = |path: Vec<u8>| Obs::File {
            follow: true,
            path,
            size: 0,
            mtime_ns: 0,
            ctime_ns: 0,
            dev: 0,
            ino: 0,
            hash: [0; 32],
        };
        let tree = |p: &str, accepted: Option<Vec<Vec<u8>>>| Obs::Tree {
            root: b(p),
            nar_hash: [0; 32],
            stat_hash: [0; 32],
            newest: None,
            filtered: accepted.map(|accepted| Filtered {
                seen_hash: None,
                accepted,
            }),
        };
        let mut obs = vec![
            tree("", None),
            file(b("flake.nix")),
            file(b"/nix/store/aaa-source/default.nix".to_vec()),
            file(b("cache/inputs/x")),
            Obs::Cmd {
                dir: b(""),
                query: crate::trace::Query::GitStatus,
                hash: [0; 32],
            },
            Obs::Env {
                name: b"HOME".to_vec(),
                value: None,
            },
            Obs::Stat {
                path: b("local.nix"),
                follow: false,
                kind: crate::trace::Kind::Missing,
            },
            // a kind observation of a path that is there: not a watch, or a
            // lock file inside `.git` reloads the shell
            Obs::Stat {
                path: b(".git"),
                follow: true,
                kind: crate::trace::Kind::Directory,
            },
            Obs::Dir {
                path: b("conf.d"),
                hash: [0; 32],
            },
            file(b("flake.nix")),
            tree("hook.sh", None),
            tree("src", Some(vec![b("src/keep"), b("src/keep/a")])),
        ];
        // store paths do not count against the bound
        obs.extend((0..=MAX).map(|i| file(format!("/nix/store/aaa-source/{i}").into_bytes())));
        let cache = d.path().join("cache");
        let got = watched(&obs, &[Path::new("/nix/store"), &cache])
            .into_iter()
            .map(|w| w.path)
            .collect::<Vec<_>>();
        let want = [
            "flake.nix",
            ".git/index",
            "local.nix",
            "conf.d",
            "hook.sh",
            "src",
            "src/keep",
            "src/keep/a",
        ];
        assert_eq!(got, want.map(|p| at(p).to_str().unwrap().to_string()));

        // A lazy root has no tree. Copies inside it follow, also one that holds
        // another copy or a `flake.nix` of its own.
        let link = |p: &str| Obs::ReadLink {
            path: b(p),
            target: Some(b"actual.nix".to_vec()),
        };
        let obs = [
            link("flake.nix"),
            link("src/flake.nix"),
            tree("src", None),
            tree("src/keep", None),
        ];
        let got = watched(&obs, &[]);
        assert!(got.iter().any(|w| Path::new(&w.path) == at("src/drop/b")));

        // Enough direct reads overlap this copied tree to exhaust a budget
        // counted before deduplication. The final new member must still fit.
        let mut obs = vec![tree("", None), tree("src/keep", None)];
        for i in 0..=MAX / 2 {
            let name = format!("src/keep/a{i:03}");
            fs::write(at(&name), "").unwrap();
            obs.push(file(b(&name)));
        }
        let last = at("src/keep/z");
        fs::write(&last, "").unwrap();
        let paths = watched(&obs, &[]);
        assert_eq!(paths.len(), MAX / 2 + 4);
        assert_eq!(paths[0].kind, "content");
        assert_eq!(paths.last().unwrap().path, last.to_str().unwrap());
    }
}
