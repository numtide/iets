//! The `netrc-file` setting: filetransfer.cc hands it to libcurl as
//! `CURLOPT_NETRC_FILE` with `CURL_NETRC_OPTIONAL`, so a request without
//! credentials of its own sends the login and password of its host's entry
//! as Basic credentials. A missing file is no error. Unlike libcurl, iets
//! sends them over HTTPS only: a plain `http://` URL would carry them in
//! the clear.
//!
//! The file is read as libcurl's lib/netrc.c reads the common cases: the
//! first entry that applies wins, a `machine` naming the host or a
//! `default`; keywords in any case; a line that starts with `#` is a
//! comment; `account` and `macdef` bodies are skipped. Not read: quoted
//! values, and the user of a URL picking its entry (such a URL takes
//! nothing from the netrc).

use std::fs;

use crate::config;
use crate::session::Session;
use crate::source::nix_conf;
use crate::store::hash;

/// The `Authorization` header the netrc gives `url`: none when the caller
/// sent one, the URL is not `https` or carries its own `user:password`, or
/// no entry matches.
pub(super) fn authorization(url: &str, headers: &[(String, String)]) -> Option<(String, String)> {
    if headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
    {
        return None;
    }
    let host = host(url)?;
    let session = Session::current();
    let file = match nix_conf(&session).str("netrc-file") {
        Some(path) => path.into(),
        None => config::conf_dir().join("netrc"),
    };
    let text = fs::read_to_string(file).ok()?;
    let (login, password) = lookup(&text, host)?;
    let basic = hash::base64_encode(format!("{login}:{password}").as_bytes());
    Some(("Authorization".into(), format!("Basic {basic}")))
}

/// The host of an `https` URL that names no user.
fn host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    if authority.contains('@') {
        return None;
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => Some(host),
        _ => Some(authority),
    }
}

/// The login and password of the first entry in `text` that applies to
/// `host` and has either.
fn lookup<'a>(text: &'a str, host: &str) -> Option<(&'a str, &'a str)> {
    let mut tokens = Tokens {
        rest: text,
        line_start: true,
    };
    // (applies to host, login, password) of each entry so far
    let mut entries: Vec<(bool, Option<&str>, Option<&str>)> = Vec::new();
    while let Some(token) = tokens.next() {
        let keyword = |k: &str| token.eq_ignore_ascii_case(k);
        let entry = entries.last_mut();
        match entry {
            _ if keyword("machine") => {
                let applies = tokens.next().is_some_and(|m| m.eq_ignore_ascii_case(host));
                entries.push((applies, None, None));
            }
            _ if keyword("default") => entries.push((true, None, None)),
            Some((_, login, _)) if keyword("login") => *login = tokens.next(),
            Some((_, _, password)) if keyword("password") => *password = tokens.next(),
            _ if keyword("account") => {
                tokens.next();
            }
            _ if keyword("macdef") => tokens.skip_macro(),
            _ => {}
        }
    }
    entries
        .into_iter()
        .find(|&(applies, login, password)| applies && (login.is_some() || password.is_some()))
        .map(|(_, login, password)| (login.unwrap_or(""), password.unwrap_or("")))
}

/// The words of a netrc, between spaces, tabs and line breaks.
struct Tokens<'a> {
    rest: &'a str,
    /// whether `rest` starts a line, where a `#` starts a comment
    line_start: bool,
}

impl Tokens<'_> {
    /// Past a `macdef` line and the body that runs to the first empty line.
    fn skip_macro(&mut self) {
        let mut lines = self.rest.split_inclusive('\n');
        let mut skipped = lines.next().map_or(0, str::len);
        for line in lines {
            skipped += line.len();
            if line.trim().is_empty() {
                break;
            }
        }
        self.rest = &self.rest[skipped..];
        self.line_start = true;
    }
}

impl<'a> Iterator for Tokens<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        loop {
            let trimmed = self.rest.trim_start_matches([' ', '\t']);
            if let Some(after) = trimmed.strip_prefix(['\r', '\n']) {
                (self.rest, self.line_start) = (after, true);
                continue;
            }
            if self.line_start && trimmed.starts_with('#') {
                self.rest = trimmed.split_once('\n').map_or("", |(_, after)| after);
                continue;
            }
            if trimmed.is_empty() {
                return None;
            }
            let end = trimmed
                .find([' ', '\t', '\r', '\n'])
                .unwrap_or(trimmed.len());
            let (token, rest) = trimmed.split_at(end);
            (self.rest, self.line_start) = (rest, false);
            return Some(token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Env;

    #[test]
    fn the_first_entry_for_the_host() {
        let text = "\
# GitHub, for the API and for LFS
machine github.com login oauth2 password ghs_one
machine github.com login other password ghs_two

macdef init
machine github.com login macro password nope

MACHINE gitlab.example
  Login me
  PASSWORD pw
default login anonymous password guest
";
        assert_eq!(lookup(text, "github.com"), Some(("oauth2", "ghs_one")));
        assert_eq!(lookup(text, "GitLab.Example"), Some(("me", "pw")));
        let elsewhere = lookup(text, "elsewhere.example");
        assert_eq!(elsewhere, Some(("anonymous", "guest")));
        assert_eq!(lookup("", "a"), None);
    }

    /// As in netrc.c: entries apply in file order, `default` included, and
    /// one needs a login or a password.
    #[test]
    fn entries_apply_in_order() {
        let text = "default login d password pd\nmachine a login u password p\n";
        assert_eq!(lookup(text, "a"), Some(("d", "pd")));
        let text = "machine a account x\nmachine a login u\n";
        assert_eq!(lookup(text, "a"), Some(("u", "")));
        assert_eq!(lookup("machine a password p", "a"), Some(("", "p")));
    }

    /// Only a line that starts with `#` is a comment.
    #[test]
    fn a_comment_is_a_whole_line() {
        let text = "  # machine a login no password no\nmachine a login u password #p\n";
        assert_eq!(lookup(text, "a"), Some(("u", "#p")));
        let text = "machine a.example login alice password #a-secret\n\
                    machine b.example login bob password b-secret\n";
        assert_eq!(lookup(text, "a.example"), Some(("alice", "#a-secret")));
        assert_eq!(lookup(text, "b.example"), Some(("bob", "b-secret")));
    }

    /// Words end where netrc.c's do, at a space, tab or line break: other
    /// whitespace, such as a form feed, is part of the word.
    #[test]
    fn other_whitespace_is_part_of_a_word() {
        let text = "machine a login u password p\u{c}\u{a0}\nmachine b login v password q";
        assert_eq!(lookup(text, "a"), Some(("u", "p\u{c}\u{a0}")));
        assert_eq!(lookup(text, "b"), Some(("v", "q")));
    }

    #[test]
    fn only_an_https_url_without_a_user_takes_from_the_netrc() {
        let github = Some("github.com");
        assert_eq!(host("https://github.com/o/r.git/info/lfs"), github);
        assert_eq!(host("https://github.com:443/x?y"), github);
        assert_eq!(host("http://github.com/o/r"), None);
        assert_eq!(host("https://u:p@github.com/o/r"), None);
        assert_eq!(host("file:///etc/nix/netrc"), None);
    }

    /// From `netrc-file`, to a request that has no `Authorization` of its
    /// own.
    #[test]
    fn the_netrc_file_gives_the_header() {
        let dir = tempfile::tempdir().unwrap();
        let netrc = dir.path().join("netrc");
        fs::write(&netrc, "machine github.com login oauth2 password s3cret\n").unwrap();
        let config = format!("netrc-file = {}", netrc.display());
        let session = Session::with_env(Env::isolated().with([("NIX_CONFIG", config)]));
        let _entered = session.enter();
        let url = "https://github.com/o/r.git/info/lfs/objects/batch";
        let basic = format!("Basic {}", hash::base64_encode(b"oauth2:s3cret"));
        assert_eq!(
            authorization(url, &[]),
            Some(("Authorization".into(), basic))
        );
        let mine = [("authorization".to_string(), "token mine".to_string())];
        assert_eq!(authorization(url, &mine), None);
        assert_eq!(authorization("http://github.com/o/r", &[]), None);
    }
}
