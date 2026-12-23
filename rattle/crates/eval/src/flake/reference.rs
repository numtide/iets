//! Flake references: `github:OWNER/REPO`, `path:/DIR`, `git+https://…`, `nixpkgs/BRANCH` and the like.
//!
//! The sources in Nix are flakeref.cc, url.cc, and `inputFromURL` and `toURL` in each file of libfetchers.

use std::collections::BTreeMap;
use std::fmt::Write;

use crate::flake::branch::is_branch_name;
use crate::hash::{revision_digest, sha1_digest};
use crate::json::write_string;
use crate::settings::warn;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Attr {
    Text(String),
    Int(u64),
    Flag(bool),
}

/// What Nix calls the attributes of an input.
pub type Attrs = BTreeMap<String, Attr>;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Refused {
    /// Nix refuses it, too.
    Wrong(String),
    Unsupported(String),
}

type Result<T> = std::result::Result<T, Refused>;

fn wrong<T>(msg: String) -> Result<T> {
    Err(Refused::Wrong(msg))
}

fn unsupported<T>(what: String) -> Result<T> {
    Err(Refused::Unsupported(what))
}

pub fn text_attr<'a>(attrs: &'a Attrs, name: &str) -> Option<&'a str> {
    match attrs.get(name) {
        Some(Attr::Text(text)) => Some(text),
        _ => None,
    }
}

fn text(text: &str) -> Attr {
    Attr::Text(text.to_string())
}

#[derive(Default)]
pub struct Reference {
    pub input: Attrs,
    /// The folder of the flake in its source tree, or an empty text.
    pub dir: String,
    /// What comes after `#`.
    pub fragment: String,
    /// It is a path without a scheme.
    pub bare: bool,
    /// The parameters of such a path.
    query: BTreeMap<String, String>,
}

impl Reference {
    /// Puts a local Git repository in place of a path. The flake is in the folder `dir` of it.
    pub fn set_repository(&mut self, root: &str, dir: &str, is_shallow: bool) {
        self.dir = dir.to_string();
        let mut url = Url::new("git+file", root.split('/').map(String::from).collect());
        url.authority = Some(String::new());
        url.query = std::mem::take(&mut self.query);
        if is_shallow {
            url.query.insert("shallow".into(), "1".into());
        }
        self.input = git_attrs(url);
    }

    /// A path without a scheme that is in no repository takes its parameters.
    pub fn take_parameters(&mut self) -> Result<()> {
        if self.bare {
            let path = text_attr(&self.input, "path").unwrap_or_default().to_string();
            self.input = path_input(path, &std::mem::take(&mut self.query), Some(""))?;
        }
        Ok(())
    }

    pub fn text(&self) -> String {
        let mut input = self.input.clone();
        if !self.dir.is_empty() {
            input.insert("dir".into(), Attr::Text(self.dir.clone()));
        }
        to_text(input).unwrap_or_default()
    }
}

#[derive(Default)]
struct Url {
    scheme: String,
    /// `USER@HOST:PORT`
    authority: Option<String>,
    path: Vec<String>,
    query: BTreeMap<String, String>,
    fragment: String,
}

fn is_unreserved(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"-._~".contains(&c)
}

fn encode(part: &str, keep: &str, out: &mut String) {
    for c in part.bytes() {
        if is_unreserved(c) || keep.as_bytes().contains(&c) {
            out.push(c as char);
        } else {
            let _ = write!(out, "%{c:02X}");
        }
    }
}

fn decode(part: &str) -> Result<String> {
    let mut pieces = part.split('%');
    let mut out = pieces.next().unwrap_or("").as_bytes().to_vec();
    for piece in pieces {
        let Some(c) = piece.get(..2).and_then(|digits| u8::from_str_radix(digits, 16).ok()) else {
            return wrong(format!("invalid percent-encoding in '{part}'"));
        };
        out.push(c);
        out.extend_from_slice(&piece.as_bytes()[2..]);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// What Nix allows after the `?` of an URL.
const IN_QUERY: &str = "?[] \"";

/// Whether a part of an URL has only characters that need no code. `more` are those of this part alone.
fn is_encoded(part: &str, more: &str) -> bool {
    let is_plain = |c: u8| is_unreserved(c) || b"/:@!$&'()*+,;=%".contains(&c) || more.as_bytes().contains(&c);
    part.bytes().all(is_plain) && decode(part).is_ok()
}

/// The first one of two parameters wins.
fn decode_query(query: &str) -> Result<BTreeMap<String, String>> {
    if !is_encoded(query, IN_QUERY) {
        return wrong(format!("invalid URI query '{query}': leftover"));
    }
    let mut parameters = BTreeMap::new();
    for part in query.split('&').filter(|_| !query.is_empty()) {
        let Some((name, value)) = part.split_once('=') else {
            let part = part.replace(' ', "%20").replace('"', "%22");
            warn(&format!("dubious URI query '{part}' is missing equal sign '=', ignoring"));
            continue;
        };
        parameters.entry(decode(name)?).or_insert(decode(value)?);
    }
    Ok(parameters)
}

/// `git+https` is an application and a transport.
fn split_scheme(scheme: &str) -> (Option<&str>, &str) {
    scheme.split_once('+').map_or((None, scheme), |(application, transport)| (Some(application), transport))
}

fn is_scheme(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text.bytes().all(|c| c.is_ascii_alphanumeric() || b"+-.".contains(&c))
}

/// Whether Nix reads a flake reference as an URL and not as a path. It allows some more characters after `?` and `#`.
fn is_url(text: &str) -> bool {
    text.split_once(':').is_some_and(|(scheme, rest)| is_scheme(scheme) && has_url_characters(rest, IN_QUERY, "? \"^"))
}

/// `rest` comes after the scheme, `in_query` and `in_fragment` are the characters that only these parts can have.
fn has_url_characters(rest: &str, in_query: &str, in_fragment: &str) -> bool {
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let path = rest.strip_prefix("//").map_or(rest, |rest| &rest[rest.find('/').unwrap_or(rest.len())..]);
    is_encoded(path, "") && is_encoded(query, in_query) && is_encoded(fragment, in_fragment)
}

impl Url {
    fn new(scheme: &str, path: Vec<String>) -> Url {
        Url { scheme: scheme.to_string(), path, ..Url::default() }
    }

    fn parse(url: &str) -> Result<Url> {
        let rest = url.split_once(':').filter(|parts| is_scheme(parts.0)).map_or(url, |parts| parts.1);
        if !has_url_characters(rest, "?[]", "?") {
            let why = if decode(url).is_err() { "mismatch" } else { "leftover" };
            return wrong(format!("'{url}' is not a valid URL: {why}"));
        }
        Url::read(url)
    }

    fn read(url: &str) -> Result<Url> {
        let Some((scheme, rest)) = url.split_once(':').filter(|parts| is_scheme(parts.0)) else {
            if url.contains(':') {
                return unsupported(format!("URL '{url}'"));
            }
            return wrong(format!("'{url}' doesn't have a scheme"));
        };
        let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, mut path) = match rest.strip_prefix("//") {
            Some(rest) => {
                let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
                (Some(checked_authority(authority)?), path)
            }
            None => (None, rest),
        };
        if path.is_empty() && split_scheme(scheme).1 == "file" {
            path = "/";
        }
        Ok(Url {
            scheme: scheme.to_string(),
            authority,
            path: path.split('/').map(decode).collect::<Result<_>>()?,
            query: decode_query(query)?,
            fragment: decode(fragment)?,
        })
    }

    fn text(&self) -> String {
        let mut out = format!("{}:", self.scheme);
        if let Some(authority) = &self.authority {
            out.push_str("//");
            out.push_str(authority);
        }
        for (i, part) in self.path.iter().enumerate() {
            if i > 0 {
                out.push('/');
            }
            encode(part, ":@", &mut out);
        }
        for (i, (name, value)) in self.query.iter().enumerate() {
            out.push(if i == 0 { '?' } else { '&' });
            encode(name, ":@/?", &mut out);
            out.push('=');
            encode(value, ":@/?", &mut out);
        }
        if !self.fragment.is_empty() {
            out.push('#');
            encode(&self.fragment, "", &mut out);
        }
        out
    }

    fn parts(&self) -> Vec<&str> {
        self.path.iter().map(String::as_str).filter(|part| !part.is_empty()).collect()
    }
}

/// An authority with characters that need no code, and with its port as Nix writes it.
fn checked_authority(authority: &str) -> Result<String> {
    let (user, host_and_port) = authority.rsplit_once('@').map_or((None, authority), |(user, rest)| (Some(user), rest));
    let (host, port) = host_and_port.split_once(':').unwrap_or((host_and_port, ""));
    let number = port.parse::<u16>().unwrap_or(0);
    let is_plain = authority.bytes().all(|c| is_unreserved(c) || c == b':' || c == b'@');
    if !is_plain || (number == 0) != port.is_empty() {
        return unsupported(format!("URL authority '{authority}'"));
    }
    let user = user.map(|user| format!("{user}@")).unwrap_or_default();
    let port = if number == 0 { String::new() } else { format!(":{number}") };
    Ok(format!("{user}{host}{port}"))
}

fn without_double_slashes(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if c != '/' || !out.ends_with('/') {
            out.push(c);
        }
    }
    out
}

fn is_revision(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|c| c.is_ascii_hexdigit())
}

fn is_flake_id(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_alphabetic())
        && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn checked_id(id: String) -> Result<String> {
    if is_flake_id(&id) { Ok(id) } else { wrong(format!("'{id}' is not a valid flake ID")) }
}

/// `ID[/BRANCH-OR-REVISION]`, which Nix looks up in its registry.
fn is_indirect(place: &str) -> bool {
    let (id, rest) = place.split_once('/').map_or((place, None), |(id, rest)| (id, Some(rest)));
    let starts_well = |rest: &str| rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '@');
    let is_rest_char = |c: char| c.is_ascii_alphanumeric() || "_./@+-".contains(c);
    is_flake_id(id) && rest.is_none_or(|rest| starts_well(rest) && rest.chars().all(is_rest_char))
}

/// `IndirectInputScheme::inputFromURL`. `shown` is the URL.
fn indirect_input(parts: &[&str], shown: &str) -> Result<Attrs> {
    let is_not = |part: &str, what: &str| wrong(format!("in flake URL '{shown}', '{part}' is not a {what}"));
    let (branch, revision) = match *parts {
        [_] => (None, None),
        [_, revision] if is_revision(revision) => (None, Some(revision)),
        [_, branch] if is_branch_name(branch) => (Some(branch), None),
        [_, other] => return is_not(other, "commit hash or branch/tag name"),
        [_, branch, _] if !is_branch_name(branch) => return is_not(branch, "branch/tag name"),
        [_, _, revision] if !is_revision(revision) => return is_not(revision, "commit hash"),
        [_, branch, revision] => (Some(branch), Some(revision)),
        _ => return wrong(format!("GitHub URL '{shown}' is invalid")),
    };
    let mut input =
        Attrs::from([("type".into(), text("indirect")), ("id".into(), Attr::Text(checked_id(parts[0].to_string())?))]);
    if let Some(branch) = branch {
        input.insert("ref".into(), text(branch));
    }
    if let Some(revision) = revision {
        input.insert("rev".into(), Attr::Text(revision.to_lowercase()));
    }
    Ok(input)
}

/// A parameter as an attribute. A number that is none gives nothing.
fn attr_of_parameter(name: &str, value: &str) -> Option<Attr> {
    match name {
        "revCount" | "lastModified" => value.parse().ok().map(Attr::Int),
        _ => Some(text(value)),
    }
}

/// `authority` is for the URL in an error message.
fn path_input(path: String, query: &BTreeMap<String, String>, authority: Option<&str>) -> Result<Attrs> {
    let shown = || {
        let mut url = Url::new("path", path.split('/').map(String::from).collect());
        (url.authority, url.query) = (authority.map(String::from), query.clone());
        url.text()
    };
    let mut input = Attrs::from([("type".into(), text("path")), ("path".into(), Attr::Text(path.clone()))]);
    for (name, value) in query {
        if !["rev", "narHash", "revCount", "lastModified"].contains(&&**name) {
            return wrong(format!("path URL '{}' has unsupported parameter '{name}'", shown()));
        }
        let Some(value) = attr_of_parameter(name, value) else {
            return wrong(format!("path URL '{}' has invalid parameter '{name}'", shown()));
        };
        input.insert(name.clone(), value);
    }
    Ok(input)
}

const ARCHIVES: [&str; 7] = [".zip", ".tar", ".tgz", ".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"];

/// A file or an archive. `Curl` in tarball.cc.
fn curl_input(mut url: Url, is_flake: bool) -> Attrs {
    let scheme = std::mem::take(&mut url.scheme);
    let (application, transport) = split_scheme(&scheme);
    let is_archive = |name: &String| ARCHIVES.iter().any(|end| name.ends_with(end));
    let is_file = match application {
        Some(application) => application == "file",
        None => !is_flake && !url.path.last().is_some_and(is_archive),
    };
    let mut input = Attrs::from([("type".into(), text(if is_file { "file" } else { "tarball" }))]);
    for name in ["narHash", "rev", "revCount", "lastModified"] {
        if let Some(value) = url.query.get(name).and_then(|value| attr_of_parameter(name, value)) {
            input.insert(name.into(), value);
        }
    }
    let known = ["url", "narHash", "name", "unpack", "rev", "revCount", "lastModified"];
    url.query.retain(|name, _| !known.contains(&&**name));
    url.scheme = transport.to_string();
    input.insert("url".into(), Attr::Text(url.text()));
    input
}

fn git_input(url: Url) -> Result<Attrs> {
    let input = git_attrs(url);
    check_git(&input)?;
    Ok(input)
}

fn check_git(input: &Attrs) -> Result<()> {
    match text_attr(input, "ref") {
        Some(branch) if !is_branch_name(branch) => wrong(format!("invalid Git branch/tag name '{branch}'")),
        _ => Ok(()),
    }
}

fn git_attrs(mut url: Url) -> Attrs {
    let mut input = Attrs::from([("type".into(), text("git"))]);
    for (name, value) in std::mem::take(&mut url.query) {
        match &*name {
            "shallow" | "submodules" | "lfs" | "exportIgnore" | "allRefs" | "verifyCommit" => {
                input.insert(name, Attr::Flag(value == "1"));
            }
            "rev" | "ref" | "keytype" | "publicKey" | "publicKeys" => {
                input.insert(name, Attr::Text(value));
            }
            _ => {
                url.query.insert(name, value);
            }
        }
    }
    url.scheme = split_scheme(&url.scheme).1.to_string();
    input.insert("url".into(), Attr::Text(url.text()));
    input
}

/// GitHub, GitLab and SourceHut. `GitArchiveInputScheme` in github.cc.
fn forge_input(url: &Url) -> Result<Attrs> {
    let parts = url.parts();
    let shown = url.text();
    let [owner, repository, rest @ ..] = &parts[..] else {
        return wrong(format!("URL '{shown}' is invalid"));
    };
    let mut input = Attrs::from([
        ("type".into(), text(&url.scheme)),
        ("owner".into(), text(owner)),
        ("repo".into(), text(repository)),
    ]);
    match rest {
        [] => {}
        [revision] if is_revision(revision) => drop(input.insert("rev".into(), text(revision))),
        _ => drop(input.insert("ref".into(), Attr::Text(rest.join("/")))),
    }
    for (name, value) in &url.query {
        if !["rev", "ref", "host", "narHash"].contains(&&**name) {
            return wrong(format!("URL '{shown}' contains unknown parameter '{name}'"));
        }
        if input.insert(name.clone(), text(value)).is_some() {
            let what = if name == "rev" { "commit hashes" } else { "branch/tag names" };
            return wrong(format!("URL '{shown}' contains multiple {what}"));
        }
    }
    check_forge(&input)?;
    Ok(input)
}

/// `attrsToJSON`
fn json_of(input: &Attrs) -> String {
    let mut out = b"{".to_vec();
    for (name, value) in input {
        if out.len() > 1 {
            out.push(b',');
        }
        write_string(name.as_bytes(), &mut out);
        out.push(b':');
        match value {
            Attr::Text(text) => drop(write_string(text.as_bytes(), &mut out)),
            Attr::Int(number) => out.extend_from_slice(number.to_string().as_bytes()),
            Attr::Flag(flag) => out.extend_from_slice(flag.to_string().as_bytes()),
        }
    }
    out.push(b'}');
    String::from_utf8_lossy(&out).into_owned()
}

/// `allowedAttrs` of each input scheme.
fn attributes_of(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "github" | "gitlab" | "sourcehut" => {
            &["owner", "repo", "ref", "rev", "narHash", "lastModified", "host", "treeHash"]
        }
        "git" => &[
            "url",
            "ref",
            "rev",
            "shallow",
            "submodules",
            "lfs",
            "exportIgnore",
            "lastModified",
            "revCount",
            "narHash",
            "allRefs",
            "name",
            "dirtyRev",
            "dirtyShortRev",
            "verifyCommit",
            "keytype",
            "publicKey",
            "publicKeys",
        ],
        "tarball" | "file" => &["url", "narHash", "name", "unpack", "rev", "revCount", "lastModified"],
        "path" => &["path", "rev", "revCount", "lastModified", "narHash"],
        "indirect" => &["id", "ref", "rev", "narHash"],
        _ => return None,
    })
}

/// Refuses attributes that the type of an input does not have, as `Input::fromAttrs` does it.
pub fn check_attributes(input: &Attrs) -> Result<()> {
    let Some(kind) = text_attr(input, "type") else { return Ok(()) };
    let Some(known) = attributes_of(kind) else { return Ok(()) };
    match input.keys().find(|name| !["type", "__final"].contains(&&***name) && !known.contains(&&***name)) {
        Some(name) => wrong(format!("input attribute '{name}' not supported by scheme '{kind}'")),
        None => Ok(()),
    }
}

/// `GitArchiveInputScheme::inputFromAttrs`.
fn check_forge(input: &Attrs) -> Result<()> {
    let (branch, version) = (text_attr(input, "ref"), text_attr(input, "rev"));
    if let (Some(branch), Some(version)) = (branch, version) {
        let what = format!("both a commit hash ('{version}') and a branch/tag name ('{branch}')");
        return wrong(format!("input {} contains {what}", json_of(input)));
    }
    if let Some(Err(msg)) = version.map(|version| sha1_digest(version.as_bytes())) {
        return wrong(String::from_utf8_lossy(msg.as_bytes()).into_owned());
    }
    let is_host = |host: &str| host.bytes().all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c));
    let wrong_part = match text_attr(input, "host") {
        _ if branch.is_some_and(|branch| !is_branch_name(branch)) => "branch/tag name",
        Some(host) if !is_host(host) => "instance host",
        _ => return Ok(()),
    };
    wrong(format!("input {} contains an invalid {wrong_part}", json_of(input)))
}

fn input_of_url(url: Url, is_flake: bool) -> Result<Attrs> {
    let (application, transport) = split_scheme(&url.scheme);
    match (application, transport) {
        (None | Some("file" | "tarball"), "file" | "http" | "https") => Ok(curl_input(url, is_flake)),
        (Some("git"), _) | (None, "git") => git_input(url),
        (None, "github" | "gitlab" | "sourcehut") => forge_input(&url),
        (None, "flake") => indirect_input(&url.parts(), &url.text()),
        (None, "path") => {
            let path = without_double_slashes(&url.path.join("/"));
            let authority = url.authority.as_deref();
            path_input(if path.is_empty() { "/".to_string() } else { path }, &url.query, authority)
        }
        (Some("hg"), "http" | "https" | "ssh" | "file") => unsupported("Mercurial repository".to_string()),
        (Some("file"), "git") => {
            let hint = "did you mean 'git+file' instead of 'file+git'?";
            wrong(format!("input '{}' is unsupported; {hint}", url.text()))
        }
        _ => wrong(format!("input '{}' is unsupported", url.text())),
    }
}

/// Parses a reference. An archive is the usual form of an URL only if `is_flake`.
pub fn parse(reference: &str, is_flake: bool) -> Result<Reference> {
    let (place, fragment) = reference.split_once('#').unwrap_or((reference, ""));
    if is_indirect(place) {
        let parts: Vec<&str> = place.split('/').filter(|part| !part.is_empty()).collect();
        let input = indirect_input(&parts, &format!("flake:{place}"))?;
        return Ok(Reference { input, dir: String::new(), fragment: decode(fragment)?, ..Reference::default() });
    }
    if !is_url(reference) {
        let (path, query) = place.split_once('?').unwrap_or((place, ""));
        let mut query = decode_query(query)?;
        let dir = query.remove("dir").unwrap_or_default();
        let input = path_input(without_double_slashes(path), &BTreeMap::new(), None)?;
        return Ok(Reference { input, dir, fragment: decode(fragment)?, bare: true, query });
    }
    let mut url = Url::read(reference)?;
    let dir = url.query.remove("dir").unwrap_or_default();
    let fragment = std::mem::take(&mut url.fragment);
    Ok(Reference { input: input_of_url(url, is_flake)?, dir, fragment, ..Reference::default() })
}

/// As `parse`, for a caller without a base folder and without a use for a fragment.
pub fn parse_absolute(reference: &str) -> Result<Reference> {
    let mut parsed = parse(reference, true)?;
    if parsed.bare && !text_attr(&parsed.input, "path").is_some_and(|path| path.starts_with('/')) {
        return wrong(format!("flake reference '{reference}' is not an absolute path"));
    }
    if !parsed.fragment.is_empty() {
        return wrong(format!("unexpected fragment '{}' in flake reference '{reference}'", parsed.fragment));
    }
    parsed.take_parameters()?;
    Ok(parsed)
}

/// `fixGitURL` of Nix: a path becomes an URL, and `git+` goes.
pub fn fixed_git_url(url: &str) -> Result<String> {
    if url.starts_with('/') {
        let mut fixed = Url::new("file", url.split('/').map(String::from).collect());
        fixed.authority = Some(String::new());
        return Ok(fixed.text());
    }
    if let Some((host, _)) = url.split_once(':')
        && !host.contains('/')
        && !GIT_SCHEMES.contains(&host.strip_prefix("git+").unwrap_or(host))
    {
        return unsupported(format!("SCP-like Git URL '{url}'"));
    }
    let mut url = Url::parse(url)?;
    if let (Some("git"), transport) = split_scheme(&url.scheme) {
        url.scheme = transport.to_string();
    }
    Ok(url.text())
}

/// What comes before the `:` of an URL for Git. Other texts are a host in the form for SSH.
const GIT_SCHEMES: [&str; 7] = ["ssh", "http", "https", "file", "ftp", "ftps", "git"];

/// The path of a `file` URL.
pub fn path_of_url(url: &str) -> Option<String> {
    let url = Url::parse(url).ok().filter(|url| url.scheme == "file")?;
    Some(url.path.join("/"))
}

/// Old versions of Nix keep `dir` in the URL of an input, too.
pub fn without_dir_parameter(input: &mut Attrs) {
    let (Some(url), Some(dir)) = (text_attr(input, "url"), text_attr(input, "dir")) else { return };
    let Ok(mut url) = Url::parse(url) else { return };
    if !dir.is_empty() && url.query.get("dir").is_some_and(|found| found == dir) {
        url.query.remove("dir");
        input.insert("url".into(), Attr::Text(url.text()));
    }
}

fn need(input: &Attrs, name: &str) -> Result<String> {
    match text_attr(input, name) {
        Some(text) => Ok(text.to_string()),
        None => wrong(format!("input attribute '{name}' is missing")),
    }
}

fn path_url(input: &Attrs) -> Result<Url> {
    let mut url = Url::new("path", need(input, "path")?.split('/').map(String::from).collect());
    for (name, value) in input {
        if !["path", "type", "__final"].contains(&&**name) {
            let value = match value {
                Attr::Text(text) => text.clone(),
                Attr::Int(number) => number.to_string(),
                Attr::Flag(flag) => (*flag as u8).to_string(),
            };
            url.query.insert(name.clone(), value);
        }
    }
    Ok(url)
}

fn git_url(input: &Attrs) -> Result<Url> {
    check_git(input)?;
    let mut url = Url::parse(&fixed_git_url(&need(input, "url")?)?)?;
    let transport = url.scheme.strip_prefix("git+").unwrap_or(&url.scheme);
    url.scheme = if transport == "git" { transport.to_string() } else { format!("git+{transport}") };
    for name in ["ref", "rev"] {
        if let Some(value) = text_attr(input, name) {
            url.query.insert(name.into(), if name == "rev" { revision(value)? } else { value.to_string() });
        }
    }
    for name in ["shallow", "lfs", "submodules", "exportIgnore", "verifyCommit"] {
        if input.get(name) == Some(&Attr::Flag(true)) {
            url.query.insert(name.into(), "1".into());
        }
    }
    Ok(url)
}

/// `Input::getRev` and `gitRev` of Nix: the revision can be a hash in any form.
fn revision(text: &str) -> Result<String> {
    let digest = revision_digest(text.as_bytes()).map_or_else(|| sha1_digest(text.as_bytes()), Ok);
    digest.map(|digest| digest.base16()).or_else(|msg| wrong(String::from_utf8_lossy(msg.as_bytes()).into_owned()))
}

fn url_of_input(input: &Attrs) -> Result<Url> {
    let kind = match input.get("type") {
        Some(Attr::Text(kind)) => &**kind,
        Some(_) => return wrong(format!("input attribute 'type' is not a string {}", json_of(input))),
        None => return wrong("'type' attribute to specify input scheme is required but not provided".to_string()),
    };
    let is_forge = matches!(kind, "github" | "gitlab" | "sourcehut");
    let mut url = match kind {
        "path" => return path_url(input),
        "git" => return git_url(input),
        "tarball" | "file" => Url::parse(&need(input, "url")?)?,
        "indirect" => Url::new("flake", vec![checked_id(need(input, "id")?)?]),
        _ if is_forge => {
            check_forge(input)?;
            Url::new(kind, vec![need(input, "owner")?, need(input, "repo")?])
        }
        "hg" => return unsupported("Mercurial repository".to_string()),
        _ => return wrong(format!("cannot show unsupported input '{}'", json_of(input))),
    };
    if is_forge || kind == "indirect" {
        url.path.extend(text_attr(input, "ref").map(String::from));
        url.path.extend(text_attr(input, "rev").map(revision).transpose()?);
    }
    if kind != "indirect"
        && let Some(hash) = text_attr(input, "narHash")
    {
        if !hash.is_empty() && !hash.contains('-') {
            return wrong(format!("hash '{hash}' is not SRI"));
        }
        // An empty hash is a hash of zeros.
        let zeros = || format!("sha256-{}=", "A".repeat(43));
        url.query.insert("narHash".into(), if hash.is_empty() { zeros() } else { hash.to_string() });
    }
    if is_forge && let Some(host) = text_attr(input, "host") {
        url.query.insert("host".into(), host.to_string());
    }
    Ok(url)
}

/// The reference for some attributes. `dir` can be one of them.
pub fn to_text(mut input: Attrs) -> Result<String> {
    let dir = input.remove("dir");
    let mut url = url_of_input(&input)?;
    if let Some(Attr::Text(dir)) = dir
        && !dir.is_empty()
    {
        url.query.entry("dir".into()).or_insert(dir);
    }
    Ok(url.text())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REV: &str = "0123456789012345678901234567890123456789";

    fn there_and_back(reference: &str) -> String {
        let parsed = parse_absolute(reference).unwrap();
        let mut input = parsed.input;
        input.insert("dir".into(), Attr::Text(parsed.dir));
        to_text(input).unwrap()
    }

    #[test]
    fn texts_as_nix_writes_them() {
        for (reference, expected) in [
            ("github:NixOS/nixpkgs/23.05?dir=lib", "github:NixOS/nixpkgs/23.05?dir=lib"),
            (
                "github:a/b?rev=ABCDEF0123456789012345678901234567890123",
                "github:a/b/abcdef0123456789012345678901234567890123",
            ),
            ("gitlab:a/b?host=x.org&ref=v1", "gitlab:a/b/v1?host=x.org"),
            ("sourcehut:~a/b?ref=v1", "sourcehut:~a/b/v1"),
            ("nixpkgs/x", "flake:nixpkgs/x"),
            ("/a b/c?rev=x", "path:/a%20b/c?rev=x"),
            ("git+https://x.org/a?ref=main&foo=1&shallow=0", "git+https://x.org/a?foo=1&ref=main"),
            ("git://x.org/a", "git://x.org/a"),
            ("git+file:///tmp/x?dir=d", "git+file:///tmp/x?dir=d"),
            ("https://u:p@x.org:80/a%2f?b=c+d", "https://u:p@x.org:80/a%2F?b=c%2Bd"),
            ("tarball+http://x.org/a?b c=1", "http://x.org/a?b%20c=1"),
        ] {
            assert_eq!(there_and_back(reference), expected, "{reference}");
        }
    }

    #[test]
    fn parts_of_references() {
        let get =
            |reference: &str, name: &str| text_attr(&parse_absolute(reference).unwrap().input, name).map(String::from);
        assert_eq!(get("github:a/b/x/y", "ref").as_deref(), Some("x/y"));
        assert_eq!(get(&format!("github:a/b/{REV}"), "rev").as_deref(), Some(REV));
        assert_eq!(get("git+ssh://git@x.org:022/a.git?shallow=1", "url").as_deref(), Some("ssh://git@x.org:22/a.git"));
        assert_eq!(get("//a//b/", "path").as_deref(), Some("/a/b/"));
        assert_eq!(get("path:", "path").as_deref(), Some("/"));
        assert_eq!(get("file+https://x.org/a", "type").as_deref(), Some("file"));
        let bare = parse("./x?dir=d#a.b", true).unwrap();
        assert_eq!((bare.bare, &*bare.dir, &*bare.fragment), (true, "d", "a.b"));
        for (url, kind) in [("https://x.org/a.keys", "file"), ("https://x.org/a.tar.gz?x=1", "tarball")] {
            assert_eq!(text_attr(&parse(url, false).unwrap().input, "type"), Some(kind));
        }
    }

    #[test]
    fn wrong_references() {
        for reference in
            ["./foo", "github:a", "github:a/b#x", "nixpkgs/a/b/c", "/a#%zz", "github:a/b/c?ref=d", "foo:bar"]
        {
            assert!(matches!(parse_absolute(reference), Err(Refused::Wrong(_))), "{reference}");
        }
        for reference in ["hg+https://x.org/a", "https://[::1]/a"] {
            assert!(matches!(parse_absolute(reference), Err(Refused::Unsupported(_))), "{reference}");
        }
    }

    #[test]
    fn git_urls() {
        for (url, expected) in [
            ("/a b/c", "file:///a%20b/c"),
            ("file:rel/x", "file:rel/x"),
            ("git+https://x.org/a.git", "https://x.org/a.git"),
            ("ssh://git@x.org/a", "ssh://git@x.org/a"),
        ] {
            assert_eq!(fixed_git_url(url).unwrap(), expected);
        }
        assert!(matches!(fixed_git_url("git@github.com:a/b.git"), Err(Refused::Unsupported(_))));
        assert!(matches!(fixed_git_url("x.org:a/b"), Err(Refused::Unsupported(_))));
        assert!(matches!(fixed_git_url("rel/x"), Err(Refused::Wrong(_))));
    }
}
