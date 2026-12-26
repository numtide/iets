//! The hash of a large tree by several threads.
//!
//! One thread goes through the tree, because the filter needs its `Vm`. It gives the archive away in pieces. Any thread reads
//! the files of a piece. The hash needs the pieces in their order: a thread that has read the next one hashes it, and also those
//! behind it that are ready.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use crate::nar::{Guide, Hash, Known, NarError, Text};

const FILES_IN_PIECE: usize = 16;
/// So many pieces can wait for their hash. More of them only take memory.
const MOST_AHEAD: usize = 16;

/// A part of an archive without the files in it.
#[derive(Default)]
struct Piece {
    words: Vec<u8>,
    files: Vec<Gap>,
}

/// A place in an archive that needs a file.
struct Gap {
    at: usize,
    path: Vec<u8>,
    known: Option<Known>,
}

/// A part of an archive without the large files in it.
struct Ready {
    text: Text,
    large: Vec<Gap>,
    /// The time of the last change of a file, or `None` if one failed.
    newest: Option<i64>,
}

impl Piece {
    fn read(self, text: Text) -> Ready {
        let mut ready = Ready { text, large: Vec::new(), newest: Some(0) };
        let mut start = 0;
        for file in self.files {
            ready.add_words(&self.words[start..file.at]);
            start = file.at;
            ready.add_file(file);
        }
        ready.add_words(&self.words[start..]);
        ready
    }
}

impl Ready {
    fn need_room(&mut self, bytes: usize) {
        if !self.text.has_room(bytes) {
            let size = 2 * self.text.bytes.len();
            self.text.bytes.resize(size.max(self.text.used + bytes), 0);
        }
    }

    fn add_words(&mut self, words: &[u8]) {
        self.need_room(words.len());
        self.text.put(words);
    }

    fn add_file(&mut self, file: Gap) {
        self.need_room(Text::FILE);
        match self.text.file(&file.path, file.known) {
            Ok((changed, is_large)) => {
                self.newest = self.newest.map(|newest| newest.max(changed));
                if is_large {
                    self.large.push(Gap { at: self.text.used, ..file });
                }
            }
            Err(_) => self.newest = None,
        }
    }

    fn hash(&mut self, hash: &mut Hash) {
        let text = self.text.all();
        let mut start = 0;
        for file in &self.large {
            hash.add(&text[start..file.at]);
            start = file.at;
            if hash.add_file(&file.path, file.known).is_err() {
                self.newest = None;
            }
        }
        hash.add(&text[start..]);
    }
}

struct State {
    /// `None` while a thread uses it.
    hash: Option<Hash>,
    unread: VecDeque<Piece>,
    ready: BTreeMap<usize, Ready>,
    /// How many pieces there were until now, and how many of them are in the hash.
    given: usize,
    hashed: usize,
    /// See `Ready::newest`.
    newest: Option<i64>,
    spare: Vec<Text>,
}

struct Pipe {
    state: Mutex<State>,
    /// Says that `hashed` is another number now.
    changed: Condvar,
}

impl Pipe {
    fn new(hash: Hash) -> Pipe {
        let state = State {
            hash: Some(hash),
            unread: VecDeque::new(),
            ready: BTreeMap::new(),
            given: 0,
            hashed: 0,
            newest: Some(0),
            spare: Vec::new(),
        };
        Pipe { state: Mutex::new(state), changed: Condvar::new() }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("no panic while it was locked")
    }

    /// Reads one piece. False if there is none.
    fn work(&self) -> bool {
        let mut state = self.lock();
        let number = state.given - state.unread.len();
        let Some(piece) = state.unread.pop_front() else { return false };
        let text = state.spare.pop().unwrap_or_default();
        drop(state);
        let ready = piece.read(text);
        let mut state = self.lock();
        state.ready.insert(number, ready);
        self.hash_ready(state);
        true
    }

    fn hash_ready<'s>(&'s self, mut state: MutexGuard<'s, State>) {
        loop {
            let next = state.hashed;
            if state.hash.is_none() || !state.ready.contains_key(&next) {
                return;
            }
            let (hash, ready) = (state.hash.take(), state.ready.remove(&next));
            drop(state);
            let (Some(mut hash), Some(mut ready)) = (hash, ready) else { unreachable!("both were there") };
            ready.hash(&mut hash);
            state = self.lock();
            state.hash = Some(hash);
            state.hashed += 1;
            state.newest = state.newest.zip(ready.newest).map(|(a, b)| a.max(b));
            state.spare.push(Text { used: 0, ..ready.text });
            self.changed.notify_all();
        }
    }

    /// Works, or waits for the other threads, until at most so many pieces are not in the hash.
    fn catch_up(&self, most: usize) -> MutexGuard<'_, State> {
        loop {
            let state = self.lock();
            if state.given - state.hashed <= most {
                return state;
            }
            if state.unread.is_empty() {
                drop(self.changed.wait(state));
            } else {
                drop(state);
                self.work();
            }
        }
    }

    fn give(&self, piece: Piece) {
        let mut state = self.catch_up(MOST_AHEAD - 1);
        state.unread.push_back(piece);
        state.given += 1;
    }
}

/// What the thread that goes through the tree has.
pub(crate) struct Ahead {
    pipe: Arc<Pipe>,
    piece: Piece,
}

impl Ahead {
    /// `hash` has the text before.
    pub fn new(hash: Hash) -> Ahead {
        Ahead { pipe: Arc::new(Pipe::new(hash)), piece: Piece::default() }
    }

    pub fn word(&mut self, word: &[u8]) {
        let words = &mut self.piece.words;
        words.extend_from_slice(&(word.len() as u64).to_le_bytes());
        words.extend_from_slice(word);
        words.resize(words.len().next_multiple_of(8), 0);
    }

    /// Adds a file. An error says only that some file before this one failed.
    pub fn file(&mut self, path: &[u8], known: Option<Known>, guide: &mut dyn Guide) -> Result<(), NarError> {
        self.piece.files.push(Gap { at: self.piece.words.len(), path: path.to_vec(), known });
        if self.piece.files.len() < FILES_IN_PIECE {
            return Ok(());
        }
        self.pipe.give(std::mem::take(&mut self.piece));
        let pipe = Arc::clone(&self.pipe);
        guide.share(Box::new(move || pipe.work()));
        if self.pipe.lock().newest.is_none() { Err(NarError::Late) } else { Ok(()) }
    }

    /// The hash of all that came, and the time of the last change of a file. `None` if a file failed.
    pub fn finish(self) -> Option<(Hash, i64)> {
        self.pipe.give(self.piece);
        let mut state = self.pipe.catch_up(0);
        let newest = state.newest?;
        state.hash.take().map(|hash| (hash, newest))
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::error::Failed;
    use crate::nar::{Part, Tree, nar_hash};
    use crate::par::Work;
    use crate::sys::FileKind;

    /// Has some helper threads.
    struct Helped {
        threads: usize,
        works: Vec<Work>,
        running: Vec<std::thread::JoinHandle<()>>,
        /// It fails at this file.
        end: Option<&'static [u8]>,
        seen: usize,
    }

    impl Guide for Helped {
        fn part(&mut self, path: &[u8], _: FileKind) -> Result<Part, Failed> {
            self.seen += 1;
            if self.end == Some(path) { Err(Failed) } else { Ok(Part::In) }
        }

        fn start_sharing(&mut self) -> bool {
            true
        }

        fn share(&mut self, work: Work) {
            self.works.push(work);
            if self.works.len() >= self.threads.max(1) && self.threads > 0 {
                let works = std::mem::take(&mut self.works);
                self.running.extend(works.into_iter().map(|work| std::thread::spawn(move || _ = work())));
            }
        }
    }

    fn folder(name: &str, files: usize) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("nixeval-pipe-{name}-{}", std::process::id()));
        for i in 0..files {
            let sub = folder.join(format!("sub{}", i % 7));
            std::fs::create_dir_all(&sub).unwrap();
            let file = sub.join(format!("{i:05}"));
            let size = if i % 50 == 3 { 131_070 + i % 5 } else { i * 37 % 9_000 };
            std::fs::write(&file, vec![i as u8; size]).unwrap();
            let mode = if i % 11 == 0 { 0o755 } else { 0o644 };
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        std::os::unix::fs::symlink("sub1", folder.join("link")).unwrap();
        folder
    }

    fn hashed(folder: &Path, threads: usize, end: Option<&'static [u8]>) -> (Result<Tree, NarError>, usize) {
        let mut guide = Helped { threads, works: Vec::new(), running: Vec::new(), end, seen: 0 };
        let path = folder.to_path_buf().into_os_string().into_vec();
        let tree = nar_hash(&path, &mut Vec::new(), &mut guide);
        guide.running.into_iter().for_each(|thread| thread.join().unwrap());
        (tree, guide.seen)
    }

    #[test]
    fn the_hash_does_not_depend_on_the_threads() {
        for files in [10, 64, 80, 1_000] {
            let folder = folder("same", files);
            let path = folder.clone().into_os_string().into_vec();
            let alone = nar_hash(&path, &mut Vec::new(), &mut |_: &[u8], _: FileKind| Ok(Part::In)).unwrap();
            for threads in [0, 1, 3] {
                assert_eq!(hashed(&folder, threads, None).0.unwrap(), alone, "{files} files, {threads} threads");
            }
            std::fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn the_first_error_of_the_tree_counts() {
        let folder = folder("error", 900);
        let is_late = |end| matches!(hashed(&folder, 2, end).0, Err(NarError::Late));
        let is_failed = |end| matches!(hashed(&folder, 2, end).0, Err(NarError::Failed));
        assert!(is_failed(Some(b"/sub4/00004")));
        let secret = folder.join("sub3/00500");
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&secret).is_err() {
            assert!(is_late(None));
            assert!(is_late(Some(b"/sub3/00507")));
            assert!(is_late(Some(b"/sub6/00006")));
            assert!(is_failed(Some(b"/sub3/00493")));
            assert!(hashed(&folder, 2, None).1 < 900, "the walk goes on after the error");
        }
        std::fs::remove_dir_all(folder).unwrap();
    }
}
