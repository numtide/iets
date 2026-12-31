//! The names of files in an image, for `rank.rs`: the order in which the parser of Nix makes them. To find it again, a process
//! reads the largest files with `exact.rs`, and that takes longer than all else there.
//!
//! The key has only the text, because the names do not depend on the path. So they are good for the next Nixpkgs, too.

use std::rc::Rc;

use super::save::{MOST_TAPE_WORDS, Tape};
use super::*;
use crate::maps::HashSet;

/// To read so many bytes with `exact.rs` takes about as long as to compile a word of code.
const BYTES_FOR_WORD: usize = 24;

/// With more words than this, a new image has only the names that its process used.
const MOST_NAMES: usize = MOST_TAPE_WORDS / 8;

impl Entry {
    fn has_names(&self) -> bool {
        self.file[0] & 1 != 0
    }
}

impl Image {
    fn names_of(&self, entry: &Entry) -> Option<Vec<Sym>> {
        let mut names = Vec::new();
        let is_good = self.read(entry, &mut names) && names.iter().all(|&name| name < self.symbols.1);
        is_good.then_some(names)
    }
}

impl Vm {
    /// What `exact.rs` finds in the file, each name once. An image that is wrong can give another order, but no wrong symbol.
    pub(crate) fn names_from_image(&self, file: FileId) -> Option<Rc<[Sym]>> {
        let image = self.images.image.as_ref()?;
        let entry = image.find(image.keys.of_names(self.files.text(file)))?;
        image.names_of(entry).map(Rc::from)
    }

    /// How many files have their names from an image, and how many had to be read for them.
    pub fn lists_of_names(&self) -> (usize, usize) {
        let new = self.ranks.new_names().count();
        (self.ranks.names_of_files().count() - new, new)
    }

    fn is_kept_with(&self, file: FileId, names: &[Sym]) -> bool {
        !names.is_empty() && self.is_public(file)
    }

    /// What it took to find the names that can go to an image, in words of code.
    pub(super) fn work_for_names(&self) -> usize {
        let new = self.ranks.new_names().filter(|&(file, names)| self.is_kept_with(file, names));
        new.map(|(file, _)| self.files.text(file).len()).sum::<usize>().div_ceil(BYTES_FOR_WORD)
    }

    pub(super) fn tapes_of_names<'n>(
        &self,
        image: &Image,
        names: impl Iterator<Item = (FileId, &'n [Sym])>,
    ) -> Vec<Tape> {
        let kept = names.filter(|&(file, names)| self.is_kept_with(file, names));
        let tape = |(file, names): (FileId, &[Sym])| Tape {
            file: image.keys.of_names(self.files.text(file)),
            words: names.to_vec(),
            symbols: (0..names.len() as u32).collect(),
        };
        let mut tapes: Vec<Tape> = kept.map(tape).collect();
        tapes.sort_unstable_by_key(|tape| tape.file);
        tapes.dedup_by_key(|tape| tape.file);
        tapes
    }

    /// `tapes_of_names` of all names of this process, and the names that only the image has: the next process needs others than
    /// this one, and they are small.
    pub(super) fn tapes_of_all_names(&self, image: &Image) -> Vec<Tape> {
        let mut tapes = self.tapes_of_names(image, self.ranks.names_of_files());
        let own: HashSet<Hash> = tapes.iter().map(|tape| tape.file).collect();
        let others = image.entries.iter().filter(|entry| entry.has_names() && !own.contains(&entry.file));
        let size = |tapes: &[Tape]| tapes.iter().map(|tape| tape.words.len()).sum::<usize>();
        if image.is_old() || size(&tapes) + others.clone().map(|entry| entry.size as usize).sum::<usize>() > MOST_NAMES
        {
            return tapes;
        }
        tapes.extend(others.filter_map(|entry| {
            let words = image.names_of(entry)?;
            Some(Tape { file: entry.file, symbols: (0..words.len() as u32).collect(), words })
        }));
        tapes
    }
}
