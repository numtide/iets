//! Bytes that a later process can use. A host has a place for them, and tests and measurements have a folder.
//!
//! All of it can fail at any time, and nobody hears of it: the evaluator does the work again then.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use crate::host;

pub type Key = [u8; 32];

/// Gives the parts of the bytes to its argument. True if it gave all of them.
pub type Write<'w> = dyn FnMut(&mut dyn FnMut(&[u8])) -> bool + 'w;

/// Where the bytes are if there is no host.
pub enum Place {
    Folder(Folder),
    /// For tests: each key has these.
    Bytes(Vec<u8>),
}

pub struct Folder {
    path: PathBuf,
    open: Mutex<HashMap<Key, Option<Arc<File>>>>,
}

static PLACE: RwLock<Option<Place>> = RwLock::new(None);

pub fn set_place(place: Option<Place>) {
    *PLACE.write().expect("no panic") = place;
}

impl Folder {
    pub fn new(path: PathBuf) -> Folder {
        Folder { path, open: Mutex::default() }
    }

    fn file(&self, key: &Key) -> PathBuf {
        self.path.join(key.iter().map(|byte| format!("{byte:02x}")).collect::<String>())
    }

    /// The same file from the first question to the end, also if another process writes a new one.
    fn open(&self, key: &Key) -> Option<Arc<File>> {
        let mut open = self.open.lock().expect("no panic");
        open.entry(*key).or_insert_with(|| File::open(self.file(key)).ok().map(Arc::new)).clone()
    }

    fn recall(&self, key: &Key, offset: u64, to: &mut [u8]) -> usize {
        let Some(file) = self.open(key) else { return 0 };
        let mut done = 0;
        while done < to.len() {
            match file.read_at(&mut to[done..], offset + done as u64) {
                Ok(0) | Err(_) => break,
                Ok(count) => done += count,
            }
        }
        done
    }

    fn keep(&self, key: &Key, write: &mut Write) {
        let place = self.file(key);
        let own = place.with_extension(std::process::id().to_string());
        let written = fs::create_dir_all(&self.path).and_then(|()| {
            let mut file = File::create(&own)?;
            let mut result = Ok(());
            let is_whole = write(&mut |part| {
                if result.is_ok() {
                    result = file.write_all(part);
                }
            });
            result.map(|()| is_whole)
        });
        if !written.is_ok_and(|is_whole| is_whole && fs::rename(&own, &place).is_ok()) {
            let _ = fs::remove_file(&own);
        }
    }
}

/// How many of the bytes from `offset` on are in `to` now. All threads can ask.
pub fn recall(key: &Key, offset: u64, to: &mut [u8]) -> usize {
    if host::is_there() {
        return host::recall(key, offset, to);
    }
    match &*PLACE.read().expect("no panic") {
        None => 0,
        Some(Place::Folder(folder)) => folder.recall(key, offset, to),
        Some(Place::Bytes(bytes)) => {
            let rest = usize::try_from(offset).ok().and_then(|offset| bytes.get(offset..)).unwrap_or(&[]);
            let count = rest.len().min(to.len());
            to[..count].copy_from_slice(&rest[..count]);
            count
        }
    }
}

/// Whether there is a place at all.
pub fn is_there() -> bool {
    if host::is_there() { host::has_cache() } else { PLACE.read().expect("no panic").is_some() }
}

/// Keeps the bytes that `write` gives, in place of the old ones. Only the main thread can call it. A host can run `write` in a
/// copy of the process, so it may change nothing that somebody needs later.
pub fn keep(key: &Key, write: &mut Write) {
    if host::is_there() {
        return host::there(|| host::asking::keep(key, write));
    }
    if let Some(Place::Folder(folder)) = &*PLACE.read().expect("no panic") {
        folder.keep(key, write);
    }
}
