//! Discovery and strict scheme validation for external `iets-store-<scheme>` helpers.

use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::env::Env;
use crate::error::{Error, Result};
use crate::sys::fs::is_runnable;

/// Store/substituter URI schemes handled directly by `iets`.
/// These are never dispatched to an external `iets-store-<scheme>` helper.
const BUILTIN_SCHEMES: &[&str] = &[
    "daemon", "auto", "unix", "local", "ssh", "ssh-ng", "http", "https", "file", "grpc", "grpcs",
];

/// The longest scheme `validate_scheme` accepts.
const MAX_SCHEME_BYTES: usize = 64;

/// Configuration for a resolved external store helper.
#[derive(Clone, PartialEq, Eq)]
pub struct ExternalConfig {
    /// Original full store or substituter URI (may carry credentials; redacted in Debug).
    pub url: String,
    /// Validated lowercase ASCII scheme (e.g. `custom`).
    pub scheme: String,
    /// Absolute path to the resolved `iets-store-<scheme>` executable.
    pub helper: PathBuf,
    /// Target system string passed to `HelloRequest.system`.
    pub system: String,
}

impl fmt::Debug for ExternalConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalConfig")
            .field("url", &self.redacted_url())
            .field("scheme", &self.scheme)
            .field("helper", &self.helper)
            .field("system", &self.system)
            .finish()
    }
}

impl ExternalConfig {
    /// Returns the original URI (including any query/userinfo) for private RPC handoff.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns a credential-redacted form (`<scheme>://<host>`) safe for logs and errors.
    pub fn redacted_url(&self) -> String {
        redact_uri(&self.url)
    }

    /// Whether the URI has parts redaction strips (userinfo, a path, a query,
    /// a fragment), any of which may be a credential.
    pub fn may_hold_credentials(&self) -> bool {
        self.redacted_url() != self.url
    }

    /// Parses `url` as an external helper URI, resolving `iets-store-<scheme>`
    /// from `env`'s `PATH`, so evaluation and the later copy find the same helper.
    pub fn parse(url: &str, system: &str, env: &Env) -> Option<Result<ExternalConfig>> {
        let path_var = env.var_os("PATH");
        let scheme = split_scheme(url)?;
        if is_builtin_scheme(scheme) {
            return None;
        }
        if let Err(e) = validate_scheme(scheme) {
            return Some(Err(e));
        }
        let helper = find_helper_in_path(scheme, path_var.as_deref())?;
        Some(Ok(ExternalConfig {
            url: url.to_string(),
            scheme: scheme.to_string(),
            helper,
            system: system.to_string(),
        }))
    }
}

fn split_scheme(url: &str) -> Option<&str> {
    let (scheme, _) = url.split_once("://")?;
    Some(scheme)
}

/// A URI as `<scheme>://<host>`, for diagnostics. Stricter than
/// `fetch::http::shown`: a helper's URI is opaque to iets, so any other part
/// of it, a path or a query token as much as a password, may be a credential.
pub fn redact_uri(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}")
}

/// Returns true if `scheme` is handled natively by `iets`.
fn is_builtin_scheme(scheme: &str) -> bool {
    BUILTIN_SCHEMES.contains(&scheme)
}

/// Validates a store URI scheme strictly as lowercase ASCII `[a-z][a-z0-9+-]*`
/// of at most `MAX_SCHEME_BYTES`.
fn validate_scheme(scheme: &str) -> Result<()> {
    let bytes = scheme.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= MAX_SCHEME_BYTES
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'+' || *b == b'-');
    if !valid {
        return Err(Error::Usage(format!(
            "invalid store scheme '{scheme}': expected lowercase ASCII [a-z][a-z0-9+-]* \
             of at most {MAX_SCHEME_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Returns the non-builtin validated scheme of `url`, if any.
pub fn external_scheme(url: &str) -> Option<&str> {
    let scheme = split_scheme(url)?;
    if is_builtin_scheme(scheme) || validate_scheme(scheme).is_err() {
        return None;
    }
    Some(scheme)
}

/// Returns the helper binary name (`iets-store-<scheme>`, with `.exe` on Windows).
pub fn helper_binary_name(scheme: &str) -> String {
    format!("iets-store-{scheme}{}", env::consts::EXE_SUFFIX)
}

/// Searches absolute directories in `path_var` for an executable `iets-store-<scheme>`.
/// Relative `PATH` entries are skipped to avoid current-directory hijacking.
fn find_helper_in_path(scheme: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    validate_scheme(scheme).ok()?;
    let bin = helper_binary_name(scheme);
    let path_var = path_var?;
    for dir in env::split_paths(path_var) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(&bin);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && is_runnable(&m))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn validates_scheme_strictly() {
        let longest = "a".repeat(MAX_SCHEME_BYTES);
        for ok in ["mock", "custom", "s3+custom", "my-store-1", "a", &longest] {
            assert!(validate_scheme(ok).is_ok(), "should accept {ok}");
        }
        let too_long = "a".repeat(MAX_SCHEME_BYTES + 1);
        for bad in [
            "", "UPPER", "1abc", "../evil", "a/b", "a\\b", "a.b", "a_b", "a:b", "a b", "-dash",
            &too_long,
        ] {
            assert!(validate_scheme(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn builtin_schemes_never_dispatch_to_external() {
        for s in BUILTIN_SCHEMES {
            let url = format!("{s}://example");
            assert!(ExternalConfig::parse(&url, "x86_64-linux", &Env::isolated()).is_none());
            assert!(external_scheme(&url).is_none());
        }
    }

    #[test]
    fn rejects_invalid_scheme_even_without_path() {
        let err = ExternalConfig::parse("../evil://host", "x86_64-linux", &Env::isolated())
            .expect("invalid scheme should fail closed")
            .unwrap_err();
        assert!(err.to_string().contains("invalid store scheme"), "{err}");
    }

    #[test]
    fn credentials_are_whatever_redaction_strips() {
        let cfg = |url: &str| ExternalConfig {
            url: url.into(),
            scheme: "custom".into(),
            helper: PathBuf::from("/bin/true"),
            system: "x86_64-linux".into(),
        };
        assert!(!cfg("custom://host:8443").may_hold_credentials());
        for url in [
            "custom://user:pw@host",
            "custom://host/store",
            "custom://host/cache/access-token",
            "custom://host?token=abc",
            "custom://host#k",
        ] {
            assert!(cfg(url).may_hold_credentials(), "{url}");
        }
    }

    #[test]
    fn redaction_keeps_only_scheme_and_host() {
        assert_eq!(
            redact_uri("custom://user:secret@host.example:8443/store?token=abc#frag"),
            "custom://host.example:8443"
        );
        assert_eq!(redact_uri("custom://host/cache/token"), "custom://host");
        assert_eq!(redact_uri("custom://host?token=abc"), "custom://host");
        assert_eq!(redact_uri("mock://simple"), "mock://simple");
    }

    #[test]
    fn resolves_executable_helper_from_path() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join(helper_binary_name("demo"));
        fs::write(&bin, b"#!/bin/sh\n").unwrap();

        #[cfg(unix)]
        {
            assert!(
                find_helper_in_path("demo", Some(tmp.path().as_os_str())).is_none(),
                "non-executable file must be skipped"
            );
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let found = find_helper_in_path("demo", Some(tmp.path().as_os_str())).unwrap();
        assert_eq!(found, bin);
        assert!(find_helper_in_path("demo", Some(OsStr::new("."))).is_none());
    }
}
