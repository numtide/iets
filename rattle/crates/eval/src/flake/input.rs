//! The attributes of an input. The sources in Nix are fetchers.cc, attrs.cc, and `inputFromAttrs` in each file of
//! libfetchers.

use super::reference::{Attr, Attrs, Refused, Result, Url, fixed_git_url, json_of, text_attr, to_text, wrong};
use super::trees::sri;
use crate::error::Failed;
use crate::hash::Algo;
use crate::vm::Vm;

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
        "hg" => &["url", "ref", "rev", "revCount", "narHash", "name"],
        "path" => &["path", "rev", "revCount", "lastModified", "narHash"],
        "indirect" => &["id", "ref", "rev", "narHash"],
        _ => return None,
    })
}

fn check_names(input: &Attrs) -> Result<()> {
    let Some(kind) = read_text(input, "type")? else {
        return wrong("'type' attribute to specify input scheme is required but not provided".to_string());
    };
    let Some(known) = attributes_of(kind) else { return Ok(()) };
    match input.keys().find(|name| !["type", "__final"].contains(&&***name) && !known.contains(&&***name)) {
        Some(name) => wrong(format!("input attribute '{name}' not supported by scheme '{kind}'")),
        None => Ok(()),
    }
}

pub fn read_text<'a>(input: &'a Attrs, name: &str) -> Result<Option<&'a str>> {
    match input.get(name) {
        Some(Attr::Text(text)) => Ok(Some(text)),
        Some(_) => wrong(format!("input attribute '{name}' is not a string {}", json_of(input))),
        None => Ok(None),
    }
}

pub fn need(input: &Attrs, name: &str) -> Result<String> {
    match read_text(input, name)? {
        Some(text) => Ok(text.to_string()),
        None => wrong(format!("input attribute '{name}' is missing")),
    }
}

/// An absent flag is off.
pub fn flag_attr(input: &Attrs, name: &str) -> Result<bool> {
    match input.get(name) {
        Some(Attr::Flag(flag)) => Ok(*flag),
        Some(_) => wrong(format!("input attribute '{name}' is not a Boolean")),
        None => Ok(false),
    }
}

/// `fixupInput`
fn check_types(input: &Attrs) -> Result<()> {
    read_text(input, "ref")?;
    for name in ["revCount", "lastModified"] {
        if !matches!(input.get(name), None | Some(Attr::Int(_))) {
            return wrong(format!("input attribute '{name}' is not an integer"));
        }
    }
    Ok(())
}

/// `isLegalRefName` of Nix, with the rules of libgit2.
pub fn is_branch_name(name: &str) -> bool {
    let is_bad = |c: char| c <= ' ' || "~^:?[\\*\x7f".contains(c);
    let is_part = |part: &str| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock");
    let has_bad_part = name.contains(is_bad) || name.contains("..") || name.contains("@{");
    let is_option = name.starts_with('-') && !name.contains('/');
    name != "@" && !has_bad_part && !name.ends_with('.') && !is_option && name.split('/').all(is_part)
}

/// `refRegex` of Nix
fn is_name_of_mercurial(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '@')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "_./@+-".contains(c))
}

pub fn is_flake_id(id: &str) -> bool {
    let is_id_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    id.starts_with(|c: char| c.is_ascii_alphabetic()) && id.chars().all(is_id_char)
}

/// What GitHub, GitLab and SourceHut need.
pub fn check_repository(input: &Attrs) -> Result<()> {
    need(input, "owner")?;
    need(input, "repo")?;
    match (read_text(input, "ref")?, read_text(input, "rev")?) {
        (Some(branch), Some(revision)) => {
            let input = json_of(input);
            wrong(format!(
                "input {input} contains both a commit hash ('{revision}') and a branch/tag name ('{branch}')"
            ))
        }
        _ => Ok(()),
    }
}

/// The checks of `inputFromAttrs` that need no settings. An URL for Git gets its usual form.
pub fn check_values(input: &mut Attrs) -> Result<()> {
    match text_attr(input, "type") {
        Some("git") => {
            flag_attr(input, "verifyCommit")?;
            if let Some(name) = read_text(input, "ref")?.filter(|name| !is_branch_name(name)) {
                return wrong(format!("invalid Git branch/tag name '{name}'"));
            }
            input.insert("url".into(), Attr::Text(fixed_git_url(&need(input, "url")?)?));
            for name in ["shallow", "submodules", "allRefs"] {
                flag_attr(input, name)?;
            }
        }
        Some("hg") => {
            Url::parse(&need(input, "url")?)?;
            if let Some(name) = read_text(input, "ref")?.filter(|name| !is_name_of_mercurial(name)) {
                return wrong(format!("invalid Mercurial branch/tag name '{name}'"));
            }
        }
        Some("github" | "gitlab" | "sourcehut") => {
            if read_text(input, "ref")?.is_some_and(|name| !is_branch_name(name)) {
                return wrong(format!("input {} contains an invalid branch/tag name", json_of(input)));
            }
            let is_host_char = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '-';
            if read_text(input, "host")?.is_some_and(|host| !host.chars().all(is_host_char)) {
                return wrong(format!("input {} contains an invalid instance host", json_of(input)));
            }
        }
        Some("path") => drop(need(input, "path")?),
        Some("indirect") => {
            let id = need(input, "id")?;
            if !is_flake_id(&id) {
                return wrong(format!("'{id}' is not a valid flake ID"));
            }
        }
        _ => {}
    }
    Ok(())
}

impl Vm {
    /// Only some kinds of input need the feature `flakes`.
    pub(super) fn need_input_feature(&mut self, input: &Attrs) -> std::result::Result<(), Failed> {
        match text_attr(input, "type") {
            Some("path" | "indirect" | "github" | "gitlab" | "sourcehut") => self.need_feature("flakes", ""),
            _ => Ok(()),
        }
    }

    /// `Input::fromAttrs`
    pub(super) fn check_input(&mut self, input: &mut Attrs) -> std::result::Result<(), Failed> {
        self.need_input_feature(input)?;
        check_names(input).map_err(|why| self.fail_reference(why))?;
        self.read_input(input)?;
        check_types(input).map_err(|why| self.fail_reference(why))
    }

    /// `inputFromAttrs`
    pub(super) fn read_input(&mut self, input: &mut Attrs) -> std::result::Result<(), Failed> {
        let verified = ["verifyCommit", "keytype", "publicKey", "publicKeys"];
        match text_attr(input, "type") {
            Some("git") if verified.iter().any(|&name| input.contains_key(name)) => {
                self.need_feature("verified-fetches", "")?;
            }
            Some("github" | "gitlab" | "sourcehut") => {
                check_repository(input).map_err(|why| self.fail_reference(why))?;
                if let Some(revision) = text_attr(input, "rev") {
                    self.parse_hash(revision.as_bytes(), Some(Algo::Sha1))?;
                }
            }
            _ => {}
        }
        check_values(input).map_err(|why| self.fail_reference(why))
    }

    /// Puts the hashes that the URL of an input shows into their usual form.
    fn read_hashes(&mut self, input: &mut Attrs) -> std::result::Result<(), Failed> {
        let kind = text_attr(input, "type").unwrap_or_default();
        let is_forge = matches!(kind, "github" | "gitlab" | "sourcehut");
        let shows_nar_hash = is_forge || matches!(kind, "tarball" | "file");
        if is_forge || matches!(kind, "git" | "hg" | "indirect") {
            let revision = read_text(input, "rev").map(|text| text.map(String::from));
            if let Some(revision) = revision.map_err(|why| self.fail_reference(why))? {
                let digest = self.parse_revision(revision.as_bytes())?;
                input.insert("rev".into(), Attr::Text(digest.base16()));
            }
        }
        if shows_nar_hash && let Some(digest) = self.nar_hash_of(input)? {
            input.insert("narHash".into(), sri(&digest));
        }
        Ok(())
    }

    /// `Input::to_string`
    pub(super) fn text_of_input(&mut self, input: Attrs) -> std::result::Result<String, Failed> {
        let mut read = input.clone();
        if let Err(failed) = self.read_hashes(&mut read) {
            // Nix reads the URL before the hashes.
            to_text(input).map_err(|why| self.fail_reference(why))?;
            return Err(failed);
        }
        to_text(read).map_err(|why| self.fail_reference(why))
    }
}
