//! Remote Git repositories, each kept as a shallow bare clone under
//! `<cache root>/git/` and fetched as git.cc:getAccessorFromCommit does.
//! A fetch is `--depth 1`, since the tree of one commit is all it needs.
//! `revCount` reads a separate commit-only clone (`history`).

use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::str;
use std::time::Duration;

use crate::cachefs;
use crate::flake::flakeref;
use crate::log;
use crate::session::Session;
use crate::source::nix_conf;
use crate::store::hash::{HashAlgo, base64_decode, hash_bytes};
use crate::sys;

/// What to fetch: `rev` when locked, else the commit `ref` names, else the
/// remote's default branch.
pub struct Want<'a> {
    pub url: &'a str,
    pub rev: Option<&'a str>,
    pub r#ref: Option<&'a str>,
    pub all_refs: bool,
    /// Whether `url` may name this machine's files. A remote repository's
    /// submodule must not copy a local repository into the store.
    pub local_ok: bool,
}

pub struct Fetched {
    pub repo: PathBuf,
    pub rev: String,
    pub r#ref: String,
}

/// The clone stores: the primary `git/` under `--cache-dir`, which this run
/// fetches into unless the cache is read-only, then the base's.
fn layers() -> Option<cachefs::Layered> {
    cachefs::Layered::open("git", cachefs::Shape::Clones, None, false)
}

/// Whether `dir` is a clone this module keeps, in either layer.
pub fn is_cached(dir: &Path) -> bool {
    let primary = cachefs::root(None).map(|r| r.join("git"));
    let base = cachefs::base_root().map(|r| r.join("git"));
    primary.into_iter().chain(base).any(|r| dir.starts_with(r))
}

/// Why there is no clone to fetch into, for `what` of `url`.
fn unfetchable(url: &str, what: &str) -> String {
    match cachefs::is_read_only() {
        true => format!(
            "iets: cannot fetch {what} of Git repository '{url}': it is not in the cache, and \
             --cache-read-only keeps iets from fetching it"
        ),
        false => match cachefs::root(None) {
            None => "iets: no cache directory for Git clones (set HOME)".into(),
            Some(r) => format!("iets: cannot use '{}'", r.join("git").display()),
        },
    }
}

/// What `want` names in the clone at `dir`, read as it stands: no init,
/// config, fetch, touch or lock. A pinned commit is read from any clone; a
/// ref is the clone's own however old, so it is read only when `refs`, for a
/// run that cannot fetch, as `IETS_OFFLINE` reads it.
fn read_clone(dir: &Path, want: &Want, refs: bool) -> Option<Fetched> {
    let head = cachefs::read_small_entry(&dir.join("HEAD"), 4096)?;
    let head = String::from_utf8(head).ok()?;
    let r#ref = match (want.r#ref, want.rev) {
        (Some(r), _) => r.to_string(),
        (None, Some(_)) => "HEAD".into(),
        // a detached `HEAD` names its commit itself
        (None, None) if refs => match head.strip_prefix("ref: ") {
            Some(target) => target.trim().to_string(),
            None => "HEAD".into(),
        },
        (None, None) => return None,
    };
    if !safe_ref(&r#ref) || (want.rev.is_none() && !refs) {
        return None;
    }
    let rev = resolve(dir, want, &r#ref).ok()?;
    Some(Fetched {
        repo: dir.to_path_buf(),
        rev,
        r#ref,
    })
}

/// Whether `url` names a repository on this machine.
pub fn is_local(url: &str) -> bool {
    if url.starts_with("file:") || url.starts_with('/') || url.starts_with('.') {
        return true;
    }
    // `host:path` is ssh, unless a `/` comes before the `:`
    match (url.find("://"), url.find(':'), url.find('/')) {
        (Some(_), _, _) => false,
        (None, Some(c), slash) => slash.is_some_and(|s| s < c),
        (None, None, _) => true,
    }
}

/// `GIT_ALLOW_PROTOCOL`, which overrides the user's git config. `ext::`
/// and other remote helpers can run commands, so only git's safe transports
/// are allowed, plus `file` when `local_ok`.
fn protocols(local_ok: bool) -> &'static str {
    match local_ok {
        true => "https:http:ssh:git:file",
        false => "https:http:ssh:git",
    }
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(sys::program(OsStr::new("git")));
    c.arg("-C").arg(dir).args(args);
    // the history clone is partial
    c.env("GIT_NO_LAZY_FETCH", "1");
    c
}

/// A command that talks to a remote, over the transports `protocols` allows.
fn transport(dir: &Path, args: &[&str], local_ok: bool) -> Command {
    let mut c = command(dir, args);
    c.env("GIT_ALLOW_PROTOCOL", protocols(local_ok));
    c
}

fn run(mut c: Command) -> (bool, String) {
    match c.stderr(Stdio::null()).output() {
        Ok(o) => (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).trim().to_string(),
        ),
        Err(_) => (false, String::new()),
    }
}

/// `git ARGS` in `dir`: whether it succeeded, and its output.
pub(crate) fn git(dir: &Path, args: &[&str]) -> (bool, String) {
    run(command(dir, args))
}

/// `git ARGS` talking to a remote from `dir`, its errors on the terminal.
fn loud(dir: &Path, args: &[&str], local_ok: bool) -> bool {
    let c = transport(dir, args, local_ok)
        .stdout(Stdio::null())
        .status();
    c.is_ok_and(|s| s.success())
}

/// A ref names a file under the clone, so it may not leave it.
fn safe_ref(r: &str) -> bool {
    Path::new(r)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
}

fn fresh(path: &Path, ttl: Duration) -> bool {
    let age = fs::metadata(path).and_then(|m| m.modified()).ok();
    age.and_then(|m| m.elapsed().ok()).is_some_and(|a| a < ttl)
}

/// git.cc:getDefaultRef for a remote: the branch the clone's `HEAD` names
/// while it is fresh, else the remote's, else the clone's however old.
fn default_ref(dir: &Path, want: &Want, ttl: Duration) -> String {
    let url = want.url;
    let head = dir.join("HEAD");
    let cached = fs::read_to_string(&head)
        .ok()
        .and_then(|h| Some(h.strip_prefix("ref: ")?.trim().to_string()))
        .filter(|r| git(dir, &["rev-parse", "--verify", "-q", r]).0);
    let offline = Session::current().settings().offline;
    if let Some(r) = cached.clone().filter(|_| offline || fresh(&head, ttl)) {
        return r;
    }
    // `fetch` then reports that it cannot download
    if offline {
        return "HEAD".into();
    }
    let ls = ["ls-remote", "--symref", "--", url, "HEAD"];
    let (ok, out) = run(transport(Path::new("."), &ls, want.local_ok));
    let remote = out.lines().next().filter(|_| ok).and_then(|l| {
        let (target, name) = l.split_once('\t')?;
        (name == "HEAD").then(|| target.strip_prefix("ref: ").unwrap_or(target).to_string())
    });
    match (remote, cached) {
        (Some(r), _) => r,
        (None, Some(r)) => {
            log::line(&format!(
                "warning: could not get HEAD ref for repository '{url}'; using expired cached ref '{r}'"
            ));
            r
        }
        (None, None) => {
            log::line(&format!(
                "warning: could not read HEAD ref from repo at '{url}', using 'master'"
            ));
            "master".into()
        }
    }
}

/// The commit `want` names in `repo`.
fn resolve(repo: &Path, want: &Want, r#ref: &str) -> Result<String, String> {
    let name = format!("{}^{{commit}}", want.rev.unwrap_or(r#ref));
    match git(
        repo,
        &["rev-parse", "--verify", "-q", "--end-of-options", &name],
    ) {
        (true, rev) if !rev.is_empty() => Ok(rev),
        _ => Err(match want.rev {
            Some(rev) => format!(
                "Cannot find Git revision '{rev}' in ref '{ref}' of repository '{}'! \
                 Please make sure that the rev exists on the ref you've specified or add \
                 allRefs = true; to fetchGit.",
                want.url
            ),
            None => format!("resolving Git reference '{ref}' in '{}'", want.url),
        }),
    }
}

/// The repository that holds what `want` names: a local repository with a
/// working tree is read where it is (git.cc:getRepoInfo), and any other URL
/// is fetched into its clone.
pub fn open(want: &Want) -> Result<Fetched, String> {
    if want.url.starts_with('-') {
        return Err(format!("iets: invalid Git URL '{}'", want.url));
    }
    if !want.local_ok && is_local(want.url) {
        return Err(format!(
            "iets: refusing to fetch the submodule '{}': it is on this machine, and its superproject is remote or the evaluation is pure",
            want.url
        ));
    }
    let local = flakeref::file_url_path(want.url)
        .or_else(|| want.url.starts_with('/').then(|| want.url.to_string()))
        .map(PathBuf::from)
        .filter(|p| p.join(".git").exists());
    let Some(repo) = local else {
        return fetch(want);
    };
    let r#ref = want.r#ref.unwrap_or("HEAD").to_string();
    let rev = resolve(&repo, want, &r#ref)?;
    Ok(Fetched { repo, rev, r#ref })
}

/// The clone or history clone `name` in each layer this run does not write,
/// primary first, that may be read as it stands: a primary read under
/// `--cache-read-only` is not made private, so it serves only when no one
/// else can have changed anything in it.
fn cached_in<'a>(
    layers: Option<&'a cachefs::Layered>,
    name: &'a str,
) -> impl Iterator<Item = PathBuf> + 'a {
    (layers.into_iter())
        .flat_map(|l| l.layers().map(move |(root, w)| (l, root, w)))
        .filter(|(_, _, writable)| !writable)
        .map(move |(l, root, _)| (l.trusts(root), root.join(name)))
        .filter(|(trusted, dir)| *trusted || cachefs::closed_tree(dir))
        .map(|(_, dir)| dir)
}

fn fetch(want: &Want) -> Result<Fetched, String> {
    let offline = Session::current().settings().offline;
    let layers = layers();
    let name = clone_name(want.url);
    // the primary first. A clone this run does not write is read as it
    // stands, its refs too when no fetch could update them; one it writes
    // goes through the fetch below, under its lock, which updates a stale ref
    let writable = layers.as_ref().and_then(|l| l.writable_root());
    let refs = writable.is_none() || offline;
    let cached =
        |refs| cached_in(layers.as_ref(), &name).find_map(|dir| read_clone(&dir, want, refs));
    let in_writable =
        writable.is_some_and(|root| read_clone(&root.join(&name), want, refs).is_some());
    if !in_writable && let Some(found) = cached(refs) {
        return Ok(found);
    }
    let Some(root) = writable else {
        let what = match (want.rev, want.r#ref) {
            (Some(rev), _) => format!("commit {rev}"),
            (None, Some(r)) => format!("ref '{r}'"),
            (None, None) => "the default branch".into(),
        };
        return Err(unfetchable(want.url, &what));
    };
    // a primary clone this run cannot lock or create: the base's, its ref
    // however old, as when a fetch fails
    let base = |e: String| match cached(true) {
        Some(found) => {
            let why = e.strip_prefix("iets: ").unwrap_or(&e);
            log::line(&format!(
                "warning: {why}; continuing with the cached base clone"
            ));
            Ok(found)
        }
        None => Err(e),
    };
    let (dir, _lock) = match open_clone(root, want.url) {
        Ok(opened) => opened,
        Err(e) => return base(e),
    };
    if !dir.join("HEAD").exists() && !git(root, &["init", "-q", "--bare", &dir.to_string_lossy()]).0
    {
        return base(format!(
            "iets: cannot create a Git repository at '{}'",
            dir.display()
        ));
    }
    // submodule URLs are relative to `origin`
    git(&dir, &["config", "remote.origin.url", want.url]);
    // the age of a ref's file is when it was fetched, so gc must not pack it
    git(&dir, &["config", "gc.packRefs", "false"]);

    let secs = nix_conf(&Session::current()).int("tarball-ttl");
    let ttl = Duration::from_secs(secs.ok().flatten().unwrap_or(3600));
    // a cached rev needs no fetch, so skip the remote round trip
    let uses_default = want.r#ref.is_none()
        && (want.rev.is_none() || (want.all_refs && resolve(&dir, want, "HEAD").is_err()));
    let r#ref = match want.r#ref {
        Some(r) => r.to_string(),
        None if uses_default => default_ref(&dir, want, ttl),
        None => "HEAD".into(),
    };
    // the remote's HEAD and a submodule's branch come from the repository
    if !safe_ref(&r#ref) {
        return Err(format!("iets: invalid Git ref '{ref}' for '{}'", want.url));
    }
    let local_ref = match r#ref.starts_with("refs/") {
        true => dir.join(&r#ref),
        false => dir.join("refs/heads").join(&r#ref),
    };
    let stale = match want.rev {
        Some(_) => resolve(&dir, want, &r#ref).is_err(),
        None => want.all_refs || !fresh(&local_ref, ttl),
    };
    // what the clone resolves, a packed ref too, needs no fetch
    if stale && offline && (want.rev.is_some() || resolve(&dir, want, &r#ref).is_err()) {
        // the primary's clone may have gone since, as a sweep takes one
        if let Some(found) = cached(true) {
            return Ok(found);
        }
        return Err(format!("cannot fetch '{}': IETS_OFFLINE is set", want.url));
    }
    // a pinned commit the primary's clone lost since it was looked at, as
    // a sweep takes one, is in the base still: no download
    if stale
        && !offline
        && want.rev.is_some()
        && let Some(found) = cached(false)
    {
        return Ok(found);
    }
    if stale && !offline {
        let refspec = match want.rev {
            Some(rev) => format!("{rev}:refs/iets/tip-{}", &rev[..2]),
            None if r#ref.starts_with("refs/") => format!("{0}:{0}", r#ref),
            None if r#ref == "HEAD" => "HEAD:HEAD".into(),
            None => format!("refs/heads/{0}:refs/heads/{0}", r#ref),
        };
        let _ = fs::remove_file(dir.join("shallow.lock"));
        let args = [
            "fetch",
            "--quiet",
            "--force",
            "--no-tags",
            "--depth",
            "1",
            "--",
            want.url,
            &refspec,
        ];
        if !loud(&dir, &args, want.local_ok) {
            if want.rev.is_some() || resolve(&dir, want, &r#ref).is_err() {
                // the base's clone, its ref however old, rather than nothing
                if let Some(found) = cached(true) {
                    log::line(&format!(
                        "warning: could not fetch Git repository '{}'; continuing with the cached base clone",
                        want.url
                    ));
                    return Ok(found);
                }
                return Err(format!("Failed to fetch git repository '{}'", want.url));
            }
            log::line(&format!(
                "warning: could not update local clone of Git repository '{}'; continuing with the most recent version",
                want.url
            ));
        }
        if want.rev.is_none() {
            sys::fs::touch(&local_ref, false);
        }
        if uses_default && !git(&dir, &["symbolic-ref", "--", "HEAD", &r#ref]).0 {
            log::line(&format!(
                "warning: could not update cached head '{ref}' for '{}'",
                want.url
            ));
        }
    }
    let rev = resolve(&dir, want, &r#ref)?;
    Ok(Fetched {
        repo: dir,
        rev,
        r#ref,
    })
}

/// The clone of `url`, locked. The daily sweep runs after the lock is taken,
/// so it never removes the clone this fetch is about to use.
fn open_clone(root: &Path, url: &str) -> Result<(PathBuf, cachefs::WriteLock), String> {
    let dir = root.join(clone_name(url));
    let lock = lock(&dir)?;
    cachefs::maybe_sweep(root, cachefs::Shape::Clones, false);
    Ok((dir, lock))
}

/// The name of `url`'s clone in a `git/` store.
fn clone_name(url: &str) -> String {
    hash_bytes(HashAlgo::Sha256, url.as_bytes()).to_nix32()
}

fn lock(dir: &Path) -> Result<cachefs::WriteLock, String> {
    let path = cachefs::clone_lock(dir);
    cachefs::try_wait_lock(&path, || {
        log::evaluation_message(&format!("waiting for the lock on '{}'", dir.display()))
    })
    .map_err(|e| format!("iets: cannot lock '{}': {e}", path.display()))
}

/// The URL submodule URLs are relative to: `origin`'s, else the repository.
pub fn origin_url(repo: &Path) -> String {
    match git(repo, &["config", "--get", "remote.origin.url"]) {
        (true, url) if !url.is_empty() => url,
        _ => repo.to_string_lossy().into_owned(),
    }
}

/// The commits behind `rev`, counted in a commit-only clone of `dir`'s
/// remote. Deepening the shallow clone crashed git on nixpkgs.
pub fn rev_count(dir: &Path, rev: &str) -> Result<u64, String> {
    let hist = history(dir, rev)?;
    match git(&hist, &["rev-list", "--count", rev]) {
        (true, n) => n.parse().map_err(|_| format!("git rev-list printed '{n}'")),
        _ => Err(format!("iets: cannot count the commits behind {rev}")),
    }
}

fn history(dir: &Path, rev: &str) -> Result<PathBuf, String> {
    let url = origin_url(dir);
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let name = format!("{name}-history");
    let commit = format!("{rev}^{{commit}}");
    let layers = layers();
    let holds = |hist: &Path| git(hist, &["cat-file", "-e", &commit]).0;
    // the primary first: a history clone this run does not write is read as
    // it stands, one it writes under its lock below, and a new one goes in
    // the primary, whichever layer `dir` is in
    let writable = layers.as_ref().and_then(|l| l.writable_root());
    let cached = || cached_in(layers.as_ref(), &name).find(|hist| holds(hist));
    let in_writable = writable.is_some_and(|root| holds(&root.join(&name)));
    if !in_writable && let Some(hist) = cached() {
        return Ok(hist);
    }
    let Some(root) = writable else {
        return Err(unfetchable(&url, &format!("the history behind {rev}")));
    };
    let hist = root.join(&name);
    // a primary history this run cannot lock: the base's, if it holds the commit
    let _lock = match lock(&hist) {
        Ok(lock) => lock,
        Err(e) => return cached().ok_or(e),
    };
    if git(&hist, &["cat-file", "-e", &commit]).0 {
        return Ok(hist);
    }
    if Session::current().settings().offline {
        // the primary's may have gone since, as a sweep takes one
        if let Some(hist) = cached() {
            return Ok(hist);
        }
        return Err(format!(
            "cannot fetch the history of '{url}': IETS_OFFLINE is set"
        ));
    }
    if !hist.join("HEAD").exists() {
        let _ = fs::remove_dir_all(&hist);
        let init = ["init", "--quiet", "--bare", &hist.to_string_lossy()];
        let filter = ["config", "remote.origin.partialclonefilter", "tree:0"];
        let ok = git(Path::new("."), &init).0
            && git(&hist, &["config", "remote.origin.url", &url]).0
            && git(&hist, &["config", "remote.origin.promisor", "true"]).0
            && git(&hist, &filter).0
            // counting a million commits takes 1 s with a commit-graph, 12 s without
            && git(&hist, &["config", "fetch.writeCommitGraph", "true"]).0;
        if !ok {
            return Err(format!("iets: cannot create '{}'", hist.display()));
        }
    }
    log::evaluation_message(&format!(
        "iets: fetching the history of '{url}' to count its commits"
    ));
    let refspec = format!("{rev}:refs/iets/count");
    let args = [
        "fetch",
        "--quiet",
        "--force",
        "--no-tags",
        "--filter=tree:0",
        "origin",
        &refspec,
    ];
    match loud(&hist, &args, is_local(&url)) {
        true => Ok(hist),
        false => Err(format!(
            "Failed to fetch the history of git repository '{url}'"
        )),
    }
}

/// The key type an SSH public key blob starts with, such as
/// `ecdsa-sha2-nistp256`, which is what an allowed-signers line needs.
fn blob_type(blob: &[u8]) -> Option<&str> {
    let len = u32::from_be_bytes(blob.get(..4)?.try_into().ok()?) as usize;
    str::from_utf8(blob.get(4..4 + len)?).ok()
}

/// git-utils.cc:verifyCommit. OpenSSH checks `rev`'s signature against
/// `keys`, each a base64 public key. Its `for *` names our allowed signers,
/// which rules out a key from the user's GPG keyring.
pub fn verify_commit(repo: &Path, rev: &str, keys: &[String]) -> Result<(), String> {
    let mut signers = String::new();
    for k in keys {
        let raw = base64_decode(k).map_err(|_| format!("invalid SSH public key '{k}'"))?;
        let ty = blob_type(&raw).ok_or_else(|| format!("invalid SSH public key '{k}'"))?;
        signers.push_str(&format!("* {ty} {k}\n"));
    }
    let file = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    fs::write(file.path(), signers).map_err(|e| e.to_string())?;
    let allowed = format!("gpg.ssh.allowedSignersFile={}", file.path().display());
    let out = Command::new(sys::program(OsStr::new("git")))
        .args(["-c", &allowed, "-C"])
        .arg(repo)
        .args(["verify-commit", "--", rev])
        .output()
        .map_err(|e| format!("iets: cannot run git: {e}"))?;
    let text = String::from_utf8_lossy(&[&out.stdout[..], &out.stderr[..]].concat()).into_owned();
    let good = text
        .lines()
        .any(|l| l.starts_with("Good \"git\" signature for * with "));
    match out.status.success() && good {
        true => Ok(()),
        false => Err(format!(
            "Commit signature verification on commit {rev} failed: {text}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use std::time::SystemTime;

    /// The daily sweep a fetch triggers keeps the clone that fetch uses, even
    /// one unused for the TTL, so an offline fetch still finds its revision.
    #[test]
    fn a_fetch_keeps_its_clone_from_its_own_sweep() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        assert!(cachefs::prepare(root, cachefs::Shape::Clones, false));
        let months_ago = |p: &Path| {
            let then = SystemTime::now() - Duration::from_secs(90 * 86400);
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(then)
                .unwrap();
        };
        let clone = |url: &str| {
            let dir = root.join(hash_bytes(HashAlgo::Sha256, url.as_bytes()).to_nix32());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
            fs::write(cachefs::clone_lock(&dir), b"").unwrap();
            months_ago(&cachefs::clone_lock(&dir));
            dir
        };
        let (mine, other) = (clone("https://h/mine"), clone("https://h/other"));
        let (dir, _lock) = open_clone(root, "https://h/mine").unwrap();
        assert_eq!(dir, mine);
        assert!(!other.exists(), "the sweep ran");
        assert!(mine.join("HEAD").exists(), "and kept the clone in use");
    }

    #[rstest]
    #[case("file:///srv/r.git", true)]
    #[case("/srv/r.git", true)]
    #[case("./r", true)]
    #[case("r", true)]
    #[case("dir/x:y", true)]
    #[case("https://h/o/r.git", false)]
    #[case("ssh://git@h/o/r", false)]
    #[case("git@h:o/r", false)]
    #[case("ext::sh -c x", false)]
    fn a_url_is_local_when_git_would_read_a_path(#[case] url: &str, #[case] local: bool) {
        assert_eq!(is_local(url), local);
    }

    fn want(url: &str, local_ok: bool) -> Want<'_> {
        let rev = Some("0123456789012345678901234567890123456789");
        Want {
            url,
            rev,
            r#ref: None,
            all_refs: false,
            local_ok,
        }
    }

    #[rstest]
    fn a_remote_repositorys_submodule_cannot_name_a_local_one(
        #[values("/etc", "file:///home/u/secret", "../secret")] url: &str,
    ) {
        let e = open(&want(url, false)).err().unwrap();
        assert!(e.contains("refusing to fetch"), "{e}");
    }

    #[rstest]
    #[case("refs/heads/release/1.0", true)]
    #[case("refs/heads/../../../x", false)]
    #[case("/etc/passwd", false)]
    fn a_ref_stays_in_the_clone(#[case] r: &str, #[case] ok: bool) {
        assert_eq!(safe_ref(r), ok);
    }

    #[test]
    fn a_url_cannot_be_an_option() {
        let e = open(&want("--upload-pack=touch /tmp/x", true))
            .err()
            .unwrap();
        assert!(e.contains("invalid Git URL"), "{e}");
    }
}
