//! The on-disk cache: one directory per key, holding one file that carries
//! every part of the entry. The file is written under a temporary name and
//! renamed into place, so one rename publishes the whole entry and a reader
//! that opened it holds one generation of it. `crate::cachefs` holds the
//! store-level structure (version, writer lock, sweeps) this shares with the
//! IR cache.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::cachefs;
use crate::trace::{Obs, wire};

/// The one file of an entry directory.
pub const ENTRY: &str = "entry";
/// Leads the file; the key holds the build id, so an older binary's entries
/// are never read and this only has to catch bytes iets did not write.
const VERSION: u8 = 2;
/// The version byte, the number of parts, and the integrity check over the
/// key and the rest of the file.
const HEADER: usize = 2 + cachefs::SUM;
/// One part's place in the file: tag, offset, length.
const SLOT: usize = 17;

/// What an entry holds. Which parts exist depends on the subcommand.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Part {
    /// The observations a hit validates.
    Readset,
    /// The stdout bytes of an `eval`, or the roots of a `build`.
    Result,
    /// Every derivation a `build` evaluation produced.
    Drvs,
    /// Where each source's bytes were.
    Sources,
    /// The lint warnings the run printed; a hit prints them again.
    Warnings,
    /// Empty, and there when the run's top-level flake had a `nixConfig`:
    /// a hit gives the warnings that wait for one (`ignored`).
    NixConfig,
    /// The paths `builtins.fetchClosure` checked, there when it ran.
    Fetched,
    /// Byte lengths of all but the last stdout write of a multi-attr `eval`.
    OutputSizes,
}

impl Part {
    fn tag(self) -> u8 {
        match self {
            Part::Readset => 0,
            Part::Result => 1,
            Part::Drvs => 2,
            Part::Sources => 3,
            Part::Warnings => 4,
            Part::NixConfig => 5,
            Part::Fetched => 6,
            Part::OutputSizes => 7,
        }
    }
}

/// One generation of one entry: the bytes read from the file that was open
/// and where its parts are. Reading the whole file through one descriptor is
/// what makes the snapshot — a publish renames a new file over the name, and
/// this keeps the bytes it read — and the integrity check needs all of them
/// before any part is decoded.
pub struct Entry {
    data: Vec<u8>,
    slots: Vec<(u8, u64, u64)>,
    /// The entry file this generation was read from.
    path: PathBuf,
    /// Read from a layer this run writes: only such an entry is touched or
    /// discarded.
    writable: bool,
    /// The `getEnv` key of the layer it was read from, when that is not this
    /// process's own (`cachefs::layer_env_key`).
    env_key: Option<[u8; 32]>,
}

impl Entry {
    /// `None` for any bytes that are not the entry this binary wrote for
    /// `key`: the caller discards it, as it discards a part that does not
    /// decode. The check covers the key, so an entry copied from another one
    /// is not an entry here either.
    fn parse(file: fs::File, len: u64, key: &str, path: &Path) -> Option<Entry> {
        let mut data = Vec::with_capacity(len as usize + 1);
        (&file).read_to_end(&mut data).ok()?;
        if data.len() < HEADER || data[0] != VERSION {
            return None;
        }
        if data[2..HEADER] != cachefs::checksum(key, &[&data[..2], &data[HEADER..]]) {
            return None;
        }
        let count = usize::from(data[1]);
        let payload = HEADER.checked_add(count.checked_mul(SLOT)?)?;
        let table = data.get(HEADER..payload)?;
        let mut slots = Vec::with_capacity(count);
        for s in table.as_chunks::<SLOT>().0 {
            let at = u64::from_le_bytes(s[1..9].try_into().ok()?);
            let n = u64::from_le_bytes(s[9..17].try_into().ok()?);
            if at < payload as u64 || at.checked_add(n)? > data.len() as u64 {
                return None;
            }
            slots.push((s[0], at, n));
        }
        Some(Entry {
            data,
            slots,
            path: path.to_path_buf(),
            writable: false,
            env_key: None,
        })
    }

    /// The entry file at `path`, for `iets cache dump`. The key is the name
    /// of the directory the entry lives in, which is how a store names it.
    pub fn open(path: &Path) -> Option<Entry> {
        let key = path.parent()?.file_name()?.to_str()?.to_string();
        let (f, md) = cachefs::open_entry(path).file()?;
        Entry::parse(f, md.len(), &key, path)
    }

    /// Where this generation was read from: the base layer's file on a hit
    /// there.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The key its `Env` observations were hashed with, when it is not this
    /// process's (`cachefs::env_key`).
    pub fn env_key(&self) -> Option<&[u8; 32]> {
        self.env_key.as_ref()
    }

    pub(crate) fn readset(&self) -> Option<Vec<Obs>> {
        wire::decode_readset(self.part_bytes(Part::Readset)?)
    }

    /// The bytes of one part, from this generation of the entry.
    pub fn part(&self, part: Part) -> Option<Vec<u8>> {
        self.part_bytes(part).map(<[u8]>::to_vec)
    }

    pub(crate) fn part_bytes(&self, part: Part) -> Option<&[u8]> {
        let (_, at, n) = *self.slots.iter().find(|(t, ..)| *t == part.tag())?;
        let at = usize::try_from(at).ok()?;
        let n = usize::try_from(n).ok()?;
        self.data.get(at..at.checked_add(n)?)
    }
}

/// What a key names on disk.
pub enum Opened {
    /// No entry, or one that does not open now: a miss, and nothing to
    /// report or wipe.
    None,
    /// An entry whose bytes are not one: poison and wipe.
    Bad,
    Entry(Entry),
}

#[derive(Clone)]
pub struct Store {
    layered: cachefs::Layered,
}

impl Store {
    /// `--cache-dir DIR`, else `IETS_CACHE_DIR`, else `$XDG_CACHE_HOME/iets`,
    /// else `~/.cache/iets`; the entries live in its `trace/` subdirectory,
    /// so the directory the user names is never a removal target. `None` when
    /// no home is known.
    pub fn locate(override_dir: Option<&str>) -> Option<Store> {
        Some(Store {
            layered: cachefs::Layered::writable(cachefs::root(override_dir)?.join("trace")),
        })
    }

    /// Prepares the tracing store, applying `--cache-read-only` and any
    /// read-only `--cache-base-dir` fallback configured on the session.
    pub fn open_layered(override_dir: Option<&str>, timings: bool) -> Option<Store> {
        Some(Store {
            layered: cachefs::Layered::open("trace", cachefs::Shape::Dirs, override_dir, timings)?,
        })
    }

    /// The primary store, the one `iets cache gc` sweeps; never the base.
    pub fn root(&self) -> Option<&Path> {
        self.layered.primary()
    }

    /// Where `key` lives in the primary store.
    pub fn entry_dir(&self, key: &str) -> Option<PathBuf> {
        Some(self.layered.primary()?.join(key))
    }

    /// Whether this run may publish, touch or discard entries.
    pub fn is_writable(&self) -> bool {
        self.layered.writable_root().is_some()
    }

    /// Sets the key `Env` observations hash with, from this store's layers.
    pub fn use_env_key(&self) {
        cachefs::use_env_key(&self.layered);
    }

    fn open_in(dir: &Path, key: &str, trusted: bool) -> Opened {
        let path = dir.join(key).join(ENTRY);
        let (f, md) = match cachefs::open_layer_entry(&path, trusted) {
            cachefs::Found::File(f, md) => (f, md),
            cachefs::Found::Missing => return Opened::None,
            cachefs::Found::Foreign => return Opened::Bad,
        };
        match Entry::parse(f, md.len(), key, &path) {
            Some(e) => Opened::Entry(e),
            None => Opened::Bad,
        }
    }

    /// Opens the entry once. Every part a run reads comes from the returned
    /// [`Entry`], so a sibling that publishes a new generation meanwhile
    /// cannot be read half. A layer this run does not write cannot poison a
    /// bad entry, so the next layer answers instead.
    pub fn open(&self, key: &str) -> Opened {
        self.open_each(key).next().unwrap_or(Opened::None)
    }

    /// The entry in each layer, primary first, as [`Store::open`] opens it:
    /// what a lookup validates in turn, as a primary entry that is bad or no
    /// longer holds need not hide the base's.
    pub fn open_each<'a>(&'a self, key: &'a str) -> impl Iterator<Item = Opened> + 'a {
        self.layered.layers().filter_map(move |(dir, writable)| {
            let trusted = self.layered.trusts(dir);
            match Self::open_in(dir, key, trusted) {
                Opened::None => None,
                Opened::Bad if !writable => None,
                Opened::Entry(mut e) => {
                    e.writable = writable;
                    // a writable primary's key is this process's
                    e.env_key = (!writable)
                        .then(|| cachefs::layer_env_key(dir, trusted))
                        .flatten();
                    Some(Opened::Entry(e))
                }
                bad => Some(bad),
            }
        })
    }

    /// Publishes `parts` as the whole entry, in one rename under one hold of
    /// the store lock. `false` when a sibling writer held that lock or the
    /// store is read-only.
    pub fn publish(&self, key: &str, parts: &[(Part, &[u8])]) -> io::Result<bool> {
        let Some(root) = self.layered.writable_root() else {
            return Ok(false);
        };
        let count = u8::try_from(parts.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
        let head = [VERSION, count];
        // an entry over the cap is one no reader will open (cachefs::MAX_ENTRY),
        // so write nothing rather than seconds of bytes that are dead on arrival
        let total = (HEADER + parts.len() * SLOT) as u64
            + parts.iter().map(|(_, b)| b.len() as u64).sum::<u64>();
        if total > cachefs::MAX_ENTRY {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!(
                    "cache entry is {total} bytes, over the {} byte limit",
                    cachefs::MAX_ENTRY
                ),
            ));
        }
        let mut table = Vec::with_capacity(parts.len() * SLOT);
        let mut at = (HEADER + parts.len() * SLOT) as u64;
        for (p, bytes) in parts {
            table.push(p.tag());
            table.extend_from_slice(&at.to_le_bytes());
            table.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            at += bytes.len() as u64;
        }
        let mut covered: Vec<&[u8]> = Vec::with_capacity(parts.len() + 2);
        covered.push(&head);
        covered.push(&table);
        covered.extend(parts.iter().map(|(_, b)| *b));
        let sum = cachefs::checksum(key, &covered);
        let mut chunks: Vec<&[u8]> = Vec::with_capacity(parts.len() + 3);
        chunks.push(&head);
        chunks.push(&sum);
        chunks.push(&table);
        chunks.extend(parts.iter().map(|(_, b)| *b));
        let dir = root.join(key);
        let Some(_lock) = cachefs::try_write_lock(root)? else {
            return Ok(false);
        };
        // under the lock, so a sibling's discard cannot remove it before the rename
        cachefs::create_dir(&dir)?;
        cachefs::write_atomic(&dir, ENTRY, &chunks).map(|()| true)
    }

    /// An entry that holds an answer and an empty read set: the answer
    /// follows from the key, so nothing can make it stale.
    pub fn keep(&self, key: &str, answer: &[u8]) {
        let none = wire::encode_readset(&[]);
        let _ = self.publish(key, &[(Part::Result, answer), (Part::Readset, &none)]);
    }

    /// The answer that `keep` put under `key`, from the first layer that
    /// holds one: an entry with none, or one that does not open, does not
    /// hide the base's.
    pub fn kept(&self, key: &str) -> Option<Vec<u8>> {
        for opened in self.open_each(key) {
            match opened {
                Opened::Entry(e) => {
                    if let Some(answer) = e.part(Part::Result) {
                        self.touch(key, &e);
                        return Some(answer);
                    }
                }
                Opened::Bad => self.discard(key, &Opened::Bad),
                Opened::None => {}
            }
        }
        None
    }

    /// A hit marks the entry as used, when it is in a layer this run writes;
    /// renaming a file into the directory already does that, so a
    /// republished entry needs no touch.
    pub fn touch(&self, key: &str, entry: &Entry) {
        if let (true, Some(root)) = (entry.writable, self.layered.writable_root()) {
            cachefs::touch(&root.join(key));
        }
    }

    /// Poison and wipe, never repair: an entry that does not decode goes.
    /// `rejected` is what the caller opened. A sibling may have published a
    /// good generation since, so the entry goes only if, under the writer
    /// lock, it is still bad or still the bytes the caller rejected. A sibling
    /// that holds the lock past its timeout keeps the entry for a later run
    /// to judge.
    pub fn discard(&self, key: &str, rejected: &Opened) {
        let Some(root) = self.layered.writable_root() else {
            return;
        };
        if matches!(rejected, Opened::Entry(e) if !e.writable) {
            return;
        }
        let Ok(Some(_lock)) = cachefs::try_write_lock(root) else {
            return;
        };
        let stale = match (Self::open_in(root, key, true), rejected) {
            (Opened::Bad, _) => true,
            (Opened::Entry(now), Opened::Entry(was)) => now.data == was.data,
            _ => false,
        };
        if stale {
            let _ = fs::remove_dir_all(root.join(key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Env;
    use crate::session::Session;
    use rstest::rstest;
    use tempfile::tempdir;

    fn store(d: &Path) -> Store {
        assert!(cachefs::prepare(d, cachefs::Shape::Dirs, false));
        Store {
            layered: cachefs::Layered::writable(d.to_path_buf()),
        }
    }

    const KEY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// A kept answer comes from the first layer that holds one: a primary
    /// entry without one does not hide the base's.
    #[test]
    fn a_kept_answer_is_read_past_a_primary_entry_without_one() {
        let (primary, base) = (tempdir().unwrap(), tempdir().unwrap());
        store(&base.path().join("trace")).keep(KEY, b"from the base");
        let session = Session::with_env(Env::isolated());
        let _entered = session.enter();
        let _ = session.settings();
        session.set_cache_base_dir(base.path().to_str().unwrap());
        let layered = Store::open_layered(primary.path().to_str(), false).expect("a store");
        let none = wire::encode_readset(&[]);
        assert!(layered.publish(KEY, &[(Part::Readset, &none)]).unwrap());
        assert_eq!(layered.kept(KEY).as_deref(), Some(&b"from the base"[..]));
    }

    #[test]
    fn one_rename_publishes_every_part() {
        let d = tempdir().unwrap();
        let s = store(d.path());
        assert!(matches!(s.open(KEY), Opened::None));
        assert!(
            s.publish(
                KEY,
                &[
                    (Part::Result, b"out".as_slice()),
                    (Part::Readset, b"obs".as_slice()),
                ],
            )
            .expect("publish")
        );
        let Opened::Entry(e) = s.open(KEY) else {
            panic!("the entry is there")
        };
        assert_eq!(e.part(Part::Readset).as_deref(), Some(b"obs".as_slice()));
        assert_eq!(e.part(Part::Result).as_deref(), Some(b"out".as_slice()));
        assert_eq!(e.part(Part::Drvs), None);
        assert_eq!(
            fs::read_dir(s.root().unwrap().join(KEY))
                .expect("dir")
                .count(),
            1
        );
    }

    #[test]
    fn a_reader_of_one_generation_never_sees_the_next() {
        let d = tempdir().unwrap();
        let s = store(d.path());
        assert!(
            s.publish(
                KEY,
                &[
                    (Part::Readset, b"old obs".as_slice()),
                    (Part::Result, b"old out".as_slice()),
                ],
            )
            .expect("publish")
        );
        let Opened::Entry(e) = s.open(KEY) else {
            panic!("the entry is there")
        };
        assert_eq!(
            e.part(Part::Readset).as_deref(),
            Some(b"old obs".as_slice())
        );
        assert!(
            s.publish(
                KEY,
                &[
                    (Part::Readset, b"new observations".as_slice()),
                    (Part::Result, b"new out".as_slice()),
                    (Part::Warnings, b"w".as_slice()),
                ],
            )
            .expect("publish")
        );
        // the parts this run goes on to read are the ones it validated
        assert_eq!(e.part(Part::Result).as_deref(), Some(b"old out".as_slice()));
        assert_eq!(e.part(Part::Warnings), None);
        let Opened::Entry(next) = s.open(KEY) else {
            panic!("the entry is there")
        };
        assert_eq!(
            next.part(Part::Result).as_deref(),
            Some(b"new out".as_slice())
        );
    }

    #[rstest]
    #[case(b"")]
    #[case(b"\x01")]
    #[case(b"\x09\x01")]
    #[case(b"\x01\x04")]
    #[case(&[
        1, 1, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
    ])]
    fn bytes_that_are_not_an_entry_are_bad_not_a_panic(#[case] bytes: &[u8]) {
        let d = tempdir().unwrap();
        let s = store(d.path());
        let dir = s.root().unwrap().join(KEY);
        fs::create_dir_all(&dir).expect("dir");
        fs::write(dir.join(ENTRY), bytes).expect("entry");
        assert!(matches!(s.open(KEY), Opened::Bad));
    }

    #[test]
    fn a_discard_takes_only_the_generation_it_rejected() {
        let d = tempdir().unwrap();
        let s = store(d.path());
        let gen_of = |out: &[u8]| {
            assert!(
                s.publish(
                    KEY,
                    &[(Part::Readset, b"obs".as_slice()), (Part::Result, out)]
                )
                .expect("publish")
            );
            s.open(KEY)
        };
        let corrupt = || {
            fs::create_dir_all(s.root().unwrap().join(KEY)).expect("dir");
            fs::write(s.root().unwrap().join(KEY).join(ENTRY), b"\x01").expect("entry");
            s.open(KEY)
        };

        let bad = corrupt();
        assert!(matches!(bad, Opened::Bad));
        let old = gen_of(b"old");
        s.discard(KEY, &bad);
        assert!(
            matches!(s.open(KEY), Opened::Entry(_)),
            "a good entry stays"
        );

        let new = gen_of(b"new");
        s.discard(KEY, &old);
        assert!(matches!(s.open(KEY), Opened::Entry(_)), "a newer one stays");
        s.discard(KEY, &new);
        assert!(
            !s.root().unwrap().join(KEY).exists(),
            "the rejected one goes"
        );

        let _ = gen_of(b"again");
        s.discard(KEY, &corrupt());
        assert!(!s.root().unwrap().join(KEY).exists(), "a bad one goes");
    }
}
