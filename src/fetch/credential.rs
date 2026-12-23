//! The `credential-helper` setting: a program that speaks the protocol of a
//! Git credential helper (gitcredentials(7), "CUSTOM HELPERS") gives the
//! user name and password for a host. Nix has no such setting
//! (docs/reference/divergences.md). The `protocol` it gets is `https` for
//! a download and `grpc` for a `grpc://` builder.
//!
//! As in Git, `credential-helper` holds the helpers for every URL and
//! `credential-helpers` adds some for the URLs a pattern matches. They form
//! a chain, and an empty string empties the chain so far.
//!
//! iets only asks (`get`). It never sends `store` or `erase`: a request
//! that fails for another reason, such as a token with too small a scope,
//! must not delete a good credential.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt::Display;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::fetch::http::Url;
use crate::log;
use crate::session::Session;
use crate::settings::Settings;
use crate::store::hash;
use crate::sys;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Login {
    pub user: String,
    pub password: String,
    /// `authtype` and `credential`: an `Authorization` value the helper
    /// made itself. It then replaces the user name and the password.
    ready: Option<String>,
    /// `password_expiry_utc`, in seconds since 1970.
    expiry: Option<u64>,
}

impl Login {
    /// The `Authorization` value: the helper's own, else what `of` makes
    /// of the password.
    pub fn header(&self, of: impl FnOnce(&str) -> String) -> String {
        self.ready.clone().unwrap_or_else(|| of(&self.password))
    }
}

/// The chain of helpers, the protocol and the host of a question.
type Asked = (Vec<String>, String, String);

static ANSWERS: Mutex<Option<HashMap<Asked, Option<Login>>>> = Mutex::new(None);

/// The runs of the chain for one question. `last` is locked while the
/// helpers run: two threads that want the same host start one helper, and
/// no other host waits. A thread that waited takes the answer in `last`.
#[derive(Default)]
struct Asking {
    /// How many runs ended.
    runs: AtomicU64,
    last: Mutex<Option<Login>>,
}

static ASKING: Mutex<Option<HashMap<Asked, Arc<Asking>>>> = Mutex::new(None);

/// A password is asked for again this long before it expires, so that a
/// request that starts now does not arrive with a dead token.
const MARGIN: u64 = 60;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The login the helper has for `host` over `protocol`. `host` carries its
/// port when the URL names one. A process asks once for each host, and
/// again when the password is about to expire.
pub fn login(protocol: &str, host: &str) -> Option<Login> {
    // a line break starts a new key in the question, and a NUL ends the
    // value for a helper in C; git dies on both (credential.c,
    // credential_write_item)
    if [protocol, host]
        .iter()
        .any(|v| v.contains(['\n', '\r', '\0']))
    {
        let question = format!("{protocol}://{host}");
        log::line(&format!(
            "warning: credential-helper not asked for {question:?}: it holds a line break or a NUL"
        ));
        return None;
    }
    let chain = chain(Session::current().settings(), protocol, host);
    if chain.is_empty() {
        return None;
    }
    let key = (chain, protocol.to_string(), host.to_string());
    // counted before ANSWERS is read, so that a run that ends in between is
    // seen in one of the two
    let (asking, runs) = {
        let mut asking = ASKING.lock().unwrap();
        let of_key = asking.get_or_insert_default().entry(key.clone());
        let of_key = of_key.or_default();
        (of_key.clone(), of_key.runs.load(Ordering::Acquire))
    };
    let fresh = |l: &Option<Login>| {
        let expiry = l.as_ref().and_then(|l| l.expiry);
        expiry.is_none_or(|at| at > now() + MARGIN)
    };
    let old = ANSWERS
        .lock()
        .unwrap()
        .get_or_insert_default()
        .get(&key)
        .cloned();
    if let Some(known) = old.clone().filter(fresh) {
        return known;
    }
    let mut last = asking.last.lock().unwrap();
    // a run that ended since the count answers this call too, also when its
    // answer is not fresh; else each thread that waited runs the chain again
    if asking.runs.load(Ordering::Acquire) != runs {
        return last.clone();
    }
    let mut answer = None;
    for helper in &key.0 {
        let (login, quit) = ask(helper, protocol, host);
        answer = login;
        if answer.is_some() || quit {
            break;
        }
    }
    // a renewal that gives nothing keeps the password while it is good, and
    // the old entry stays, so the next lookup asks again
    let alive = |l: &Login| l.expiry.is_some_and(|at| at > now());
    let answer = match old.flatten() {
        Some(old) if answer.is_none() => Some(old).filter(alive),
        _ => {
            let mut answers = ANSWERS.lock().unwrap();
            answers.get_or_insert_default().insert(key, answer.clone());
            answer
        }
    };
    *last = answer.clone();
    asking.runs.fetch_add(1, Ordering::Release);
    answer
}

/// The `Authorization` header the helper gives `url`: none when the caller
/// sent one, or the URL is not `https` or carries its own user.
pub(crate) fn authorization(url: &str, headers: &[(String, String)]) -> Option<(String, String)> {
    if headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
    {
        return None;
    }
    let login = login("https", &host(url)?)?;
    let basic = |password: &str| {
        let pair = format!("{}:{password}", login.user);
        format!("Basic {}", hash::base64_encode(pair.as_bytes()))
    };
    Some(("Authorization".into(), login.header(basic)))
}

/// The `host[:port]` of an `https` URL that names no user.
fn host(url: &str) -> Option<String> {
    let u = Url::parse(url).ok()?;
    (u.scheme() == "https" && !u.has_credentials()).then(|| u.authority().to_string())
}

/// The command of a helper string. `git` asks `git credential fill`, which
/// runs the helpers of the user's Git configuration. Any other string
/// follows Git's own rules: `!` starts a shell snippet, an absolute path is
/// used as written, and a name `x` is `git credential-x`.
fn command(helper: &str) -> Command {
    let mut c;
    if helper == "git" {
        c = Command::new(sys::program(OsStr::new("git")));
        // for a host that no helper knows, git prints that it may not
        // prompt: noise on every public download
        c.args(["credential", "fill"]).stderr(Stdio::null());
    } else {
        let line = match helper.strip_prefix('!') {
            Some(snippet) => format!("{snippet} get"),
            None if is_absolute_path(helper) => format!("{helper} get"),
            None => format!("git credential-{helper} get"),
        };
        c = Command::new(sys::program(OsStr::new("sh")));
        c.arg("-c").arg(line);
    }
    // an empty GIT_ASKPASS stops the search for an askpass program, and
    // then git may not use the terminal: no prompt in the middle of a run
    c.env("GIT_TERMINAL_PROMPT", "0").env("GIT_ASKPASS", "");
    c
}

/// Git's `is_absolute_path` (git-compat-util.h, compat/win32/path-utils.h):
/// a leading `/`, and on Windows also a leading `\` or a drive (`C:`).
fn is_absolute_path(helper: &str) -> bool {
    let b = helper.as_bytes();
    let drive = || b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
    match b.first() {
        Some(b'/') => true,
        Some(b'\\') => cfg!(windows),
        _ => cfg!(windows) && drive(),
    }
}

/// The helpers to ask for `protocol://host`, in order: those for every URL,
/// then those of a pattern with `*`, then those of the exact host. Git
/// takes the order of its config file, which a TOML table does not keep.
fn chain(s: &Settings, protocol: &str, host: &str) -> Vec<String> {
    let scoped = s.credential_helpers.iter();
    let mut scoped: Vec<_> = scoped
        .filter(|(pattern, _)| matches(pattern, protocol, host))
        .collect();
    scoped.sort_by_key(|(pattern, _)| !pattern.contains('*'));
    let scoped = scoped.into_iter().flat_map(|(_, h)| h);
    let mut chain = Vec::new();
    for helper in s.credential_helper.iter().chain(scoped) {
        match helper.is_empty() {
            true => chain.clear(),
            false => chain.push(helper.clone()),
        }
    }
    chain
}

/// Git's rule for `credential.<url>` (git-config(1), `http.<url>.*`): the
/// scheme and the port are equal, and each label of the host is equal to
/// that of the pattern, where `*` stands for any one label. A pattern with
/// a path matches nothing: iets asks for a host.
fn matches(pattern: &str, protocol: &str, host: &str) -> bool {
    let Some((scheme, rest)) = pattern.split_once("://") else {
        return false;
    };
    let port = |authority: &str| match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            (h.to_ascii_lowercase(), p.to_string())
        }
        _ => {
            let default = if protocol == "https" { "443" } else { "" };
            (authority.to_ascii_lowercase(), default.to_string())
        }
    };
    let (want, want_port) = port(rest.strip_suffix('/').unwrap_or(rest));
    let (have, have_port) = port(host);
    let labels = || want.split('.').zip(have.split('.'));
    scheme == protocol
        && !want.contains('/')
        && want_port == have_port
        && want.split('.').count() == have.split('.').count()
        && labels().all(|(w, h)| w == h || (w == "*" && !h.is_empty()))
}

/// What one helper says, and whether it said `quit`: then no other helper
/// is asked.
fn ask(helper: &str, protocol: &str, host: &str) -> (Option<Login>, bool) {
    let failed = |why: &dyn Display| {
        log::line(&format!(
            "warning: credential-helper '{helper}' gave nothing for '{protocol}://{host}': {why}"
        ));
        (None, false)
    };
    let mut child = match command(helper)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return failed(&e),
    };
    // the capability lets a helper answer with `authtype` and `credential`
    let request = format!("capability[]=authtype\nprotocol={protocol}\nhost={host}\n\n");
    // a helper that reads nothing closes its end; that is no error
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(request.as_bytes());
    }
    let out = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => return failed(&e),
    };
    if !out.status.success() {
        // `git credential fill` fails when no helper has the host
        return (None, false);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let quit = (text.split('\n').take_while(|l| !l.is_empty()))
        .any(|l| matches!(l, "quit=1" | "quit=true"));
    (answer(&text, now()), quit)
}

/// The login in a helper's output (git-credential(1), "INPUT/OUTPUT
/// FORMAT"): `key=value` lines up to an empty line. A password past its
/// `password_expiry_utc` counts as none, as in `git credential fill`.
fn answer(text: &str, now: u64) -> Option<Login> {
    let (mut user, mut password, mut expiry) = (None, None, None);
    let (mut authtype, mut credential) = (None, None);
    for line in text.split('\n') {
        if line.is_empty() {
            break;
        }
        match line.split_once('=') {
            Some(("username", v)) => user = Some(v),
            Some(("password", v)) => password = Some(v),
            Some(("password_expiry_utc", v)) => expiry = v.parse::<u64>().ok(),
            Some(("authtype", v)) => authtype = Some(v),
            Some(("credential", v)) => credential = Some(v),
            _ => {}
        }
    }
    if expiry.is_some_and(|at| at <= now) {
        return None;
    }
    let ready = authtype
        .zip(credential)
        .map(|(scheme, value)| format!("{scheme} {value}"));
    if ready.is_none() && password.is_none() {
        return None;
    }
    Some(Login {
        user: user.unwrap_or("").to_string(),
        password: password.unwrap_or("").to_string(),
        ready,
        expiry,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::env::Env;

    #[test]
    fn the_answer_of_a_helper() {
        let text = "protocol=https\nhost=github.com\nusername=x\npassword=p=q\n\npassword=late\n";
        let login = |user: &str, password: &str, expiry| {
            Some(Login {
                user: user.into(),
                password: password.into(),
                ready: None,
                expiry,
            })
        };
        assert_eq!(answer(text, 0), login("x", "p=q", None));
        assert_eq!(answer("password=p\n", 0), login("", "p", None));
        assert_eq!(answer("username=x\n", 0), None);
        assert_eq!(answer("", 0), None);
        let expiring = "username=x\npassword=p\npassword_expiry_utc=100\n";
        assert_eq!(answer(expiring, 99), login("x", "p", Some(100)));
        assert_eq!(answer(expiring, 100), None);
    }

    /// `authtype` with `credential` is the header as the helper made it,
    /// and needs no password.
    #[test]
    fn a_ready_credential_is_the_header() {
        let l = answer("authtype=Bearer\ncredential=abc\n", 0).unwrap();
        assert_eq!(l.header(|_| unreachable!()), "Bearer abc");
        let l = answer("username=u\npassword=p\nauthtype=Bearer\n", 0).unwrap();
        assert_eq!(l.header(|p| format!("token {p}")), "token p");
        assert_eq!(answer("authtype=Bearer\n", 0), None);
    }

    #[test]
    fn only_an_https_url_without_a_user_asks() {
        let some = |host: &str| Some(host.to_string());
        assert_eq!(host("https://github.com/o/r"), some("github.com"));
        assert_eq!(
            host("https://git.example:8443/x?y"),
            some("git.example:8443")
        );
        assert_eq!(host("https://github.com:443/o/r"), some("github.com"));
        assert_eq!(host("http://github.com/o/r"), None);
        assert_eq!(host("https://u@github.com/o/r"), None);
        assert_eq!(host("https://:p@github.com/o/r"), None);
        assert_eq!(host("nonsense"), None);
        // the request goes to the host the parser names
        assert_eq!(host("https://Git%48ub.com/o/r"), some("github.com"));
        assert_eq!(host("https://a.example\\@b.example/"), some("a.example"));
    }

    #[test]
    fn a_helper_string_follows_the_rules_of_git() {
        let line = |helper: &str| {
            let c = command(helper);
            c.get_args().last().unwrap().to_str().unwrap().to_string()
        };
        assert_eq!(line("git"), "fill");
        assert_eq!(line("!f() { :; }; f"), "f() { :; }; f get");
        assert_eq!(line("/opt/bin/helper"), "/opt/bin/helper get");
        assert_eq!(line("store"), "git credential-store get");
        assert_eq!(line("c"), "git credential-c get");
        let windows_only = [
            ("C:/tools/helper.exe", "C:/tools/helper.exe get"),
            ("c:\\tools\\helper.exe", "c:\\tools\\helper.exe get"),
            ("\\tools\\helper.exe", "\\tools\\helper.exe get"),
        ];
        for (helper, direct) in windows_only {
            let want = match cfg!(windows) {
                true => direct.to_string(),
                false => format!("git credential-{helper} get"),
            };
            assert_eq!(line(helper), want);
        }
    }

    fn with_helper(helper: &str) -> Arc<Session> {
        let session = Session::with_env(Env::isolated());
        session.use_settings(Settings {
            credential_helper: vec![helper.into()],
            ..Settings::default()
        });
        session
    }

    /// The helper gets `get`, the protocol and the host, and its answer
    /// becomes Basic credentials. A caller's own header wins.
    #[test]
    fn a_shell_helper_is_asked_for_the_host() {
        let helper = "!f() { test \"$1\" = get || exit 1; \
                      grep -qx host=one.example || exit 0; \
                      echo username=me; echo password=s3cret; }; f";
        let session = with_helper(helper);
        let _entered = session.enter();
        let basic = format!("Basic {}", hash::base64_encode(b"me:s3cret"));
        assert_eq!(
            authorization("https://one.example/a", &[]),
            Some(("Authorization".into(), basic))
        );
        assert_eq!(authorization("https://two.example/a", &[]), None);
        assert_eq!(authorization("http://one.example/a", &[]), None);
        let mine = [("authorization".to_string(), "token mine".to_string())];
        assert_eq!(authorization("https://one.example/a", &mine), None);
    }

    /// A `grpc://` builder asks with its own protocol, and a password that
    /// is about to expire is asked for again.
    #[test]
    fn the_protocol_is_in_the_question_and_an_old_password_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("count");
        let helper = format!(
            "!f() {{ grep -qx protocol=grpc || exit 0; echo x >> {count}; \
             echo password=t$(wc -l < {count} | tr -d ' '); \
             echo password_expiry_utc=$(($(date +%s) + 30)); }}; f",
            count = sys::shell_word(&count)
        );
        let session = with_helper(&helper);
        let _entered = session.enter();
        assert_eq!(login("https", "farm.example:50051"), None);
        let password = |l: Option<Login>| l.map(|l| l.password);
        let first = password(login("grpc", "farm.example:50051"));
        assert_eq!(first.as_deref(), Some("t1"));
        let second = password(login("grpc", "farm.example:50051"));
        assert_eq!(second.as_deref(), Some("t2"));
    }

    /// A question with a line break or a NUL never reaches a helper.
    #[test]
    fn a_line_break_or_a_nul_asks_no_helper() {
        let dir = tempfile::tempdir().unwrap();
        let asked = dir.path().join("asked");
        let asked_word = sys::shell_word(&asked);
        let helper = format!("!f() {{ touch {asked_word}; echo password=p; }}; f");
        let session = with_helper(&helper);
        let _entered = session.enter();
        for host in [
            "github.com\n\nhost=attacker.example",
            "a.example\r",
            "a\0.example",
        ] {
            assert_eq!(login("https", host), None);
        }
        assert_eq!(login("https\nhost=b.example", "a.example"), None);
        // the URL parser drops the line break, for the request too
        let url = "https://github.com\n.attacker.example/a";
        let parsed = Some("github.com.attacker.example".to_string());
        assert_eq!(super::host(url), parsed);
        assert!(!asked.exists());
        assert!(login("https", "a.example").is_some());
        assert!(asked.exists());
    }

    #[test]
    fn a_pattern_matches_as_in_git() {
        assert!(matches("https://github.com", "https", "github.com"));
        assert!(matches("https://GitHub.com/", "https", "github.com:443"));
        assert!(matches("https://*.example.com", "https", "a.example.com"));
        assert!(!matches(
            "https://*.example.com",
            "https",
            "a.b.example.com"
        ));
        assert!(!matches("https://*.example.com", "https", "example.com"));
        assert!(matches(
            "https://git.*.example.com",
            "https",
            "git.team.example.com"
        ));
        assert!(!matches(
            "https://git.*.example.com",
            "https",
            "git.example.com"
        ));
        assert!(!matches("https://*.example.com", "https", ".example.com"));
        assert!(!matches("https://github.com", "https", "api.github.com"));
        assert!(!matches("https://github.com", "grpc", "github.com"));
        assert!(!matches("https://github.com:8443", "https", "github.com"));
        assert!(matches(
            "grpc://farm.example:50051",
            "grpc",
            "farm.example:50051"
        ));
        assert!(!matches(
            "grpc://farm.example",
            "grpc",
            "farm.example:50051"
        ));
        assert!(!matches("https://github.com/org", "https", "github.com"));
        assert!(!matches("github.com", "https", "github.com"));
    }

    /// The helpers for every URL come first, a matching pattern adds its
    /// own, and an empty string drops what came before it.
    #[test]
    fn the_chain_of_a_host() {
        let s = Settings {
            credential_helper: vec!["git".into()],
            credential_helpers: vec![
                (
                    "grpc://farm.example:1".into(),
                    vec![String::new(), "farm".into()],
                ),
                ("https://a.example.com".into(), vec!["exact".into()]),
                ("https://*.example.com".into(), vec!["wild".into()]),
            ],
            ..Settings::default()
        };
        assert_eq!(chain(&s, "https", "github.com"), ["git"]);
        assert_eq!(
            chain(&s, "https", "a.example.com"),
            ["git", "wild", "exact"]
        );
        assert_eq!(chain(&s, "grpc", "farm.example:1"), ["farm"]);
        assert!(chain(&Settings::default(), "https", "github.com").is_empty());
    }

    /// The first helper that has a login ends the chain, and so does
    /// `quit`.
    #[test]
    fn the_chain_stops_at_a_login_or_at_quit() {
        let none = "!true";
        let quit = "!echo quit=1; true";
        let one = "!echo password=one; true";
        let two = "!echo password=two; true";
        let password = |chain: &[&str]| {
            let session = Session::with_env(Env::isolated());
            session.use_settings(Settings {
                credential_helper: chain.iter().map(|h| h.to_string()).collect(),
                ..Settings::default()
            });
            let _entered = session.enter();
            login("https", "chain.example").map(|l| l.password)
        };
        assert_eq!(password(&[none, one, two]).as_deref(), Some("one"));
        assert_eq!(password(&[quit, one]), None);
    }

    /// A helper that fails at the renewal does not take away the password
    /// that is still good.
    #[test]
    fn a_failed_renewal_keeps_the_live_password() {
        let dir = tempfile::tempdir().unwrap();
        let once = dir.path().join("once");
        let helper = format!(
            "!f() {{ test -e {once} && exit 0; touch {once}; echo password=first; \
             echo password_expiry_utc=$(($(date +%s) + 30)); }}; f",
            once = sys::shell_word(&once)
        );
        let session = with_helper(&helper);
        let _entered = session.enter();
        let password = || login("https", "renew.example").map(|l| l.password);
        assert_eq!(password().as_deref(), Some("first"));
        assert_eq!(password().as_deref(), Some("first"));
    }

    /// A host that had a login is asked again after a renewal that gave
    /// nothing, also when the old password is dead.
    #[test]
    fn a_host_that_had_a_login_is_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        let once = dir.path().join("once");
        let helper = format!(
            "!f() {{ test -e {once} && echo password=back; touch {once}; }}; f",
            once = sys::shell_word(&once)
        );
        let session = with_helper(&helper);
        let _entered = session.enter();
        let dead = Login {
            user: String::new(),
            password: "dead".into(),
            ready: None,
            expiry: Some(1),
        };
        let key = (
            vec![helper],
            "https".to_string(),
            "back.example".to_string(),
        );
        let mut answers = ANSWERS.lock().unwrap();
        answers.get_or_insert_default().insert(key, Some(dead));
        drop(answers);
        let password = || login("https", "back.example").map(|l| l.password);
        assert_eq!(password(), None);
        assert_eq!(password().as_deref(), Some("back"));
    }

    /// A helper that is slow for one host does not hold up another host.
    #[test]
    fn a_slow_helper_blocks_only_its_own_host() {
        let dir = tempfile::tempdir().unwrap();
        let (started, seen) = (dir.path().join("started"), dir.path().join("seen"));
        let helper = format!(
            "!f() {{ if grep -qx host=slow.example; then touch {started}; i=0; \
             while test $i -lt 50 && ! test -e {seen}; do sleep 0.1; i=$((i+1)); done; \
             test -e {seen} && echo password=ok; else touch {seen}; fi; }}; f",
            started = sys::shell_word(&started),
            seen = sys::shell_word(&seen)
        );
        let session = with_helper(&helper);
        let slow = thread::spawn({
            let session = session.clone();
            move || {
                let _entered = session.enter();
                login("https", "slow.example").map(|l| l.password)
            }
        });
        while !started.exists() && !slow.is_finished() {
            thread::sleep(Duration::from_millis(10));
        }
        let _entered = session.enter();
        assert_eq!(login("https", "fast.example"), None);
        assert_eq!(slow.join().unwrap().as_deref(), Some("ok"));
    }

    /// Callers that wait while the chain runs take its answer, also one that
    /// is not fresh: a password that expires within the margin, or the old
    /// password after a renewal that gave nothing. A later call asks again.
    #[test]
    fn callers_that_wait_take_the_answer_of_the_run() {
        for renews in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (count, go) = (dir.path().join("count"), dir.path().join("go"));
            let answer = match renews {
                true => format!(
                    "echo password=t$(wc -l < {} | tr -d ' '); \
                     echo password_expiry_utc=$(($(date +%s) + 30))",
                    sys::shell_word(&count)
                ),
                false => "true".into(),
            };
            let helper = format!(
                "!f() {{ echo x >> {count}; i=0; \
                 while test $i -lt 100 && ! test -e {go}; do sleep 0.1; i=$((i+1)); done; \
                 {answer}; }}; f",
                count = sys::shell_word(&count),
                go = sys::shell_word(&go)
            );
            let session = with_helper(&helper);
            let host = "share.example";
            let key = (vec![helper], "https".to_string(), host.to_string());
            if !renews {
                let old = Login {
                    user: String::new(),
                    password: "old".into(),
                    ready: None,
                    expiry: Some(now() + 30),
                };
                let mut answers = ANSWERS.lock().unwrap();
                answers
                    .get_or_insert_default()
                    .insert(key.clone(), Some(old));
            }
            let callers: Vec<_> = (0..3)
                .map(|_| {
                    let session = session.clone();
                    thread::spawn(move || {
                        let _entered = session.enter();
                        login("https", host).map(|l| l.password)
                    })
                })
                .collect();
            // the map holds one reference, and each caller one
            let in_login = || {
                let asking = ASKING.lock().unwrap();
                let of_key = asking.as_ref().and_then(|a| a.get(&key));
                of_key.map_or(0, |a| Arc::strong_count(a) - 1)
            };
            while in_login() < 3 && !callers.iter().any(|c| c.is_finished()) {
                thread::sleep(Duration::from_millis(10));
            }
            fs::write(&go, "").unwrap();
            let got: Vec<_> = callers.into_iter().map(|c| c.join().unwrap()).collect();
            let runs = || fs::read_to_string(&count).unwrap().lines().count();
            let first = if renews { "t1" } else { "old" };
            assert_eq!(got, vec![Some(first.to_string()); 3]);
            assert_eq!(runs(), 1);
            let _entered = session.enter();
            let later = login("https", host).map(|l| l.password);
            assert_eq!(later.as_deref(), Some(if renews { "t2" } else { "old" }));
            assert_eq!(runs(), 2);
        }
    }

    #[test]
    fn without_the_setting_nothing_runs() {
        let session = Session::with_env(Env::isolated());
        let _entered = session.enter();
        assert_eq!(login("https", "one.example"), None);
    }
}
