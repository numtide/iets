//! Pure-call memoization for `builtins.wasm` (`nix_eval_v1`), in memory and on
//! disk under `<cache_root>/wasm-memo`.
//!
//! Because `nix_eval_v1` arguments are forced into canonical CBOR and every
//! filesystem query records `trace::Obs` entries, every call is keyed by a
//! digest of `(module_hash, function, arg_cbor, root_paths)`.

use std::convert::Infallible;
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use minicbor::decode::Decoder;
use minicbor::encode::{self, Encoder};

use super::cbor::{self, PathRoots};
use super::fifo::FifoCache;
use crate::builtins::store_hooks;
use crate::cachefs::{self, Shape};
use crate::eval::{EvalResult, Evaluator, Pos};
use crate::runtime::Word;
use crate::session::Session;
use crate::store::path::split_store_path;
use crate::syntax::symbol::FxHashSet;
use crate::sys;
use crate::trace::{self, Obs, wire};

const MAX_MEMO_ENTRIES: usize = 1024;
/// Maximum bytes held by one call's read-set before skipping memoization.
pub(crate) const MAX_MEMO_READ_BYTES: usize = 16 * 1024 * 1024;
/// 5: `nix_eval_v1` strict entries with recorded warnings and `Ok`/`Throw` outcomes.
const DISK_VERSION: u8 = 5;

type EncResult<T = ()> = Result<T, encode::Error<Infallible>>;

/// Call counts and memoization counters for `builtins.wasm`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WasmStats {
    pub calls: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub disk_hits: u64,
    pub exec_ns: u64,
}

#[derive(Clone)]
pub(crate) enum MemoOutcome {
    Ok(Vec<u8>),
    Throw(String),
}

pub(crate) enum LookupOutcome {
    Ok(Word),
    Throw(String),
}

pub(crate) struct LookupHit {
    pub outcome: LookupOutcome,
    pub warnings: Vec<String>,
    pub from_disk: bool,
}

pub(crate) type StrictKey = [u8; 32];

pub(crate) fn strict_key(
    module_hash: &[u8; 32],
    function: &str,
    arg_cbor: &[u8],
    roots: &PathRoots,
) -> StrictKey {
    let mut h = blake3::Hasher::new();
    h.update(b"iets-wasm-memo-nix-eval-v1");
    h.update(module_hash);
    h.update(&(function.len() as u64).to_le_bytes());
    h.update(function.as_bytes());
    h.update(&(arg_cbor.len() as u64).to_le_bytes());
    h.update(arg_cbor);
    h.update(&(roots.paths().len() as u64).to_le_bytes());
    for root in roots.paths() {
        h.update(&(root.len() as u64).to_le_bytes());
        h.update(root);
    }
    *h.finalize().as_bytes()
}

struct MemoEntry {
    reads: Vec<Obs>,
    warnings: Vec<String>,
    outcome: MemoOutcome,
    cached_word: OnceLock<Word>,
}

impl MemoEntry {
    fn from_live(
        reads: Vec<Obs>,
        warnings: Vec<String>,
        outcome: MemoOutcome,
        word: Option<Word>,
    ) -> Self {
        let cached_word = OnceLock::new();
        if let Some(w) = word {
            let _ = cached_word.set(w);
        }
        Self {
            reads,
            warnings,
            outcome,
            cached_word,
        }
    }

    fn resolve(&self, ev: &mut Evaluator, roots: &PathRoots, pos: Pos) -> Option<LookupOutcome> {
        match &self.outcome {
            MemoOutcome::Ok(cbor_bytes) => {
                if let Some(&w) = self.cached_word.get() {
                    return Some(LookupOutcome::Ok(w));
                }
                let w = cbor::decode_output(ev, cbor_bytes, roots, pos).ok()?;
                Some(LookupOutcome::Ok(*self.cached_word.get_or_init(|| w)))
            }
            MemoOutcome::Throw(msg) => Some(LookupOutcome::Throw(msg.clone())),
        }
    }
}

struct DiskStore {
    root: PathBuf,
    swept: AtomicBool,
}

impl DiskStore {
    fn open(session: &Session) -> Option<Self> {
        if !session.settings().cache {
            return None;
        }
        let root = cachefs::session_root(session)?.join("wasm-memo");
        if !cachefs::prepare(&root, Shape::ShardedFiles, false) {
            return None;
        }
        Some(Self {
            root,
            swept: AtomicBool::new(false),
        })
    }

    fn entry_path(&self, key_hex: &str) -> PathBuf {
        self.root.join(&key_hex[..2]).join(&key_hex[2..])
    }

    fn read(&self, key_hex: &str) -> Option<Vec<u8>> {
        let path = self.entry_path(key_hex);
        let (file, md) = cachefs::open_entry(&path).file()?;
        let Ok(Some(bytes)) = Self::read_checked(key_hex, &file, md.len()) else {
            drop(file);
            self.discard_rejected(key_hex, None);
            return None;
        };
        cachefs::touch_open(&file, md.modified().ok());
        Some(bytes)
    }

    fn read_checked(key_hex: &str, mut file: &fs::File, len: u64) -> io::Result<Option<Vec<u8>>> {
        let mut bytes = Vec::with_capacity(len as usize + 1);
        file.read_to_end(&mut bytes)?;
        let Some(n) = bytes.len().checked_sub(cachefs::SUM) else {
            return Ok(None);
        };
        if bytes[n..] != cachefs::checksum(key_hex, &[&bytes[..n]]) {
            return Ok(None);
        }
        bytes.truncate(n);
        Ok(Some(bytes))
    }

    fn write(&self, key_hex: &str, bytes: &[u8]) {
        self.update(key_hex, |_| Some(bytes.to_vec()));
    }

    fn update(&self, key_hex: &str, f: impl FnOnce(Option<Vec<u8>>) -> Option<Vec<u8>>) {
        let path = self.entry_path(key_hex);
        let Some(dir) = path.parent() else {
            return;
        };
        let _ = cachefs::create_dir(dir);
        if let Some(_lock) = cachefs::write_lock(&self.root) {
            let current = cachefs::open_entry(&path)
                .file()
                .and_then(|(file, md)| Self::read_checked(key_hex, &file, md.len()).ok().flatten());
            if let Some(bytes) = f(current) {
                let sum = cachefs::checksum(key_hex, &[&bytes]);
                let _ = cachefs::write_atomic(dir, &key_hex[2..], &[&bytes, &sum]);
            }
        }
        if !self.swept.swap(true, Ordering::Relaxed) {
            cachefs::maybe_sweep(&self.root, Shape::ShardedFiles, false);
        }
    }

    fn refresh(&self, key_hex: &str, was: &[Obs], now: &[Obs], seen: Option<&[u8]>) {
        self.update(key_hex, |current| {
            let current = current?;
            let (reads, warnings, outcome) = decode_disk(&current)?;
            if seen.is_some_and(|raw| raw != current.as_slice()) && reads != was {
                return None;
            }
            if reads != was {
                return None;
            }
            encode_disk(now, &warnings, &outcome).ok()
        });
    }

    fn discard_rejected(&self, key_hex: &str, rejected: Option<&[u8]>) {
        let Some(_lock) = cachefs::write_lock(&self.root) else {
            return;
        };
        let path = self.entry_path(key_hex);
        let Some((file, md)) = cachefs::open_entry(&path).file() else {
            return;
        };
        let Ok(current) = Self::read_checked(key_hex, &file, md.len()) else {
            return;
        };
        drop(file);
        if current.is_none() || current.as_deref() == rejected {
            let _ = fs::remove_file(path);
        }
    }
}

/// Per-evaluator pure-call memo table and statistics for `builtins.wasm`.
pub(crate) struct WasmMemo {
    entries: RwLock<FifoCache<StrictKey, Arc<MemoEntry>>>,
    disk_enabled: bool,
    disk: OnceLock<Option<DiskStore>>,
    pub calls: AtomicU64,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub disk_hits: AtomicU64,
    pub exec_ns: AtomicU64,
}

impl WasmMemo {
    pub(crate) fn new(disk_enabled: bool) -> Self {
        Self {
            entries: RwLock::new(FifoCache::new(MAX_MEMO_ENTRIES)),
            disk_enabled,
            disk: OnceLock::new(),
            calls: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            disk_hits: AtomicU64::new(0),
            exec_ns: AtomicU64::new(0),
        }
    }

    pub(crate) fn stats(&self) -> WasmStats {
        WasmStats {
            calls: self.calls.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            disk_hits: self.disk_hits.load(Ordering::Relaxed),
            exec_ns: self.exec_ns.load(Ordering::Relaxed),
        }
    }

    fn disk(&self, session: &Session) -> Option<&DiskStore> {
        if !self.disk_enabled {
            return None;
        }
        self.disk.get_or_init(|| DiskStore::open(session)).as_ref()
    }

    pub(crate) fn lookup(
        &self,
        ev: &mut Evaluator,
        key: &StrictKey,
        roots: &PathRoots,
        pos: Pos,
    ) -> EvalResult<Option<LookupHit>> {
        let cached = self.entries.read().unwrap().get(key).cloned();
        if let Some(entry) = cached {
            let mut reads = entry.reads.clone();
            if let Some(refreshed) = check_obs(ev, &mut reads)
                && let Some(outcome) = entry.resolve(ev, roots, pos)
            {
                replay_obs(ev, &reads);
                if refreshed && reads != entry.reads {
                    if let Some(disk) = self.disk(ev.session()) {
                        disk.refresh(hex(key).as_ref(), &entry.reads, &reads, None);
                    }
                    let word = entry.cached_word.get().copied();
                    let mut table = self.entries.write().unwrap();
                    if let Some(current) = table.get_mut(key)
                        && Arc::ptr_eq(current, &entry)
                    {
                        *current = Arc::new(MemoEntry::from_live(
                            reads,
                            entry.warnings.clone(),
                            entry.outcome.clone(),
                            word,
                        ));
                    }
                }
                self.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(LookupHit {
                    outcome,
                    warnings: entry.warnings.clone(),
                    from_disk: false,
                }));
            }
        }

        let Some(disk) = self.disk(ev.session()) else {
            return Ok(None);
        };
        let key_hex = hex(key);
        let key_hex = key_hex.as_ref();
        let Some(raw) = disk.read(key_hex) else {
            return Ok(None);
        };
        let Some((was, warnings, outcome)) = decode_disk(&raw) else {
            disk.discard_rejected(key_hex, Some(&raw));
            return Ok(None);
        };
        let mut reads = was.clone();
        let Some(refreshed) = check_obs(ev, &mut reads) else {
            return Ok(None);
        };
        let changed = refreshed && reads != was;
        let entry = Arc::new(MemoEntry::from_live(reads, warnings, outcome, None));
        let Some(resolved) = entry.resolve(ev, roots, pos) else {
            disk.discard_rejected(key_hex, Some(&raw));
            return Ok(None);
        };
        replay_obs(ev, &entry.reads);
        if changed {
            disk.refresh(key_hex, &was, &entry.reads, Some(&raw));
        }
        let hit_warnings = entry.warnings.clone();
        self.entries.write().unwrap().insert(*key, entry);
        self.cache_hits.fetch_add(1, Ordering::Relaxed);
        self.disk_hits.fetch_add(1, Ordering::Relaxed);
        Ok(Some(LookupHit {
            outcome: resolved,
            warnings: hit_warnings,
            from_disk: true,
        }))
    }

    pub(crate) fn store(
        &self,
        ev: &Evaluator,
        key: StrictKey,
        reads: Vec<Obs>,
        warnings: Vec<String>,
        outcome: MemoOutcome,
        word: Option<Word>,
    ) {
        if let MemoOutcome::Ok(bytes) = &outcome
            && bytes.len() > cbor::MAX_MEMO_CBOR_BYTES
        {
            return;
        }
        let Some(reads) = memo_reads(reads) else {
            return;
        };
        if let Some(disk) = self.disk(ev.session())
            && let Ok(encoded) = encode_disk(&reads, &warnings, &outcome)
        {
            disk.write(hex(&key).as_ref(), &encoded);
        }
        self.entries.write().unwrap().insert(
            key,
            Arc::new(MemoEntry::from_live(reads, warnings, outcome, word)),
        );
    }
}

fn memo_reads(obs: Vec<Obs>) -> Option<Vec<Obs>> {
    let reads = trace::dedupe(obs);
    let mut seen = FxHashSet::default();
    reads
        .iter()
        .all(|o| seen.insert(o.dedupe_key()))
        .then_some(reads)
}

fn admitted(ev: &Evaluator, reads: &[Obs]) -> bool {
    reads.iter().all(|o| match o {
        Obs::Canon { path, target } => {
            store_hooks::allowed(ev, path)
                && match target {
                    Some(t) => store_hooks::allowed(ev, &sys::from_native(t)),
                    None => {
                        split_store_path(path).is_none() || store_hooks::locate(ev, path).is_some()
                    }
                }
        }
        Obs::File { path, .. }
        | Obs::Dir { path, .. }
        | Obs::Stat { path, .. }
        | Obs::ReadLink { path, .. } => store_hooks::allowed(ev, path),
        _ => true,
    })
}

fn check_obs(ev: &Evaluator, reads: &mut [Obs]) -> Option<bool> {
    if !admitted(ev, reads) {
        return None;
    }
    if reads.is_empty() {
        return Some(false);
    }
    let report = trace::validate::validate(reads, 1).ok()?;
    Some(report.refreshed > 0)
}

fn replay_obs(ev: &Evaluator, reads: &[Obs]) {
    if ev.trace().is_on() {
        for o in reads {
            ev.trace().record(o.clone());
        }
    }
}

fn encode_disk(reads: &[Obs], warnings: &[String], outcome: &MemoOutcome) -> EncResult<Vec<u8>> {
    let mut buf = Vec::new();
    let mut enc = Encoder::new(&mut buf);
    enc.array(5)?;
    enc.u8(DISK_VERSION)?;
    enc.bytes(&wire::encode_readset(reads))?;
    enc.array(warnings.len() as u64)?;
    for w in warnings {
        enc.str(w)?;
    }
    match outcome {
        MemoOutcome::Ok(bytes) => {
            enc.u8(0)?;
            enc.bytes(bytes)?;
        }
        MemoOutcome::Throw(msg) => {
            enc.u8(1)?;
            enc.str(msg)?;
        }
    }
    Ok(buf)
}

fn decode_disk(raw: &[u8]) -> Option<(Vec<Obs>, Vec<String>, MemoOutcome)> {
    let mut dec = Decoder::new(raw);
    if dec.array().ok()?? != 5 || dec.u8().ok()? != DISK_VERSION {
        return None;
    }
    let reads = wire::decode_readset(dec.bytes().ok()?)?;
    let warn_len = dec.array().ok()??;
    if warn_len > 10_000 {
        return None;
    }
    let mut warnings = Vec::with_capacity(warn_len as usize);
    for _ in 0..warn_len {
        warnings.push(dec.str().ok()?.to_string());
    }
    let outcome = match dec.u8().ok()? {
        0 => MemoOutcome::Ok(dec.bytes().ok()?.to_vec()),
        1 => MemoOutcome::Throw(dec.str().ok()?.to_string()),
        _ => return None,
    };
    (dec.position() == raw.len()).then_some((reads, warnings, outcome))
}

fn hex(bytes: &[u8; 32]) -> impl AsRef<str> {
    blake3::Hash::from(*bytes).to_hex()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_codec_roundtrips_ok_throw_and_warnings() {
        let warnings = vec!["first".to_string(), "second".to_string()];
        let raw_ok = encode_disk(&[], &warnings, &MemoOutcome::Ok(vec![0x18, 0x2a])).unwrap();
        let (r1, w1, o1) = decode_disk(&raw_ok).expect("decode ok");
        assert!(r1.is_empty());
        assert_eq!(w1, warnings);
        assert!(matches!(o1, MemoOutcome::Ok(b) if b == [0x18, 0x2a]));

        let raw_throw = encode_disk(&[], &warnings, &MemoOutcome::Throw("bad".into())).unwrap();
        let (_, w2, o2) = decode_disk(&raw_throw).expect("decode throw");
        assert_eq!(w2, warnings);
        assert!(matches!(o2, MemoOutcome::Throw(m) if m == "bad"));
    }
}
