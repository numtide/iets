//! URL parsing for `connect+http://`, `connect+https://`, and `connect+unix://`.

use percent_encoding::percent_decode_str;

use super::transport::Endpoint;
use crate::error::{Error, Result};

const PREFIX: &str = "connect+";

/// Parsed ConnectRPC builder URL, with an optional separate `StoreService`
/// endpoint passed via `?store=connect+...`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcConfig {
    pub(crate) builder: Endpoint,
    pub(crate) store: Option<Endpoint>,
}

impl RpcConfig {
    /// Parses `connect+http://`, `connect+https://`, or `connect+unix://`.
    /// Returns `None` for any other scheme.
    pub fn parse(raw: &str) -> Option<Result<Self>> {
        let inner = raw.strip_prefix(PREFIX)?;
        Some(Self::parse_inner(inner))
    }

    fn parse_inner(inner: &str) -> Result<Self> {
        let mut store_raw: Option<String> = None;
        let builder = Endpoint::parse_with_query(inner, "connect", &mut |k, v| {
            if k != "store" {
                return Err(Error::Usage(format!(
                    "unknown connect query parameter '{k}'"
                )));
            }
            if store_raw.is_some() {
                return Err(Error::Usage(
                    "duplicate connect query parameter 'store'".into(),
                ));
            }
            let decoded = percent_decode_str(v)
                .decode_utf8()
                .map_err(|e| Error::Usage(format!("invalid percent-encoding in store: {e}")))?;
            if decoded.is_empty() {
                return Err(Error::Usage(
                    "connect store parameter must not be empty".into(),
                ));
            }
            store_raw = Some(decoded.into_owned());
            Ok(())
        })?;
        let store = match store_raw {
            Some(s) => {
                let Some(store_inner) = s.strip_prefix(PREFIX) else {
                    return Err(Error::Usage(
                        "connect store parameter must use connect+http://, connect+https://, or connect+unix://".into(),
                    ));
                };
                Some(Endpoint::parse(store_inner, "connect store")?)
            }
            None => None,
        };
        Ok(Self { builder, store })
    }

    /// Human-readable builder URL with credentials and query parameters stripped.
    pub fn url(&self) -> String {
        format!("{PREFIX}{}", self.builder)
    }

    /// Human-readable store URL with credentials and query parameters stripped.
    pub fn store_url(&self) -> String {
        let ep = self.store.as_ref().unwrap_or(&self.builder);
        format!("{PREFIX}{ep}")
    }
}

#[cfg(test)]
mod tests {
    use super::RpcConfig;

    #[test]
    fn parses_single_and_split_endpoints() {
        assert!(RpcConfig::parse("http://127.0.0.1:8080").is_none());
        assert!(RpcConfig::parse("grpc://127.0.0.1:50051").is_none());

        let single = RpcConfig::parse("connect+http://127.0.0.1:8080/")
            .unwrap()
            .unwrap();
        assert_eq!(single.url(), "connect+http://127.0.0.1:8080");
        assert_eq!(single.store_url(), "connect+http://127.0.0.1:8080");
        assert!(single.store.is_none());

        let split = RpcConfig::parse(
            "connect+https://build.example?store=connect%2Bhttps%3A%2F%2Fstore.example%3A9443",
        )
        .unwrap()
        .unwrap();
        assert_eq!(split.url(), "connect+https://build.example");
        assert_eq!(split.store_url(), "connect+https://store.example:9443");

        #[cfg(unix)]
        {
            let u = RpcConfig::parse(
                "connect+unix:///run/build.sock?store=connect+unix:///run/store.sock",
            )
            .unwrap()
            .unwrap();
            assert_eq!(u.url(), "connect+unix:///run/build.sock");
            assert_eq!(u.store_url(), "connect+unix:///run/store.sock");
        }
    }

    #[test]
    fn rejects_invalid_connect_urls() {
        let bad = [
            "connect+ftp://example.com",
            "connect+http://u:p@127.0.0.1:8080",
            "connect+http://127.0.0.1:8080?token-file=/no",
            "connect+https://example.com?nope=1",
            "connect+https://example.com?store=",
            "connect+https://example.com?store=https://store.example",
            "connect+https://example.com?store=connect+https://a&store=connect+https://b",
            "connect+https://example.com?store=connect%2Bhttps%3A%2F%2Fa%3Fstore%3Dconnect%2Bhttps%3A%2F%2Fb",
        ];
        for url in bad {
            assert!(
                RpcConfig::parse(url).unwrap().is_err(),
                "expected error for {url}"
            );
        }
    }
}
