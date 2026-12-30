//! Binary format of the cache entry files: a tag byte per record, LEB128
//! lengths, raw bytes. One format version byte leads every file.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::ops::Range;
use std::path::PathBuf;
use std::str;
use std::sync::Arc;

use super::{Digest32, Filtered, Kind, Obs, Query};
use crate::builtins::derivation::{DrvInfo, DrvState, drv_references};
use crate::fetch::http::Url;
use crate::store::drv::{DrvHash, DrvHashCache, DrvHashKind};
use crate::store::hash::{Hash, HashAlgo};
use crate::store::narinfo::{Fetched, NarInfo};
use crate::store::path::StorePath;
use crate::store::source::{Accepted, SourceKind, SourceOrigin, Src, SrcPath};
use crate::syntax::symbol::FxHashMap;
use crate::sys::OsStringExt;

const VERSION: u8 = 7;

struct Enc(Vec<u8>);

impl Enc {
    fn new() -> Enc {
        let mut e = Enc(Vec::new());
        e.u8(VERSION);
        e
    }

    fn u8(&mut self, b: u8) {
        self.0.push(b);
    }

    fn u64(&mut self, mut n: u64) {
        loop {
            let b = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                self.0.push(b);
                return;
            }
            self.0.push(b | 0x80);
        }
    }

    fn i64(&mut self, n: i64) {
        self.u64(n as u64);
    }

    fn bytes(&mut self, b: &[u8]) {
        self.u64(b.len() as u64);
        self.0.extend_from_slice(b);
    }

    fn opt_bytes(&mut self, b: Option<&[u8]>) {
        match b {
            Some(b) => {
                self.u8(1);
                self.bytes(b);
            }
            None => self.u8(0),
        }
    }

    fn digest(&mut self, d: &Digest32) {
        self.0.extend_from_slice(d);
    }

    fn list(&mut self, items: impl ExactSizeIterator<Item = impl AsRef<[u8]>>) {
        self.u64(items.len() as u64);
        for i in items {
            self.bytes(i.as_ref());
        }
    }

    fn store_paths(&mut self, paths: &BTreeSet<StorePath>) {
        self.list(paths.iter().map(|p| p.base_name().as_bytes()));
    }
}

struct Dec<'a> {
    b: &'a [u8],
    i: usize,
}

type R<T> = Result<T, ()>;

impl<'a> Dec<'a> {
    fn new(b: &'a [u8]) -> R<Dec<'a>> {
        let mut d = Dec { b, i: 0 };
        if d.u8()? != VERSION {
            return Err(());
        }
        Ok(d)
    }

    fn done(&self) -> bool {
        self.i >= self.b.len()
    }

    fn u8(&mut self) -> R<u8> {
        let b = *self.b.get(self.i).ok_or(())?;
        self.i += 1;
        Ok(b)
    }

    fn u64(&mut self) -> R<u64> {
        let mut n = 0u64;
        let mut shift = 0;
        loop {
            let b = self.u8()?;
            if shift == 63 && b > 1 {
                return Err(());
            }
            n |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(n);
            }
            shift += 7;
        }
    }

    fn count(&mut self) -> R<usize> {
        let n = usize::try_from(self.u64()?).map_err(|_| ())?;
        (n <= self.b.len() - self.i).then_some(n).ok_or(())
    }

    fn i64(&mut self) -> R<i64> {
        Ok(self.u64()? as i64)
    }

    fn bytes_range(&mut self) -> R<Range<usize>> {
        let n = self.count()?;
        let start = self.i;
        self.i += n;
        Ok(start..self.i)
    }

    fn bytes(&mut self) -> R<&'a [u8]> {
        let r = self.bytes_range()?;
        Ok(&self.b[r])
    }

    fn skip_opt_bytes(&mut self) -> R<()> {
        match self.u8()? {
            0 => Ok(()),
            1 => {
                self.bytes_range()?;
                Ok(())
            }
            _ => Err(()),
        }
    }

    fn skip_list(&mut self) -> R<()> {
        let n = self.count()?;
        for _ in 0..n {
            self.bytes_range()?;
        }
        Ok(())
    }

    fn vec(&mut self) -> R<Vec<u8>> {
        Ok(self.bytes()?.to_vec())
    }

    fn opt_vec(&mut self) -> R<Option<Vec<u8>>> {
        Ok(match self.u8()? {
            0 => None,
            1 => Some(self.vec()?),
            _ => return Err(()),
        })
    }

    fn digest(&mut self) -> R<Digest32> {
        let s = self.b.get(self.i..self.i + 32).ok_or(())?;
        self.i += 32;
        let mut d = [0u8; 32];
        d.copy_from_slice(s);
        Ok(d)
    }

    fn list(&mut self) -> R<Vec<Vec<u8>>> {
        let n = self.count()?;
        let mut v = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            v.push(self.vec()?);
        }
        Ok(v)
    }

    fn store_paths(&mut self) -> R<BTreeSet<StorePath>> {
        let n = self.count()?;
        (0..n).map(|_| store_path(self.bytes()?)).collect()
    }
}

const REGULAR_FILE: u8 = 13;

fn put_obs(e: &mut Enc, o: &Obs) {
    match o {
        Obs::File {
            path,
            follow,
            size,
            mtime_ns,
            ctime_ns,
            dev,
            ino,
            hash,
        } => {
            e.u8(if *follow { 0 } else { REGULAR_FILE });
            e.bytes(path);
            e.u64(*size);
            e.i64(*mtime_ns);
            e.i64(*ctime_ns);
            e.u64(*dev);
            e.u64(*ino);
            e.digest(hash);
        }
        Obs::Dir { path, hash } => {
            e.u8(1);
            e.bytes(path);
            e.digest(hash);
        }
        Obs::Stat { path, follow, kind } => {
            e.u8(2);
            e.bytes(path);
            e.u8(u8::from(*follow));
            e.u8(kind.to_u8());
        }
        Obs::Tree {
            root,
            nar_hash,
            stat_hash,
            filtered,
            newest,
        } => {
            e.u8(3);
            e.bytes(root);
            e.digest(nar_hash);
            e.digest(stat_hash);
            match filtered {
                None => e.u8(0),
                Some(f) => {
                    e.u8(1);
                    match f.seen_hash {
                        Some(h) => {
                            e.u8(1);
                            e.digest(&h);
                        }
                        None => e.u8(0),
                    }
                    e.list(f.accepted.iter());
                }
            }
            match newest {
                None => e.u8(0),
                Some(n) => {
                    e.u8(1);
                    e.i64(*n);
                }
            }
        }
        Obs::Canon { path, target } => {
            e.u8(4);
            e.bytes(path);
            e.opt_bytes(target.as_deref());
        }
        Obs::ReadLink { path, target } => {
            e.u8(8);
            e.bytes(path);
            e.opt_bytes(target.as_deref());
        }
        Obs::Env { name, value } => {
            e.u8(5);
            e.bytes(name);
            match value {
                None => e.u8(0),
                Some(h) => {
                    e.u8(1);
                    e.digest(h);
                }
            }
        }
        Obs::Cmd { dir, query, hash } => {
            e.u8(6);
            e.bytes(dir);
            e.u8(query.to_u8());
            e.digest(hash);
        }
        Obs::Input { entry, version } => {
            e.u8(7);
            e.bytes(entry);
            e.u8(*version);
        }
        Obs::RevMapping { key, size, hash } => {
            e.u8(9);
            e.digest(key);
            e.u64(*size);
            e.digest(hash);
        }
    }
}

fn get_obs(d: &mut Dec<'_>) -> R<Obs> {
    Ok(match d.u8()? {
        tag @ (0 | REGULAR_FILE) => Obs::File {
            path: d.vec()?,
            follow: tag == 0,
            size: d.u64()?,
            mtime_ns: d.i64()?,
            ctime_ns: d.i64()?,
            dev: d.u64()?,
            ino: d.u64()?,
            hash: d.digest()?,
        },
        1 => Obs::Dir {
            path: d.vec()?,
            hash: d.digest()?,
        },
        2 => Obs::Stat {
            path: d.vec()?,
            follow: d.u8()? != 0,
            kind: Kind::from_u8(d.u8()?).ok_or(())?,
        },
        3 => {
            let root = d.vec()?;
            let nar_hash = d.digest()?;
            let stat_hash = d.digest()?;
            let filtered = match d.u8()? {
                0 => None,
                1 => Some(Filtered {
                    seen_hash: match d.u8()? {
                        0 => None,
                        1 => Some(d.digest()?),
                        _ => return Err(()),
                    },
                    accepted: d.list()?,
                }),
                _ => return Err(()),
            };
            let newest = match d.u8()? {
                0 => None,
                1 => Some(d.i64()?),
                _ => return Err(()),
            };
            Obs::Tree {
                root,
                nar_hash,
                stat_hash,
                filtered,
                newest,
            }
        }
        4 => Obs::Canon {
            path: d.vec()?,
            target: d.opt_vec()?,
        },
        8 => Obs::ReadLink {
            path: d.vec()?,
            target: d.opt_vec()?,
        },
        5 => Obs::Env {
            name: d.vec()?,
            value: match d.u8()? {
                0 => None,
                1 => Some(d.digest()?),
                _ => return Err(()),
            },
        },
        6 => Obs::Cmd {
            dir: d.vec()?,
            query: Query::from_u8(d.u8()?).ok_or(())?,
            hash: d.digest()?,
        },
        7 => Obs::Input {
            entry: d.vec()?,
            version: d.u8()?,
        },
        9 => Obs::RevMapping {
            key: d.digest()?,
            size: d.u64()?,
            hash: d.digest()?,
        },
        _ => return Err(()),
    })
}

/// Encode a single observation.
pub fn encode_obs(o: &Obs) -> Vec<u8> {
    let mut e = Enc(Vec::new());
    put_obs(&mut e, o);
    e.0
}

pub fn encode_readset(obs: &[Obs]) -> Vec<u8> {
    let mut e = Enc::new();
    e.u64(obs.len() as u64);
    for o in obs {
        put_obs(&mut e, o);
    }
    e.0
}

pub fn decode_readset(b: &[u8]) -> Option<Vec<Obs>> {
    let mut d = Dec::new(b).ok()?;
    let n = d.count().ok()?;
    let mut v = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        v.push(get_obs(&mut d).ok()?);
    }
    d.done().then_some(v)
}

fn encode_drv_entry(
    e: &mut Enc,
    p: &StorePath,
    info: &DrvInfo,
    references: &BTreeSet<StorePath>,
    aterm: &[u8],
) {
    e.bytes(p.base_name().as_bytes());
    e.list(info.outputs.iter().map(String::as_bytes));
    e.store_paths(references);
    e.bytes(aterm);
    e.opt_bytes(info.attr.as_deref().map(str::as_bytes));
}

/// Every drv this evaluation produced (the ones with an ATerm); drvs read from
/// `/nix/store` are re-read by the planner.
pub fn encode_drvs(drvs: &FxHashMap<StorePath, DrvInfo>) -> Vec<u8> {
    let mut e = Enc::new();
    let mut items: Vec<(&StorePath, &DrvInfo)> =
        drvs.iter().filter(|(_, i)| i.aterm.is_some()).collect();
    items.sort_by(|a, b| a.0.cmp(b.0));
    e.u64(items.len() as u64);
    for (p, info) in items {
        let aterm = info.aterm.as_deref().map(Vec::as_slice).unwrap_or_default();
        encode_drv_entry(&mut e, p, info, &info.references, aterm);
    }
    e.0
}

/// Like [`encode_drvs`], but a derivation that `keep_drv` kept without its
/// text gets the text and the references from the kept `Derivation`.
/// `None` when one cannot be rendered.
pub(crate) fn encode_drv_state(state: &DrvState) -> Option<Vec<u8>> {
    let drvs = state.drvs.lock();
    let mut items: Vec<_> = (drvs.iter())
        .filter_map(|(p, info)| match &info.aterm {
            Some(aterm) => Some((p, info, Ok(aterm))),
            None => Some((p, info, Err(state.parsed(p)?))),
        })
        .collect();
    items.sort_by(|a, b| a.0.cmp(b.0));
    let mut e = Enc::new();
    e.u64(items.len() as u64);
    for (p, info, text) in items {
        match text {
            Ok(aterm) => encode_drv_entry(&mut e, p, info, &info.references, aterm),
            Err(drv) => drv
                .with_aterm(|t| encode_drv_entry(&mut e, p, info, &drv_references(&drv), t))
                .ok()?,
        }
    }
    Some(e.0)
}

fn store_path(b: &[u8]) -> R<StorePath> {
    StorePath::from_base_name(str::from_utf8(b).map_err(|_| ())?).map_err(|_| ())
}

pub fn decode_drvs(b: &[u8]) -> Option<FxHashMap<StorePath, DrvInfo>> {
    let mut d = Dec::new(b).ok()?;
    let n = d.count().ok()?;
    let mut m = FxHashMap::with_capacity_and_hasher(n.min(1 << 20), Default::default());
    for _ in 0..n {
        let p = store_path(d.bytes().ok()?).ok()?;
        let outputs: BTreeSet<String> = d
            .list()
            .ok()?
            .into_iter()
            .map(|o| String::from_utf8(o).ok())
            .collect::<Option<_>>()?;
        let references = d.store_paths().ok()?;
        let aterm = d.vec().ok()?;
        let attr = match d.opt_vec().ok()? {
            Some(a) => Some(String::from_utf8(a).ok()?),
            None => None,
        };
        m.insert(
            p,
            DrvInfo {
                outputs,
                references,
                aterm: Some(Arc::new(aterm)),
                pos: None,
                attr,
                source: None,
            },
        );
    }
    d.done().then_some(m)
}

struct DrvSpan {
    name: Range<usize>,
    #[cfg(not(target_os = "wasi"))]
    refs: usize,
    aterm: Range<usize>,
}

/// Byte-offset index over an encoded `Part::Drvs` slice, allowing single
/// derivations to be read without copying or decoding the rest of the table.
pub(crate) struct DrvIndex(Vec<DrvSpan>);

impl DrvIndex {
    pub(crate) fn build(b: &[u8]) -> Option<Self> {
        let mut d = Dec::new(b).ok()?;
        let n = d.count().ok()?;
        let mut spans = Vec::with_capacity(n.min(1 << 20));
        for _ in 0..n {
            let name = d.bytes_range().ok()?;
            str::from_utf8(&b[name.clone()]).ok()?;
            d.skip_list().ok()?;
            #[cfg(not(target_os = "wasi"))]
            let refs = d.i;
            d.skip_list().ok()?;
            let aterm = d.bytes_range().ok()?;
            d.skip_opt_bytes().ok()?;
            spans.push(DrvSpan {
                name,
                #[cfg(not(target_os = "wasi"))]
                refs,
                aterm,
            });
        }
        if !d.done() {
            return None;
        }
        spans.sort_unstable_by(|x, y| b[x.name.clone()].cmp(&b[y.name.clone()]));
        Some(Self(spans))
    }

    pub(crate) fn iter<'a>(
        &'a self,
        b: &'a [u8],
    ) -> impl Iterator<Item = (StorePath, &'a [u8])> + 'a {
        self.0.iter().filter_map(|s| {
            let path = store_path(b.get(s.name.clone())?).ok()?;
            Some((path, b.get(s.aterm.clone())?))
        })
    }
}

#[cfg(not(target_os = "wasi"))]
impl DrvIndex {
    fn find(&self, b: &[u8], path: &StorePath) -> Option<&DrvSpan> {
        let key = path.base_name().as_bytes();
        let idx = self
            .0
            .binary_search_by(|s| b[s.name.clone()].cmp(key))
            .ok()?;
        self.0.get(idx)
    }

    pub(crate) fn aterm<'a>(&self, b: &'a [u8], path: &StorePath) -> Option<&'a [u8]> {
        let span = self.find(b, path)?;
        b.get(span.aterm.clone())
    }

    pub(crate) fn aterm_and_refs<'a>(
        &self,
        b: &'a [u8],
        path: &StorePath,
    ) -> Option<(&'a [u8], BTreeSet<StorePath>)> {
        let span = self.find(b, path)?;
        let mut d = Dec { b, i: span.refs };
        let refs = d.store_paths().ok()?;
        Some((b.get(span.aterm.clone())?, refs))
    }
}

fn put_hash(e: &mut Enc, h: &Hash) {
    let tag = match h.algo {
        HashAlgo::Md5 => 0,
        HashAlgo::Sha1 => 1,
        HashAlgo::Sha256 => 2,
        HashAlgo::Sha512 => 3,
        HashAlgo::Blake3 => 4,
    };
    e.u8(tag);
    e.bytes(h.bytes());
}

fn get_hash_algo(d: &mut Dec<'_>) -> R<HashAlgo> {
    Ok(match d.u8()? {
        0 => HashAlgo::Md5,
        1 => HashAlgo::Sha1,
        2 => HashAlgo::Sha256,
        3 => HashAlgo::Sha512,
        4 => HashAlgo::Blake3,
        _ => return Err(()),
    })
}

fn get_hash(d: &mut Dec<'_>) -> R<Hash> {
    let algo = get_hash_algo(d)?;
    Hash::from_bytes(algo, d.bytes()?).map_err(|_| ())
}

#[cfg(not(target_os = "wasi"))]
fn skip_hash(d: &mut Dec<'_>) -> R<()> {
    let algo = get_hash_algo(d)?;
    let raw = d.bytes()?;
    (raw.len() == algo.size()).then_some(()).ok_or(())
}

fn drv_hash_tag(tag: u8) -> R<(DrvHashKind, bool)> {
    Ok(match tag {
        0 => (DrvHashKind::Regular, false),
        1 => (DrvHashKind::Deferred, false),
        2 => (DrvHashKind::Regular, true),
        3 => (DrvHashKind::Deferred, true),
        _ => return Err(()),
    })
}

fn get_drv_hash(d: &mut Dec<'_>) -> R<DrvHash> {
    let (kind, shared) = drv_hash_tag(d.u8()?)?;
    let mut hashes = BTreeMap::new();
    if shared {
        let names = d.list()?;
        if names.is_empty() {
            return Err(());
        }
        let hash = get_hash(d)?;
        for name in names {
            hashes.insert(String::from_utf8(name).map_err(|_| ())?, hash);
        }
    } else {
        let n = d.count()?;
        for _ in 0..n {
            let name = String::from_utf8(d.vec()?).map_err(|_| ())?;
            hashes.insert(name, get_hash(d)?);
        }
    }
    Ok(DrvHash::new(hashes, kind))
}

#[cfg(not(target_os = "wasi"))]
fn skip_drv_hash(d: &mut Dec<'_>) -> R<()> {
    let (_, shared) = drv_hash_tag(d.u8()?)?;
    if shared {
        let n = d.count()?;
        if n == 0 {
            return Err(());
        }
        for _ in 0..n {
            str::from_utf8(d.bytes()?).map_err(|_| ())?;
        }
        skip_hash(d)
    } else {
        let n = d.count()?;
        for _ in 0..n {
            str::from_utf8(d.bytes()?).map_err(|_| ())?;
            skip_hash(d)?;
        }
        Ok(())
    }
}

/// Memoized `hash_derivation_modulo` results, storing one digest per
/// derivation when every output shares it.
pub fn encode_drv_hashes(cache: &DrvHashCache) -> Vec<u8> {
    let mut e = Enc::new();
    let mut items: Vec<_> = cache.iter().collect();
    items.sort_by(|a, b| a.0.cmp(b.0));
    e.u64(items.len() as u64);
    for (p, h) in items {
        e.bytes(p.base_name().as_bytes());
        let kind_bit = u8::from(h.kind == DrvHashKind::Deferred);
        if h.hex.is_some()
            && let Some(first) = h.hashes.values().next()
        {
            e.u8(kind_bit | 2);
            e.list(h.hashes.keys().map(String::as_bytes));
            put_hash(&mut e, first);
        } else {
            e.u8(kind_bit);
            e.u64(h.hashes.len() as u64);
            for (name, hash) in &h.hashes {
                e.bytes(name.as_bytes());
                put_hash(&mut e, hash);
            }
        }
    }
    e.0
}

pub fn decode_drv_hashes(b: &[u8]) -> Option<DrvHashCache> {
    let mut d = Dec::new(b).ok()?;
    let n = d.count().ok()?;
    let mut out = DrvHashCache::new();
    for _ in 0..n {
        let p = store_path(d.bytes().ok()?).ok()?;
        let h = get_drv_hash(&mut d).ok()?;
        out.insert(p, Arc::new(h));
    }
    d.done().then_some(out)
}

/// Byte-offset index over an encoded `Part::DrvHashes` slice.
#[cfg(not(target_os = "wasi"))]
pub(crate) struct DrvHashIndex(Vec<(Range<usize>, usize)>);

#[cfg(not(target_os = "wasi"))]
impl DrvHashIndex {
    pub(crate) fn build(b: &[u8]) -> Option<Self> {
        let mut d = Dec::new(b).ok()?;
        let n = d.count().ok()?;
        let mut spans = Vec::with_capacity(n.min(1 << 20));
        for _ in 0..n {
            let name = d.bytes_range().ok()?;
            str::from_utf8(&b[name.clone()]).ok()?;
            let value = d.i;
            skip_drv_hash(&mut d).ok()?;
            spans.push((name, value));
        }
        if !d.done() {
            return None;
        }
        spans.sort_unstable_by(|x, y| b[x.0.clone()].cmp(&b[y.0.clone()]));
        Some(Self(spans))
    }

    pub(crate) fn get(&self, b: &[u8], path: &StorePath) -> Option<DrvHash> {
        let key = path.base_name().as_bytes();
        let idx = self.0.binary_search_by(|s| b[s.0.clone()].cmp(key)).ok()?;
        let value = self.0.get(idx)?.1;
        get_drv_hash(&mut Dec { b, i: value }).ok()
    }
}

/// Each path `builtins.fetchClosure` checked, as its cache and narinfo text.
pub fn encode_fetched(fetched: &HashMap<StorePath, Arc<Fetched>>) -> Vec<u8> {
    let mut e = Enc::new();
    let mut items: Vec<&Arc<Fetched>> = fetched.values().collect();
    items.sort_by(|a, b| a.info.path.cmp(&b.info.path));
    e.u64(items.len() as u64);
    for f in items {
        e.bytes(f.store.for_disk().as_bytes());
        e.bytes(f.info.to_text().as_bytes());
    }
    e.0
}

pub fn decode_fetched(b: &[u8]) -> Option<HashMap<StorePath, Arc<Fetched>>> {
    let mut d = Dec::new(b).ok()?;
    let n = d.count().ok()?;
    let mut m = HashMap::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        let store = String::from_utf8(d.vec().ok()?).ok()?;
        let text = String::from_utf8(d.vec().ok()?).ok()?;
        let info = NarInfo::parse(&text, &store).ok()?;
        let store = Url::parse(&store).ok()?;
        m.insert(info.path.clone(), Arc::new(Fetched { store, info }));
    }
    d.done().then_some(m)
}

pub fn encode_sources(sources: &HashMap<StorePath, SourceOrigin>) -> Vec<u8> {
    let mut e = Enc::new();
    let mut items: Vec<(&StorePath, &SourceOrigin)> = sources.iter().collect();
    items.sort_by(|a, b| a.0.cmp(b.0));
    e.u64(items.len() as u64);
    for (p, o) in items {
        e.bytes(p.base_name().as_bytes());
        match &o.at.src {
            Src::Fs { root, accepted } => {
                e.u8(0);
                e.bytes(root.as_os_str().as_encoded_bytes());
                accepted_set(&mut e, accepted);
            }
            Src::Spool { name, accepted } => {
                e.u8(1);
                e.bytes(name.as_bytes());
                accepted_set(&mut e, accepted);
            }
            Src::Mem(contents) => {
                e.u8(2);
                e.bytes(contents);
            }
        }
        e.bytes(&o.at.rel);
        match &o.kind {
            SourceKind::Source => e.u8(0),
            SourceKind::Text { references } => {
                e.u8(1);
                e.store_paths(references);
            }
            SourceKind::Flat { hash } => {
                e.u8(2);
                e.bytes(hash.algo.name().as_bytes());
                e.bytes(hash.bytes());
            }
        }
        match &o.nar {
            None => e.u8(0),
            Some((hash, size)) => {
                e.u8(1);
                e.bytes(hash.bytes());
                e.u64(*size);
            }
        }
    }
    e.0
}

fn path_buf(b: &[u8]) -> PathBuf {
    PathBuf::from(<std::ffi::OsStr as crate::sys::OsStrExt>::from_bytes(b))
}

fn accepted_set(e: &mut Enc, accepted: &Accepted) {
    match accepted {
        None => e.u8(0),
        Some(a) => {
            e.u8(1);
            let mut paths: Vec<_> = a.iter().map(|p| p.as_os_str().as_encoded_bytes()).collect();
            paths.sort_unstable();
            e.list(paths.into_iter());
        }
    }
}

fn read_accepted(d: &mut Dec<'_>) -> Option<Accepted> {
    match d.u8().ok()? {
        0 => Some(None),
        1 => Some(Some(Arc::new(
            d.list()
                .ok()?
                .into_iter()
                .map(|p| PathBuf::from(OsString::from_vec(p)))
                .collect(),
        ))),
        _ => None,
    }
}

pub fn decode_sources(b: &[u8]) -> Option<HashMap<StorePath, SourceOrigin>> {
    let mut d = Dec::new(b).ok()?;
    let n = d.count().ok()?;
    let mut m = HashMap::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        let p = store_path(d.bytes().ok()?).ok()?;
        let src = match d.u8().ok()? {
            0 => Src::Fs {
                root: path_buf(d.bytes().ok()?),
                accepted: read_accepted(&mut d)?,
            },
            1 => Src::Spool {
                name: String::from_utf8(d.vec().ok()?).ok()?,
                accepted: read_accepted(&mut d)?,
            },
            2 => Src::Mem(Arc::new(d.vec().ok()?)),
            _ => return None,
        };
        let at = SrcPath {
            src,
            rel: d.vec().ok()?,
        };
        let kind = match d.u8().ok()? {
            0 => SourceKind::Source,
            1 => SourceKind::Text {
                references: d.store_paths().ok()?,
            },
            2 => {
                let algo = HashAlgo::parse(str::from_utf8(d.bytes().ok()?).ok()?)?;
                SourceKind::Flat {
                    hash: Hash::from_bytes(algo, d.bytes().ok()?).ok()?,
                }
            }
            _ => return None,
        };
        let nar = match d.u8().ok()? {
            0 => None,
            1 => Some((
                Hash::from_bytes(HashAlgo::Sha256, d.bytes().ok()?).ok()?,
                d.u64().ok()?,
            )),
            _ => return None,
        };
        m.insert(p, SourceOrigin { at, kind, nar });
    }
    d.done().then_some(m)
}

pub fn encode_store_paths(paths: &BTreeSet<StorePath>) -> Vec<u8> {
    let mut e = Enc::new();
    e.store_paths(paths);
    e.0
}

pub fn decode_store_paths(b: &[u8]) -> Option<BTreeSet<StorePath>> {
    let mut d = Dec::new(b).ok()?;
    let paths = d.store_paths().ok()?;
    d.done().then_some(paths)
}

/// The roots `iets build` resolved: drv path and the output named by context.
pub fn encode_roots(roots: &[(StorePath, Option<String>)]) -> Vec<u8> {
    let mut e = Enc::new();
    e.u64(roots.len() as u64);
    for (p, out) in roots {
        e.bytes(p.base_name().as_bytes());
        e.opt_bytes(out.as_deref().map(str::as_bytes));
    }
    e.0
}

pub fn decode_roots(b: &[u8]) -> Option<Vec<(StorePath, Option<String>)>> {
    let mut d = Dec::new(b).ok()?;
    let n = d.count().ok()?;
    let mut v = Vec::with_capacity(n.min(1 << 16));
    for _ in 0..n {
        let p = store_path(d.bytes().ok()?).ok()?;
        let out = match d.opt_vec().ok()? {
            Some(o) => Some(String::from_utf8(o).ok()?),
            None => None,
        };
        v.push((p, out));
    }
    d.done().then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;
    use std::path::Path;

    use crate::store::nar;

    #[test]
    fn trace_count_must_fit_the_remaining_payload() {
        assert!(decode_readset(&[7, 0x80, 0]).unwrap().is_empty());
        let mut overflow = vec![VERSION];
        overflow.extend([0x80; 9]);
        overflow.push(2); // 2^64 records would wrap to an empty readset
        assert!(decode_readset(&overflow).is_none());
        let mut d = Dec::new(&[7, 0x80, 0x80, 0x40]).unwrap();
        assert!(d.count().is_err());
    }

    #[test]
    fn a_fetched_store_is_written_without_its_credentials() {
        let text = "StorePath: /nix/store/00000000000000000000000000000000-x\nURL: nar/x.nar\n\
                    NarHash: sha256:0000000000000000000000000000000000000000000000000000\n\
                    NarSize: 8\nReferences: \n";
        let info = NarInfo::parse(text, "x").unwrap();
        let store = Url::parse("https://user:s3cret@cache.example/sub").unwrap();
        let fetched = [(info.path.clone(), Arc::new(Fetched { store, info }))].into();
        let bytes = encode_fetched(&fetched);
        assert!(!String::from_utf8_lossy(&bytes).contains("s3cret"));
        let read = decode_fetched(&bytes).unwrap();
        let store = &read.values().next().unwrap().store;
        assert_eq!(store.for_request(), "https://cache.example/sub");
    }

    #[test]
    fn readset_roundtrip() {
        let obs = vec![
            Obs::File {
                path: b"/a".to_vec(),
                follow: true,
                size: 3,
                mtime_ns: -5,
                ctime_ns: -4,
                dev: 66,
                ino: 1 << 40,
                hash: [7; 32],
            },
            Obs::Dir {
                path: b"/d".to_vec(),
                hash: [1; 32],
            },
            Obs::Stat {
                path: b"/s".to_vec(),
                follow: true,
                kind: Kind::Symlink,
            },
            Obs::Tree {
                root: b"/t".to_vec(),
                nar_hash: [2; 32],
                stat_hash: [3; 32],
                filtered: Some(Filtered {
                    seen_hash: Some([4; 32]),
                    accepted: vec![b"/t/x".to_vec()],
                }),
                newest: Some(-7),
            },
            Obs::Canon {
                path: b"/c".to_vec(),
                target: None,
            },
            Obs::Env {
                name: b"HOME".to_vec(),
                value: Some([9; 32]),
            },
        ];
        let b = encode_readset(&obs);
        assert_eq!(decode_readset(&b).unwrap(), obs);
        assert!(decode_readset(&b[..b.len() - 1]).is_none());
    }

    #[cfg(not(target_os = "wasi"))]
    #[test]
    fn drv_hashes_and_indexes_roundtrip() {
        let p1 = StorePath::from_base_name("a3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-a.drv").unwrap();
        let p2 = StorePath::from_base_name("b3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-b.drv").unwrap();
        let p3 = StorePath::from_base_name("c3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-c.drv").unwrap();
        let missing = StorePath::from_base_name("d3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-d.drv").unwrap();
        let h1 = nar::nar_hash_of_string(b"one");
        let h2 = nar::nar_hash_of_string(b"two");

        let mut cache = DrvHashCache::new();
        let shared = Arc::new(DrvHash::new(
            [("dev".into(), h1), ("out".into(), h1)].into(),
            DrvHashKind::Regular,
        ));
        let distinct = Arc::new(DrvHash::new(
            [("a".into(), h1), ("b".into(), h2)].into(),
            DrvHashKind::Regular,
        ));
        let deferred = Arc::new(DrvHash::new(BTreeMap::new(), DrvHashKind::Deferred));
        cache.insert(p1.clone(), Arc::clone(&shared));
        cache.insert(p2.clone(), Arc::clone(&distinct));
        cache.insert(p3.clone(), Arc::clone(&deferred));

        let encoded = encode_drv_hashes(&cache);
        let decoded = decode_drv_hashes(&encoded).unwrap();
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded.get(&p1), Some(&shared));
        assert_eq!(decoded.get(&p2), Some(&distinct));
        assert_eq!(decoded.get(&p3), Some(&deferred));

        let hidx = DrvHashIndex::build(&encoded).unwrap();
        assert_eq!(hidx.get(&encoded, &p1).as_ref(), Some(shared.as_ref()));
        assert_eq!(hidx.get(&encoded, &p2).as_ref(), Some(distinct.as_ref()));
        assert_eq!(hidx.get(&encoded, &p3).as_ref(), Some(deferred.as_ref()));
        assert_eq!(hidx.get(&encoded, &missing), None);

        let mut drvs = FxHashMap::default();
        drvs.insert(
            p2.clone(),
            DrvInfo {
                outputs: ["out".into()].into(),
                references: [p1.clone()].into(),
                aterm: Some(Arc::new(b"Derive(b)".to_vec())),
                pos: None,
                attr: Some("b".into()),
                source: None,
            },
        );
        let drv_bytes = encode_drvs(&drvs);
        let didx = DrvIndex::build(&drv_bytes).unwrap();
        assert_eq!(didx.aterm(&drv_bytes, &p2), Some(&b"Derive(b)"[..]));
        assert_eq!(didx.aterm(&drv_bytes, &missing), None);
        assert_eq!(
            didx.aterm_and_refs(&drv_bytes, &p2),
            Some((&b"Derive(b)"[..], [p1].into()))
        );
        assert_eq!(didx.iter(&drv_bytes).count(), 1);
    }

    #[test]
    fn drvs_sources_roots_roundtrip() {
        let p = StorePath::from_base_name("a3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-x.drv").unwrap();
        let s = StorePath::from_base_name("a3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-src").unwrap();
        let mut drvs = FxHashMap::default();
        drvs.insert(
            p.clone(),
            DrvInfo {
                outputs: ["out".to_string()].into(),
                references: [s.clone()].into(),
                aterm: Some(Arc::new(b"Derive(...)".to_vec())),
                pos: None,
                attr: None,
                source: None,
            },
        );
        drvs.insert(
            s.clone(),
            DrvInfo {
                outputs: BTreeSet::new(),
                references: BTreeSet::new(),
                aterm: None,
                pos: None,
                attr: None,
                source: None,
            },
        );
        let back = decode_drvs(&encode_drvs(&drvs)).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(
            back[&p].aterm.as_ref().map(|a| a.as_slice()),
            Some(&b"Derive(...)"[..])
        );
        assert_eq!(back[&p].references, [s.clone()].into());

        let i = StorePath::from_base_name("a3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-input").unwrap();
        let hash = nar::nar_hash_of_string(b"x");
        let mut sources = HashMap::new();
        sources.insert(
            s.clone(),
            SourceOrigin::tree(
                SrcPath::fs("/tmp/x", Some(Arc::new([PathBuf::from("/tmp/x/a")].into()))),
                hash,
                152,
            ),
        );
        sources.insert(
            p.clone(),
            SourceOrigin::text(b"hi".to_vec(), [s.clone()].into()),
        );
        sources.insert(
            i.clone(),
            SourceOrigin::tree(
                SrcPath::spool(i.base_name(), b"lib")
                    .filtered(Some(Arc::new([PathBuf::from("/lib")].into()))),
                hash,
                7,
            ),
        );
        let f = StorePath::from_base_name("3ay25cl2lpykmx07i7m22qxz7zwzqmvy-hello.txt").unwrap();
        let flat = Hash::parse_any(
            "113a52l57f2jv9fh9igj2xh2mi0is40flxbkqi69wbh7nlybkcbm",
            Some(HashAlgo::Sha256),
        )
        .unwrap();
        sources.insert(
            f.clone(),
            SourceOrigin::flat(SrcPath::spool(f.base_name(), b""), flat, hash, 9),
        );
        let back = decode_sources(&encode_sources(&sources)).unwrap();
        assert_eq!(
            (back[&f].kind.clone(), back[&f].nar),
            (SourceKind::Flat { hash: flat }, Some((hash, 9)))
        );
        let o = &back[&s];
        assert_eq!(o.at.local(), Some(PathBuf::from("/tmp/x")));
        assert!(!o.at.accepts(Path::new("/tmp/x/b")) && o.at.accepts(Path::new("/tmp/x/a")));
        assert_eq!(
            (o.kind.clone(), o.nar),
            (SourceKind::Source, Some((hash, 152)))
        );
        let o = &back[&p];
        assert!(matches!(&o.at.src, Src::Mem(c) if c.as_slice() == b"hi"));
        assert_eq!(o.text_refs(), Some(&[s.clone()].into()));
        assert_eq!(o.nar, None);
        let o = &back[&i];
        assert!(matches!(&o.at.src, Src::Spool { name, .. } if name == i.base_name()));
        assert_eq!((o.at.rel.as_slice(), o.nar), (&b"lib"[..], Some((hash, 7))));
        assert!(o.at.accepts(Path::new("/lib")) && !o.at.accepts(Path::new("/lib/x")));

        let roots = vec![(p.clone(), Some("out".to_string())), (p, None)];
        assert_eq!(decode_roots(&encode_roots(&roots)).unwrap(), roots);
    }

    fn bytes(tc: &TestCase) -> Vec<u8> {
        tc.draw(gs::binary().max_size(4))
    }

    fn digest(tc: &TestCase) -> Digest32 {
        tc.draw(gs::arrays(gs::integers::<u8>()))
    }

    fn opt<T>(tc: &TestCase, f: impl FnOnce(&TestCase) -> T) -> Option<T> {
        tc.draw(gs::booleans()).then(|| f(tc))
    }

    fn int(tc: &TestCase) -> i64 {
        tc.draw(gs::integers::<i64>())
    }

    fn obs(tc: &TestCase) -> Obs {
        match tc.draw(gs::integers::<u8>().max_value(8)) {
            0 => Obs::File {
                follow: tc.draw(gs::booleans()),
                path: bytes(tc),
                size: int(tc) as u64,
                mtime_ns: int(tc),
                ctime_ns: int(tc),
                dev: int(tc) as u64,
                ino: int(tc) as u64,
                hash: digest(tc),
            },
            1 => Obs::Dir {
                path: bytes(tc),
                hash: digest(tc),
            },
            2 => Obs::Stat {
                path: bytes(tc),
                follow: tc.draw(gs::booleans()),
                kind: Kind::from_u8(tc.draw(gs::integers::<u8>().max_value(4))).unwrap(),
            },
            3 => Obs::Tree {
                root: bytes(tc),
                nar_hash: digest(tc),
                stat_hash: digest(tc),
                filtered: opt(tc, |tc| Filtered {
                    seen_hash: opt(tc, digest),
                    accepted: tc.draw(gs::vecs(gs::binary().max_size(4)).max_size(2)),
                }),
                newest: opt(tc, int),
            },
            4 => Obs::Canon {
                path: bytes(tc),
                target: opt(tc, bytes),
            },
            5 => Obs::Env {
                name: bytes(tc),
                value: opt(tc, digest),
            },
            6 => Obs::Cmd {
                dir: bytes(tc),
                query: tc.draw(gs::sampled_from(&Query::ALL[..])),
                hash: digest(tc),
            },
            7 => Obs::Input {
                entry: bytes(tc),
                version: tc.draw(gs::integers()),
            },
            _ => Obs::RevMapping {
                key: digest(tc),
                size: tc.draw(gs::integers::<u64>()),
                hash: digest(tc),
            },
        }
    }

    fn readset(tc: &TestCase) -> Vec<Obs> {
        let n = tc.draw(gs::integers::<usize>().max_value(3));
        (0..n).map(|_| obs(tc)).collect()
    }

    /// `good` with a few bytes changed, cut short, or with bytes added.
    fn damage(tc: &TestCase, good: &[u8]) -> Vec<u8> {
        let mut b = good.to_vec();
        for _ in 0..tc.draw(gs::integers::<u8>().min_value(1).max_value(3)) {
            let at = tc.draw(gs::integers::<usize>().max_value(b.len()));
            let byte = tc.draw(gs::integers::<u8>());
            match tc.draw(gs::integers::<u8>().max_value(2)) {
                0 => b.truncate(at),
                1 => b.insert(at, byte),
                _ if at < b.len() => b[at] = byte,
                _ => {}
            }
        }
        b
    }

    /// Every encoded observation decodes to its original value.
    #[hegel::test(test_cases = 1000)]
    fn any_observation_round_trips(tc: TestCase) {
        let obs = readset(&tc);
        assert_eq!(decode_readset(&encode_readset(&obs)).as_ref(), Some(&obs));
        for o in &obs {
            let b = encode_obs(o);
            let mut d = Dec { b: &b, i: 0 };
            assert!(get_obs(&mut d).as_ref() == Ok(o) && d.done());
        }
    }

    /// A cache file is read back from a disk that may have damaged it, so no
    /// bytes may panic a decoder.
    #[hegel::test(test_cases = 1000)]
    fn a_damaged_readset_does_not_panic(tc: TestCase) {
        let good = encode_readset(&readset(&tc));
        let _ = decode_readset(&damage(&tc, &good));
    }

    /// The same for the other files of a cache entry.
    #[hegel::test(test_cases = 1000)]
    fn a_damaged_cache_file_does_not_panic(tc: TestCase) {
        let p = StorePath::from_base_name("a3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-x.drv").unwrap();
        let s = StorePath::from_base_name("a3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-src").unwrap();
        let hash = nar::nar_hash_of_string(b"x");
        let drvs = [(
            p.clone(),
            DrvInfo {
                outputs: ["out".to_string()].into(),
                references: [s.clone()].into(),
                aterm: Some(Arc::new(b"Derive(...)".to_vec())),
                pos: None,
                attr: Some("x".to_string()),
                source: None,
            },
        )]
        .into_iter()
        .collect();
        let accepted = Some(Arc::new([PathBuf::from("/tmp/x/a")].into()));
        let sources = [
            (
                s.clone(),
                SourceOrigin::tree(SrcPath::fs("/tmp/x", accepted), hash, 152),
            ),
            (
                p.clone(),
                SourceOrigin::text(b"hi".to_vec(), [s.clone()].into()),
            ),
            (
                StorePath::from_base_name("a3ck4d9zzk4l1r76rz5zv2wgycmpsy1y-f").unwrap(),
                SourceOrigin::flat(SrcPath::spool(s.base_name(), b"lib"), hash, hash, 9),
            ),
        ]
        .into_iter()
        .collect();
        let mut hashes = DrvHashCache::new();
        hashes.insert(
            p.clone(),
            Arc::new(DrvHash::new(
                [("out".to_string(), hash)].into(),
                DrvHashKind::Regular,
            )),
        );
        let hashes = encode_drv_hashes(&hashes);
        let roots = encode_roots(&[(p.clone(), Some("out".to_string())), (p, None)]);
        let (drvs, sources) = (encode_drvs(&drvs), encode_sources(&sources));
        assert!(decode_drvs(&drvs).is_some() && decode_sources(&sources).is_some());
        assert!(decode_drv_hashes(&hashes).is_some());

        let bad_drvs = damage(&tc, &drvs);
        let _ = decode_drvs(&bad_drvs);
        let _ = DrvIndex::build(&bad_drvs);
        let bad_hashes = damage(&tc, &hashes);
        let _ = decode_drv_hashes(&bad_hashes);
        let _ = DrvHashIndex::build(&bad_hashes);
        let _ = decode_sources(&damage(&tc, &sources));
        let _ = decode_roots(&damage(&tc, &roots));
        let _ = decode_fetched(&damage(&tc, &roots));
        let _ = decode_store_paths(&damage(&tc, &roots));
    }
}
