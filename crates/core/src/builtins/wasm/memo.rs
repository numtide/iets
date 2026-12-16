//! Pure-call memoization for `builtins.wasm` (`nix_eval_v1`), in memory and on
//! disk under `<cache_root>/wasm-memo`.
//!
//! Because `nix_eval_v1` arguments are forced into canonical CBOR and every
//! filesystem query records `trace::Obs` entries, every call is keyed by a
//! digest of `(module_hash, function, arg_cbor, root_paths)`.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;

use minicbor::decode::Decoder;
use minicbor::encode::{self, Encoder};

use super::cbor::{self, PathRoots};
use super::fifo::FifoCache;
use crate::builtins::store_hooks;
use crate::cachefs::{self, Shape};
use crate::eval::{Evaluator, Pos};
use crate::runtime::Word;
use crate::session::Session;
use crate::store::path::{split_store_path, store_dir};
use crate::syntax::symbol::FxHashMap;
use crate::sys;
use crate::trace::key::BUILD_ID;
use crate::trace::{self, Kind, Obs, wire};

const MAX_MEMO_ENTRIES: usize = 1024;
/// Maximum bytes held by one call's read-set before skipping memoization.
pub(crate) const MAX_MEMO_READ_BYTES: usize = 16 * 1024 * 1024;
/// Upper bound on one on-disk memo entry (output + read-set + warnings + framing).
const MAX_MEMO_FILE_BYTES: u64 =
    (cbor::MAX_CBOR_BYTES + MAX_MEMO_READ_BYTES + 4 * 1024 * 1024 + 1024 * 1024) as u64;
/// Minimum read-set length before a disk-memo hit validates on multiple threads.
const PARALLEL_VALIDATE_MIN: usize = 1024;
/// 7: `nix_eval_v1` (512 MiB cap, 9 imports, diverging `output_ok`, limits hashed into key).
const DISK_VERSION: u8 = 7;

type EncResult<T = ()> = Result<T, encode::Error<Infallible>>;

/// Call counts and memoization counters for `builtins.wasm`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct WasmStats {
    pub calls: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub disk_hits: u64,
    pub exec_ns: u64,
}

/// Borrowed view of a serialized outcome so disk writes, hits, and refreshes
/// never copy the (up to 64 MiB) CBOR payload.
#[derive(Clone, Copy)]
pub(crate) enum DiskOutcome<'a> {
    Ok(&'a [u8]),
    Throw(&'a str),
}

impl<'a> DiskOutcome<'a> {
    fn payload(self) -> &'a [u8] {
        match self {
            Self::Ok(b) => b,
            Self::Throw(m) => m.as_bytes(),
        }
    }
}

#[derive(Default)]
pub(crate) struct CallFlight {
    done: Mutex<bool>,
    ready: Condvar,
}

impl CallFlight {
    pub(crate) fn wait(&self) {
        let done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        drop(self.ready.wait_while(done, |d| !*d));
    }
}

/// Releases an in-flight memo slot and wakes waiting workers on every exit
/// path, including errors, cancellation, and unwinding.
#[must_use]
pub(crate) struct FlightGuard<'a> {
    memo: &'a WasmMemo,
    key: StrictKey,
    flight: Arc<CallFlight>,
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut flights) = self.memo.in_flight.lock()
            && flights
                .get(&self.key)
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
        {
            flights.remove(&self.key);
        }
        let mut done = self.flight.done.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        drop(done);
        self.flight.ready.notify_all();
    }
}

pub(crate) enum Flight<'a> {
    Lead(FlightGuard<'a>),
    Wait(Arc<CallFlight>),
}

#[derive(Clone)]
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
    limits: &[u64],
) -> StrictKey {
    let mut h = blake3::Hasher::new();
    h.update(b"iets-wasm-memo-nix-eval-v1");
    h.update(&[DISK_VERSION]);
    h.update(&(BUILD_ID.len() as u64).to_le_bytes());
    h.update(BUILD_ID.as_bytes());
    let store = store_dir().as_bytes();
    h.update(&(store.len() as u64).to_le_bytes());
    h.update(store);
    for &cap in limits {
        h.update(&cap.to_le_bytes());
    }
    h.update(module_hash);
    h.update(&(function.len() as u64).to_le_bytes());
    h.update(function.as_bytes());
    h.update(&(arg_cbor.len() as u64).to_le_bytes());
    h.update(arg_cbor);
    h.update(&(roots.len() as u64).to_le_bytes());
    for root in roots.iter() {
        h.update(&(root.len() as u64).to_le_bytes());
        h.update(root);
    }
    *h.finalize().as_bytes()
}

struct MemoEntry {
    reads: Vec<Obs>,
    warnings: Vec<String>,
    outcome: LookupOutcome,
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
        let Ok(Some(bytes)) = cachefs::read_checked(key_hex, &file, md.len(), MAX_MEMO_FILE_BYTES)
        else {
            drop(file);
            self.discard_rejected(key_hex, None);
            return None;
        };
        cachefs::touch_open(&file, md.modified().ok());
        Some(bytes)
    }

    fn write_locked(dir: &Path, key_hex: &str, header: &[u8], payload: &[u8]) {
        let sum = cachefs::checksum(key_hex, &[header, payload]);
        let _ = cachefs::write_atomic(dir, &key_hex[2..], &[header, payload, &sum]);
    }

    fn maybe_sweep(&self) {
        if !self.swept.swap(true, Ordering::Relaxed) {
            cachefs::maybe_sweep(&self.root, Shape::ShardedFiles, false);
        }
    }

    fn write(&self, key_hex: &str, header: &[u8], payload: &[u8]) {
        let path = self.entry_path(key_hex);
        let Some(dir) = path.parent() else {
            return;
        };
        let _ = cachefs::create_dir(dir);
        // Hash outside the directory write lock so large payloads do not stall
        // concurrent writers.
        let sum = cachefs::checksum(key_hex, &[header, payload]);
        if let Some(_lock) = cachefs::write_lock(&self.root) {
            let _ = cachefs::write_atomic(dir, &key_hex[2..], &[header, payload, &sum]);
        }
        self.maybe_sweep();
    }

    fn refresh(&self, key_hex: &str, was: &[Obs], now: &[Obs]) {
        let path = self.entry_path(key_hex);
        let Some(dir) = path.parent() else {
            return;
        };
        let _ = cachefs::create_dir(dir);
        if let Some(_lock) = cachefs::write_lock(&self.root)
            && let Some((file, md)) = cachefs::open_entry(&path).file()
            && let Ok(Some(current)) =
                cachefs::read_checked(key_hex, &file, md.len(), MAX_MEMO_FILE_BYTES)
            && let Some((reads, warnings, outcome)) = decode_disk(&current)
            && reads == was
            && let Ok(header) = encode_disk_header(now, &warnings, outcome)
        {
            Self::write_locked(dir, key_hex, &header, outcome.payload());
        }
        self.maybe_sweep();
    }

    fn discard_rejected(&self, key_hex: &str, rejected: Option<&[u8]>) {
        cachefs::discard_rejected(
            &self.root,
            &self.entry_path(key_hex),
            key_hex,
            MAX_MEMO_FILE_BYTES,
            rejected,
        );
    }
}

/// Per-evaluator pure-call memo table and statistics for `builtins.wasm`.
pub(crate) struct WasmMemo {
    entries: RwLock<FifoCache<StrictKey, Arc<MemoEntry>>>,
    /// Single-flights concurrent identical calls on a cold memo miss.
    in_flight: Mutex<FxHashMap<StrictKey, Arc<CallFlight>>>,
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
            in_flight: Mutex::new(FxHashMap::default()),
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

    pub(crate) fn disk_enabled(&self) -> bool {
        self.disk_enabled
    }

    fn disk(&self, session: &Session) -> Option<&DiskStore> {
        if !self.disk_enabled {
            return None;
        }
        self.disk.get_or_init(|| DiskStore::open(session)).as_ref()
    }

    /// Claims leadership for computing `key`, or returns the active flight to
    /// wait on when another worker is already executing the same call.
    pub(crate) fn begin_flight(&self, key: StrictKey) -> Flight<'_> {
        let mut flights = self.in_flight.lock().unwrap();
        if let Some(existing) = flights.get(&key) {
            return Flight::Wait(Arc::clone(existing));
        }
        let flight = Arc::new(CallFlight::default());
        flights.insert(key, Arc::clone(&flight));
        Flight::Lead(FlightGuard {
            memo: self,
            key,
            flight,
        })
    }

    /// In-memory-only lookup, used to re-check after joining a [`Flight`]
    /// without re-reading a missing or stale disk entry.
    pub(crate) fn lookup_mem(&self, ev: &Evaluator, key: &StrictKey) -> Option<LookupHit> {
        let entry = self.entries.read().unwrap().get(key).cloned()?;
        if !admitted(ev, &entry.reads) {
            return None;
        }
        let updated = validate_obs(&entry.reads, 1)?;
        let active = updated.as_deref().unwrap_or(&entry.reads);
        replay_obs(ev, active);
        if let Some(reads) = updated {
            if let Some(disk) = self.disk(ev.session()) {
                disk.refresh(hex(key).as_ref(), &entry.reads, &reads);
            }
            let mut table = self.entries.write().unwrap();
            if let Some(current) = table.get_mut(key)
                && Arc::ptr_eq(current, &entry)
            {
                *current = Arc::new(MemoEntry {
                    reads,
                    warnings: entry.warnings.clone(),
                    outcome: entry.outcome.clone(),
                });
            }
        }
        self.cache_hits.fetch_add(1, Ordering::Relaxed);
        Some(LookupHit {
            outcome: entry.outcome.clone(),
            warnings: entry.warnings.clone(),
            from_disk: false,
        })
    }

    pub(crate) fn lookup(
        &self,
        ev: &mut Evaluator,
        key: &StrictKey,
        roots: &PathRoots,
        pos: Pos,
    ) -> Option<LookupHit> {
        if let Some(hit) = self.lookup_mem(ev, key) {
            return Some(hit);
        }

        let disk = self.disk(ev.session())?;
        let key_hex = hex(key);
        let key_hex = key_hex.as_ref();
        let raw = disk.read(key_hex)?;
        let Some((was, warnings, outcome)) = decode_disk(&raw) else {
            disk.discard_rejected(key_hex, Some(&raw));
            return None;
        };
        if !admitted(ev, &was) {
            return None;
        }
        let threads = if was.len() >= PARALLEL_VALIDATE_MIN {
            thread::available_parallelism().map_or(1, |n| n.get().min(4))
        } else {
            1
        };
        let updated = validate_obs(&was, threads)?;
        let resolved = match outcome {
            DiskOutcome::Ok(cbor_bytes) => {
                let Ok(w) = cbor::decode_output(ev, cbor_bytes, roots, pos) else {
                    disk.discard_rejected(key_hex, Some(&raw));
                    return None;
                };
                LookupOutcome::Ok(w)
            }
            DiskOutcome::Throw(msg) => LookupOutcome::Throw(msg.to_string()),
        };
        let reads = match updated {
            Some(now) => {
                replay_obs(ev, &now);
                disk.refresh(key_hex, &was, &now);
                now
            }
            None => {
                replay_obs(ev, &was);
                was
            }
        };
        let hit_warnings = warnings.clone();
        let entry = Arc::new(MemoEntry {
            reads,
            warnings,
            outcome: resolved.clone(),
        });
        self.entries.write().unwrap().insert(*key, entry);
        self.cache_hits.fetch_add(1, Ordering::Relaxed);
        self.disk_hits.fetch_add(1, Ordering::Relaxed);
        Some(LookupHit {
            outcome: resolved,
            warnings: hit_warnings,
            from_disk: true,
        })
    }

    /// Stores a pure call's result. `reads` must already be deduplicated by
    /// `Obs::dedupe_key` with no conflicts (enforced by `HostState::push_read`).
    pub(crate) fn store(
        &self,
        ev: &Evaluator,
        key: StrictKey,
        reads: Vec<Obs>,
        warnings: Vec<String>,
        disk_outcome: DiskOutcome<'_>,
        live_outcome: LookupOutcome,
    ) {
        debug_assert!(
            !matches!(disk_outcome, DiskOutcome::Ok(b) if b.len() > cbor::MAX_CBOR_BYTES)
        );
        let entry = Arc::new(MemoEntry {
            reads,
            warnings,
            outcome: live_outcome,
        });
        // Publish in memory before disk I/O so concurrent workers hit RAM immediately.
        self.entries
            .write()
            .unwrap()
            .insert(key, Arc::clone(&entry));
        if let Some(disk) = self.disk(ev.session())
            && let Ok(header) = encode_disk_header(&entry.reads, &entry.warnings, disk_outcome)
        {
            disk.write(hex(&key).as_ref(), &header, disk_outcome.payload());
        }
    }
}

fn top_store_object_exists(path: &[u8], rest_len: usize) -> bool {
    let top = &path[..path.len() - rest_len];
    matches!(
        Kind::observed(&trace::stat_metadata(&sys::native_path(top), false)),
        Ok(kind) if kind != Kind::Missing
    )
}

/// Whether a missing lookup at `path` may be memoized. A missing top-level
/// store path may later be realized or supplied in memory, while a missing
/// subpath beneath an existing or located store object is safe to record.
pub(super) fn missing_path_memoizable(ev: &Evaluator, path: &[u8]) -> bool {
    let Some((base, rest)) = split_store_path(path) else {
        return true;
    };
    !base.is_empty()
        && !rest.is_empty()
        && (store_hooks::locate(ev, path).is_some() || top_store_object_exists(path, rest.len()))
}

fn admitted(ev: &Evaluator, reads: &[Obs]) -> bool {
    reads.iter().all(|o| match o {
        Obs::Canon { path, target } => {
            store_hooks::allowed(ev, path)
                && match target {
                    Some(t) => store_hooks::allowed(ev, &sys::from_native(t)),
                    None => match split_store_path(path) {
                        None => true,
                        Some((base, rest)) => {
                            store_hooks::locate(ev, path).is_some()
                                || (!base.is_empty()
                                    && !rest.is_empty()
                                    && top_store_object_exists(path, rest.len()))
                        }
                    },
                }
        }
        Obs::File { path, .. }
        | Obs::Dir { path, .. }
        | Obs::Stat { path, .. }
        | Obs::ReadLink { path, .. } => store_hooks::allowed(ev, path),
        _ => true,
    })
}

/// Validates `reads` without cloning on the common zero-refresh path.
/// Returns `None` on mismatch, `Some(None)` when valid and unchanged, or
/// `Some(Some(updated))` when at least one observation was refreshed.
fn validate_obs(reads: &[Obs], threads: usize) -> Option<Option<Vec<Obs>>> {
    if reads.is_empty() {
        return Some(None);
    }
    let (_, refreshes) = trace::validate::validate_ref(reads, threads).ok()?;
    if refreshes.is_empty() {
        return Some(None);
    }
    let mut updated = reads.to_vec();
    for (i, o) in refreshes {
        updated[i] = o;
    }
    Some(Some(updated))
}

fn replay_obs(ev: &Evaluator, reads: &[Obs]) {
    if ev.trace().is_on() {
        for o in reads {
            ev.trace().record(o.clone());
        }
    }
}

/// Encodes everything in a disk memo entry up to (and including) the CBOR
/// length prefix of `outcome.payload()`, so callers write `[header, payload]`
/// without copying the payload.
fn encode_disk_header(
    reads: &[Obs],
    warnings: &[String],
    outcome: DiskOutcome<'_>,
) -> EncResult<Vec<u8>> {
    let readset = wire::encode_readset(reads);
    let warn_len: usize = warnings.iter().map(|w| w.len() + 5).sum();
    let mut buf = Vec::with_capacity(readset.len() + warn_len + 32);
    let mut enc = Encoder::new(&mut buf);
    enc.array(5)?;
    enc.u8(DISK_VERSION)?;
    enc.bytes(&readset)?;
    enc.array(warnings.len() as u64)?;
    for w in warnings {
        enc.str(w)?;
    }
    match outcome {
        DiskOutcome::Ok(bytes) => {
            enc.u8(0)?;
            enc.bytes_len(bytes.len() as u64)?;
        }
        DiskOutcome::Throw(msg) => {
            enc.u8(1)?;
            enc.str_len(msg.len() as u64)?;
        }
    }
    Ok(buf)
}

fn decode_disk(raw: &[u8]) -> Option<(Vec<Obs>, Vec<String>, DiskOutcome<'_>)> {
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
        0 => DiskOutcome::Ok(dec.bytes().ok()?),
        1 => DiskOutcome::Throw(dec.str().ok()?),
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
        let pack = |o: DiskOutcome<'_>| {
            let mut raw = encode_disk_header(&[], &warnings, o).unwrap();
            raw.extend_from_slice(o.payload());
            raw
        };
        let raw_ok = pack(DiskOutcome::Ok(&[0x18, 0x2a]));
        let (r1, w1, o1) = decode_disk(&raw_ok).expect("decode ok");
        assert!(r1.is_empty());
        assert_eq!(w1, warnings);
        assert!(matches!(o1, DiskOutcome::Ok([0x18, 0x2a])));

        let raw_throw = pack(DiskOutcome::Throw("bad"));
        let (_, w2, o2) = decode_disk(&raw_throw).expect("decode throw");
        assert_eq!(w2, warnings);
        assert!(matches!(o2, DiskOutcome::Throw("bad")));
    }
}
