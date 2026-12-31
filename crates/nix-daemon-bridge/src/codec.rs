use std::collections::BTreeSet;

use buffa::MessageField;
use buffa::bytes::Bytes;
use connectrpc::ConnectError;
use iets_core::error::Error;
use iets_core::remote::grpc::drvwire::PathInfo;
use iets_core::remote::rpc;
use iets_core::remote::rpc::store_proto::{
    self as sp, ContentAddress, ContentAddressMethod, Digest, HashAlgorithm, NarMetadata,
    ObjectInfo, Signature,
};
use iets_store::hash::{Hash, HashAlgo, nix32_encode_into};
use iets_store::path::{HASH_PART_LEN, IngestionMethod, StorePath};

pub const MAX_BATCH_DIGESTS: u32 = 512;
const DIGEST_LEN: usize = 20;

pub fn is_io_err(err: &Error) -> bool {
    matches!(err, Error::Io { .. })
}

pub fn daemon_err(err: Error) -> ConnectError {
    if is_io_err(&err) {
        ConnectError::unavailable(err.to_string())
    } else {
        ConnectError::internal(err.to_string())
    }
}

pub fn parse_daemon_path(raw: &str, what: &str) -> Result<StorePath, ConnectError> {
    StorePath::parse(raw)
        .map_err(|e| ConnectError::internal(format!("invalid daemon {what} '{raw}': {e}")))
}

pub fn digest_to_hash_part(raw: &[u8]) -> Result<String, ConnectError> {
    if raw.len() != DIGEST_LEN {
        return Err(ConnectError::invalid_argument(format!(
            "expected a {DIGEST_LEN}-byte store path digest, got {} bytes",
            raw.len()
        )));
    }
    let mut out = String::with_capacity(HASH_PART_LEN);
    nix32_encode_into(&mut out, raw);
    Ok(out)
}

pub fn store_path_digest(path: &StorePath) -> Result<[u8; DIGEST_LEN], ConnectError> {
    rpc::store_path_digest(path).map_err(|e| ConnectError::internal(e.to_string()))
}

pub fn encode_store_path(path: &StorePath) -> Result<sp::StorePath, ConnectError> {
    rpc::encode_store_path(path).map_err(|e| ConnectError::internal(e.to_string()))
}

pub fn decode_store_path(raw: Option<&sp::StorePath>) -> Result<StorePath, ConnectError> {
    let sp = raw.ok_or_else(|| ConnectError::invalid_argument("missing store_path"))?;
    rpc::decode_store_path(sp.digest.as_deref(), sp.name.as_deref())
        .map_err(|e| ConnectError::invalid_argument(e.to_string()))
}

pub fn decode_hash_algo(raw: Option<HashAlgorithm>) -> Result<HashAlgo, ConnectError> {
    rpc::decode_hash_algo(raw).map_err(|e| ConnectError::invalid_argument(e.to_string()))
}

pub fn decode_method(raw: Option<ContentAddressMethod>) -> Result<IngestionMethod, ConnectError> {
    rpc::decode_method(raw).map_err(|e| ConnectError::invalid_argument(e.to_string()))
}

pub fn decode_digest(raw: Option<&Digest>) -> Result<Hash, ConnectError> {
    let d = raw.ok_or_else(|| ConnectError::invalid_argument("missing digest"))?;
    rpc::decode_digest(d.algorithm.and_then(|a| a.as_known()), d.value.as_deref())
        .map_err(|e| ConnectError::invalid_argument(e.to_string()))
}

pub fn encode_object_stub(path: &StorePath) -> Result<ObjectInfo, ConnectError> {
    Ok(ObjectInfo {
        store_path: MessageField::some(encode_store_path(path)?),
        ..ObjectInfo::default()
    })
}

pub fn encode_object_info(info: &PathInfo) -> Result<ObjectInfo, ConnectError> {
    let nar_hash = Hash::from_base16(HashAlgo::Sha256, &info.nar_hash)
        .map_err(|e| ConnectError::internal(format!("invalid daemon nar_hash: {e}")))?;
    let mut ref_paths = BTreeSet::new();
    for r in &info.references {
        ref_paths.insert(parse_daemon_path(r, "reference")?);
    }
    let references = ref_paths
        .iter()
        .map(encode_store_path)
        .collect::<Result<Vec<_>, _>>()?;
    let deriver = (!info.deriver.is_empty())
        .then(|| parse_daemon_path(&info.deriver, "deriver").and_then(|p| encode_store_path(&p)))
        .transpose()?;
    let signatures = info
        .sigs
        .iter()
        .map(|sig| {
            let (key, raw) =
                rpc::parse_signature(sig).map_err(|e| ConnectError::internal(e.to_string()))?;
            Ok(Signature {
                key_name: Some(key.to_string()),
                signature: Some(Bytes::from(raw)),
            })
        })
        .collect::<Result<Vec<_>, ConnectError>>()?;
    Ok(ObjectInfo {
        store_path: MessageField::some(encode_store_path(&info.path)?),
        nar: MessageField::some(NarMetadata {
            sha256: Some(Bytes::copy_from_slice(nar_hash.bytes())),
            size_bytes: Some(info.nar_size),
        }),
        references,
        deriver: deriver.into(),
        signatures,
        content_address: encode_ca(&info.ca)?.into(),
    })
}

fn encode_ca(raw: &str) -> Result<Option<ContentAddress>, ConnectError> {
    if raw.is_empty() {
        return Ok(None);
    }
    let (method, hash) =
        rpc::parse_content_address(raw).map_err(|e| ConnectError::internal(e.to_string()))?;
    Ok(Some(ContentAddress {
        method: Some(rpc::encode_method(method).into()),
        digest: MessageField::some(rpc::encode_digest(&hash)),
    }))
}

pub fn decode_object_info(
    info: Option<&ObjectInfo>,
) -> Result<(PathInfo, Option<(Hash, u64)>), ConnectError> {
    let info = info.ok_or_else(|| ConnectError::invalid_argument("ObjectHeader missing info"))?;
    let path = decode_store_path(info.store_path.as_option())?;
    let nar = match info.nar.as_option() {
        Some(n) => {
            let sha = n
                .sha256
                .as_deref()
                .ok_or_else(|| ConnectError::invalid_argument("NarMetadata missing sha256"))?;
            let size = n
                .size_bytes
                .ok_or_else(|| ConnectError::invalid_argument("NarMetadata missing size_bytes"))?;
            let hash = Hash::from_bytes(HashAlgo::Sha256, sha).map_err(|e| {
                ConnectError::invalid_argument(format!("invalid NarMetadata sha256: {e}"))
            })?;
            Some((hash, size))
        }
        None => None,
    };
    let mut ref_set = BTreeSet::new();
    for r in &info.references {
        ref_set.insert(decode_store_path(Some(r))?);
    }
    let deriver = match info.deriver.as_option() {
        Some(d) => decode_store_path(Some(d))?.to_string(),
        None => String::new(),
    };
    let sigs = info
        .signatures
        .iter()
        .map(|sig| {
            rpc::format_signature(sig.key_name.as_deref(), sig.signature.as_deref())
                .map_err(|e| ConnectError::invalid_argument(e.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let ca = match info.content_address.as_option() {
        Some(ca) => {
            let method = decode_method(ca.method.and_then(|m| m.as_known()))?;
            let hash = decode_digest(ca.digest.as_option())?;
            rpc::format_content_address(method, &hash)
        }
        None => String::new(),
    };
    let path_info = PathInfo {
        path,
        deriver,
        nar_hash: String::new(),
        references: ref_set.into_iter().map(|p| p.to_string()).collect(),
        registration_time: 0,
        nar_size: 0,
        ultimate: false,
        sigs,
        ca,
    };
    Ok((path_info, nar))
}
