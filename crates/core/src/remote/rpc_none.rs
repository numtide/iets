//! The `connect+` backend on a platform without sockets: URLs are recognized
//! and opening the backend fails.

use crate::build::backend::Backend;
use crate::error::{Error, Result};
use crate::remote::worker::Options;

const PREFIX: &str = "connect+";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcConfig {
    url: String,
}

impl RpcConfig {
    pub fn parse(raw: &str) -> Option<Result<Self>> {
        if !raw.starts_with(PREFIX) {
            return None;
        }
        Some(Ok(Self { url: shown(raw) }))
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    pub fn store_url(&self) -> String {
        self.url.clone()
    }
}

/// `raw` as a message may show it, without its query and its userinfo.
fn shown(raw: &str) -> String {
    let url = raw.split('?').next().unwrap_or(raw);
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{scheme}://{host}{path}")
}

pub fn open(cfg: &RpcConfig, _options: &Options) -> Result<Box<dyn Backend>> {
    Err(Error::Usage(format!(
        "cannot open '{}': this platform has no network",
        cfg.url()
    )))
}
