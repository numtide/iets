//! A URL that keeps its credentials out of messages and off the disk.

use std::fmt::{self, Debug, Display, Formatter};

use percent_encoding::percent_decode_str;
use url::Position;

use crate::store::hash;

/// Has a host, unless it is a `file:` URL.
#[derive(Clone, PartialEq, Eq)]
pub struct Url(url::Url);

impl Url {
    pub fn parse(url: &str) -> Result<Url, String> {
        let u = url::Url::parse(url).map_err(|e| e.to_string())?;
        if u.host_str().is_none() && u.scheme() != "file" {
            return Err("no host".into());
        }
        Ok(Url(u))
    }

    pub fn scheme(&self) -> &str {
        self.0.scheme()
    }

    /// Empty for a `file:` URL.
    pub fn host(&self) -> &str {
        self.0.host_str().unwrap_or_default()
    }

    /// The scheme's default port if the URL has none; 0 if the scheme has
    /// none either.
    pub fn port(&self) -> u16 {
        self.0.port_or_known_default().unwrap_or_default()
    }

    /// The `Host` header: the port only when it is not the scheme's.
    pub fn authority(&self) -> &str {
        &self.0[Position::BeforeHost..Position::AfterPort]
    }

    /// The path and query, as a request line has them.
    pub fn target(&self) -> &str {
        &self.0[Position::BeforePath..Position::AfterQuery]
    }

    /// libcurl sends the URL's `user:password` as Basic credentials on the
    /// first request, without waiting for a challenge (`CURLAUTH_BASIC` is its
    /// default `CURLOPT_HTTPAUTH`).
    pub fn basic(&self) -> Option<(String, String)> {
        if !self.has_credentials() {
            return None;
        }
        let mut login: Vec<u8> = percent_decode_str(self.0.username()).collect();
        login.push(b':');
        login.extend(percent_decode_str(self.0.password().unwrap_or_default()));
        let b64 = hash::base64_encode(&login);
        Some(("Authorization".into(), format!("Basic {b64}")))
    }

    pub fn has_credentials(&self) -> bool {
        !self.0.username().is_empty() || self.0.password().is_some()
    }

    /// With the credentials: only for the client that makes the request.
    pub fn for_request(&self) -> &str {
        self.0.as_str()
    }

    /// [`Url::for_request`] of the relative `path` under this URL.
    pub fn below(&self, path: &str) -> String {
        format!("{}/{path}", self.for_request().trim_end_matches('/'))
    }

    /// Without the userinfo, for anything iets keeps.
    pub fn for_disk(&self) -> String {
        let u = &self.0;
        let (scheme, rest) = (&u[..Position::BeforeUsername], &u[Position::BeforeHost..]);
        format!("{scheme}{rest}")
    }
}

/// Without the userinfo (filetransfer.cc:FileTransferRequest::displayUri).
impl Display for Url {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.for_disk())
    }
}

/// Not derived: a `{:?}` in a message or a log must not print the password.
impl Debug for Url {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_needs_a_scheme_and_a_host() {
        assert!(Url::parse("nonsense").is_err());
        assert_eq!(Url::parse("mailto:a@b").unwrap_err(), "no host");
        let u = Url::parse("file:/nix/cache").unwrap();
        assert_eq!((u.scheme(), u.host()), ("file", ""));
        assert_eq!(u.below("a.narinfo"), "file:///nix/cache/a.narinfo");
    }

    #[test]
    fn the_target_is_the_path_and_query() {
        let u = Url::parse("https://x.example/projects/a%2Fb/c.tar.gz?sha=d#f").unwrap();
        assert_eq!(u.target(), "/projects/a%2Fb/c.tar.gz?sha=d");
        assert_eq!(Url::parse("http://localhost:8080").unwrap().target(), "/");
    }

    #[test]
    fn each_reader_gets_its_own_text() {
        let u = Url::parse("https://user:s3%40cret@cache.example:8443/sub/").unwrap();
        assert_eq!(
            u.for_request(),
            "https://user:s3%40cret@cache.example:8443/sub/"
        );
        assert_eq!(
            u.below("a.narinfo"),
            "https://user:s3%40cret@cache.example:8443/sub/a.narinfo"
        );
        assert_eq!(u.to_string(), "https://cache.example:8443/sub/");
        assert_eq!(format!("{u:?}"), u.to_string());
        assert_eq!(u.for_disk(), "https://cache.example:8443/sub/");
        let basic = hash::base64_encode(b"user:s3@cret");
        assert_eq!(u.basic().unwrap().1, format!("Basic {basic}"));
        assert!(u.has_credentials());

        let kept = Url::parse(&u.for_disk()).unwrap();
        assert!(!kept.has_credentials());
        assert_eq!(kept.for_request(), u.for_disk());

        // a token without a password, and a password without a user
        for s in ["https://token@cache.example/a", "https://:s3cret@x/a"] {
            let u = Url::parse(s).unwrap();
            assert!(u.has_credentials(), "{s}");
            assert!(!u.to_string().contains('@'), "{u}");
        }
        let plus = Url::parse("https://u:a+b%20c@cache.example/a").unwrap();
        let basic = hash::base64_encode(b"u:a+b c");
        assert_eq!(plus.basic().unwrap().1, format!("Basic {basic}"));
        // RFC 7617 wants the colon even without a password
        let token = Url::parse("https://token:@cache.example/a").unwrap();
        let basic = hash::base64_encode(b"token:");
        assert_eq!(token.basic().unwrap().1, format!("Basic {basic}"));
    }
}
