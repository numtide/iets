//! Origins: where the names of a set were written.
//!
//! A set has a number of 24 bits, the index of an entry here. 0 means that Nix has no position for its names.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::files::parent;
use crate::par::{self, Shared};
use crate::pos::{Lines, Pos};
use crate::source::WHOLE_SET;
use crate::sym;
use crate::sys::{self, exit_full};
use crate::table::{Numbers, Table, pair};
use crate::vm::Vm;
use crate::word::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OriginEntry {
    /// The names of a literal.
    Lit(LitId),
    /// `left // right`, with the shape of the right side.
    Pair { left: OriginId, right: OriginId, right_shape: ShapeId },
    /// `left`, and one dynamic name more with the origin `right`.
    Name { left: OriginId, right: OriginId, name: Sym },
    /// One dynamic name of a literal.
    Dynamic { at: Pos, may_be_function: bool },
    /// `listToAttrs` of elements with one origin: the `value` of an element.
    Value(OriginId),
    /// `listToAttrs` of a list with different origins.
    Each(Word),
    /// `functionArgs` of a function.
    Formals(BodyId),
    /// A set of the host. See `Vm::place_in_host_set`.
    Host(u32),
}

impl OriginEntry {
    fn hash(self) -> u32 {
        let (key, more) = match self {
            OriginEntry::Lit(literal) => (pair(1, literal), 0),
            OriginEntry::Pair { left, right, right_shape } => (pair(left, right), right_shape + 6),
            OriginEntry::Dynamic { at, may_be_function } => (pair(at.file, at.byte), 2 + may_be_function as u32),
            // The number of a name and the number of a shape can be the same.
            OriginEntry::Name { left, right, name } => (pair(left, !right), name + 6),
            OriginEntry::Value(origin) => (pair(3, origin), 0),
            OriginEntry::Each(list) => (pair(4, list), 0),
            OriginEntry::Formals(body) => (pair(5, body), 0),
            OriginEntry::Host(index) => (pair(6, index), 0),
        };
        let mixed = (key.rotate_left(29) ^ more as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (mixed >> 32) as u32
    }
}

const MAX_ORIGINS: usize = 1 << 24;

/// How many pairs `Origins::pair` looks at to find an older one with the same right side.
const MAX_LOOP: u32 = 8;

const LAST_PAIRS: usize = 1 << 10;

/// What `Origins::pair` gave last for some arguments. No arguments are all 0.
#[derive(Clone, Copy, Default)]
struct LastPair {
    left: OriginId,
    right: OriginId,
    right_shape: ShapeId,
    result: OriginId,
}

/// The fields of `Vm` for this module.
pub struct Origins {
    all: Shared<All>,
    last_pairs: Box<[LastPair; LAST_PAIRS]>,
    /// By file.
    pub(crate) lines: RefCell<HashMap<FileId, Lines>>,
    /// For each folder of a file with a position: whether it is a link or below one.
    links: RefCell<HashMap<Vec<u8>, bool>>,
}

struct All {
    entries: Table<OriginEntry>,
    index: Numbers,
    /// The entries `Each` with a list, and all that are `GONE`: those whose list is gone, and pairs that nothing needs. No live set
    /// has the number of one of these, not even in a pair, because a collection keeps what the pairs need.
    lists: Vec<OriginId>,
    free: Vec<OriginId>,
    /// How many entries were in use after `free_unused`.
    settled: usize,
}

const GONE: OriginEntry = OriginEntry::Each(NONE);

impl Default for Origins {
    fn default() -> Origins {
        let all = All {
            entries: Table::shared("table of positions", MAX_ORIGINS, 1 << 12),
            index: Numbers::small(1 << 13),
            lists: Vec::new(),
            free: Vec::new(),
            settled: 0,
        };
        let mut origins = Origins::with(Shared::new(all));
        // Nobody reads entry 0.
        origins.intern(OriginEntry::Lit(NONE));
        origins
    }
}

impl Origins {
    /// Whether a folder in the path of a file is a link. Nix cannot read such a file again, so its positions have only the byte, and
    /// errors show no code.
    pub(crate) fn is_below_link(&self, path: &[u8]) -> bool {
        let folder = parent(path);
        if folder == b"/" || !path.starts_with(b"/") {
            return false;
        }
        if let Some(&known) = self.links.borrow().get(folder) {
            return known;
        }
        let found = self.is_below_link(folder) || sys::read_link(folder).is_ok();
        self.links.borrow_mut().insert(folder.to_vec(), found);
        found
    }

    fn with(all: Shared<All>) -> Origins {
        Origins {
            all,
            last_pairs: Box::new([LastPair::default(); LAST_PAIRS]),
            lines: RefCell::default(),
            links: RefCell::default(),
        }
    }

    /// The same origins for a helper thread.
    pub fn again(&self, helper: u32) -> Origins {
        Origins::with(self.all.again(helper))
    }

    pub fn bytes(&self) -> usize {
        let _lock = self.all.lock();
        self.all.entries.bytes() + self.all.index.bytes()
    }

    /// About the memory of all entries that are not gone, and how much of it is new since `free_unused`.
    pub(crate) fn bytes_made(&self) -> (usize, usize) {
        const EACH: usize = 32;
        let _lock = self.all.lock();
        let used = self.all.entries.len() as usize - self.all.free.len();
        (used * EACH, used.saturating_sub(self.all.settled) * EACH)
    }

    #[inline(always)]
    pub(crate) fn entry(&self, origin: OriginId) -> OriginEntry {
        self.all.entries.get(origin)
    }

    pub(crate) fn len(&self) -> usize {
        let _lock = self.all.lock();
        self.all.entries.len() as usize
    }

    /// `renew` gives the new words of the lists that are live.
    pub(crate) fn move_lists(&mut self, renew: &dyn Fn(Word) -> Option<Word>) {
        let All { entries, lists, free, .. } = &mut *self.all;
        if lists.is_empty() {
            return;
        }
        lists.retain(|&number| {
            let entry = &mut entries[number as usize];
            let OriginEntry::Each(list) = *entry else { unreachable!("an entry with a list") };
            let new = renew(list);
            *entry = new.map_or(GONE, OriginEntry::Each);
            if new.is_none() {
                free.push(number);
            }
            new.is_some()
        });
        self.index_again();
    }

    fn index_again(&mut self) {
        let All { entries, index, .. } = &mut *self.all;
        index.index_again(entries.len(), |number| {
            let entry = entries.get(number);
            (entry != GONE).then(|| entry.hash())
        });
    }

    /// Frees the pairs and the values that nothing uses. Native code can have any of the first `old` numbers. The code has only
    /// the numbers of other entries. `move_lists` comes after this, and each thread calls `forget_pairs` before it goes on.
    pub(crate) fn free_unused(&mut self, old: OriginId, is_used: impl Fn(OriginId) -> bool) {
        let All { entries, free, .. } = &mut *self.all;
        let mut kept: Vec<bool> = (0..entries.len()).map(|number| number < old || is_used(number)).collect();
        // A number comes again, so an old entry can have a part with a higher number.
        let mut waiting: Vec<OriginId> = (0..old.min(entries.len())).collect();
        while let Some(number) = waiting.pop() {
            let parts = match entries.get(number) {
                OriginEntry::Pair { left, right, .. } => [left, right],
                OriginEntry::Value(origin) | OriginEntry::Name { left: origin, .. } => [origin, 0],
                _ => continue,
            };
            waiting.extend(parts.into_iter().filter(|&part| !std::mem::replace(&mut kept[part as usize], true)));
        }
        for number in (0..entries.len()).filter(|&number| !kept[number as usize]) {
            if matches!(
                entries.get(number),
                OriginEntry::Pair { .. } | OriginEntry::Name { .. } | OriginEntry::Value(_)
            ) {
                entries.set(number, GONE);
                free.push(number);
            }
        }
        self.all.settled = self.all.entries.len() as usize - self.all.free.len();
        self.index_again();
        self.forget_pairs();
    }

    /// Forgets what this thread knows about pairs, because their numbers get another meaning.
    pub(crate) fn forget_pairs(&mut self) {
        self.last_pairs.fill(LastPair::default());
    }

    /// Whether this is so for all lists that the entry needs. It says no if there are many entries to look at.
    pub(crate) fn is_all(&self, origin: OriginId, is_so: &dyn Fn(Word) -> bool) -> bool {
        let mut waiting = vec![origin];
        for _ in 0..1000 {
            let Some(origin) = waiting.pop() else { return true };
            match self.entry(origin) {
                OriginEntry::Pair { left, right, .. } => waiting.extend([left, right]),
                OriginEntry::Value(origin) | OriginEntry::Name { left: origin, .. } => waiting.push(origin),
                OriginEntry::Each(list) if !is_so(list) => return false,
                _ => {}
            }
        }
        false
    }

    #[inline(always)]
    fn find(&self, entry: OriginEntry) -> Result<OriginId, usize> {
        self.all.index.find(entry.hash(), |number| self.entry(number) == entry)
    }

    fn intern(&mut self, entry: OriginEntry) -> OriginId {
        let slot = match self.find(entry) {
            Ok(number) => return number,
            Err(slot) => slot,
        };
        let _lock = self.all.lock();
        let slot = match par::look_again(slot, || self.find(entry)) {
            Ok(number) => return number,
            Err(slot) => slot,
        };
        let all = &mut *self.all;
        let number = match all.free.pop() {
            Some(number) => {
                all.entries[number as usize] = entry;
                number
            }
            None if all.entries.len() as usize == MAX_ORIGINS => exit_full("table of positions"),
            None => all.entries.push(entry),
        };
        if matches!(entry, OriginEntry::Each(_)) {
            all.lists.push(number);
        }
        all.index.add(slot, number, |number| all.entries.get(number).hash());
        number
    }

    pub fn literal(&mut self, literal: LitId) -> OriginId {
        self.intern(OriginEntry::Lit(literal))
    }

    pub fn dynamic(&mut self, at: Pos, may_be_function: bool) -> OriginId {
        self.intern(OriginEntry::Dynamic { at, may_be_function })
    }

    /// Whether the value of this dynamic name may be a function.
    pub(crate) fn may_be_function(&self, dynamic: OriginId) -> bool {
        matches!(self.entry(dynamic), OriginEntry::Dynamic { may_be_function: true, .. })
    }

    /// The origin of a set with one name more, which it did not have.
    pub fn with_name(&mut self, left: OriginId, right: OriginId, name: Sym) -> OriginId {
        if left | right == 0 { 0 } else { self.intern(OriginEntry::Name { left, right, name }) }
    }

    /// At least one side is not 0.
    #[inline(never)]
    pub fn pair(&mut self, left: OriginId, right: OriginId, right_shape: ShapeId) -> OriginId {
        // An origin gives the same answer for a name on both sides. So a loop that adds sets of one literal makes no entries.
        if left == right {
            return left;
        }
        let place = pair_place(left, right, right_shape);
        let last = self.last_pairs[place];
        if (last.left, last.right, last.right_shape) == (left, right, right_shape) {
            return last.result;
        }
        let result = self.new_pair(left, right, right_shape);
        self.last_pairs[place] = LastPair { left, right, right_shape, result };
        result
    }

    fn new_pair(&mut self, left: OriginId, right: OriginId, right_shape: ShapeId) -> OriginId {
        if let Ok(known) = self.find(OriginEntry::Pair { left, right, right_shape }) {
            return known;
        }
        let left = self.without(left, right, right_shape, MAX_LOOP);
        self.intern(OriginEntry::Pair { left, right, right_shape })
    }

    /// `origin` without a pair with this right side: a new pair answers for all of its names. So a loop that adds sets of some
    /// literals makes no new entries after its first rounds.
    #[inline(always)]
    fn without(&mut self, origin: OriginId, right: OriginId, right_shape: ShapeId, steps: u32) -> OriginId {
        let OriginEntry::Pair { left, right: other, right_shape: shape } = self.entry(origin) else {
            return origin;
        };
        if (other, shape) == (right, right_shape) {
            return left;
        }
        if steps == 0 {
            return origin;
        }
        match self.without(left, right, right_shape, steps - 1) {
            same if same == left => origin,
            left => self.intern(OriginEntry::Pair { left, right: other, right_shape: shape }),
        }
    }
}

#[inline(always)]
fn pair_place(left: OriginId, right: OriginId, right_shape: ShapeId) -> usize {
    let mixed = (pair(left, right) ^ (right_shape as u64) << 20).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (mixed >> 40) as usize % LAST_PAIRS
}

impl Vm {
    /// The number of an entry. The same entry has the same number.
    pub fn origin(&mut self, entry: OriginEntry) -> OriginId {
        self.origins.intern(entry)
    }

    /// The position of a name in a set with this origin. A name in a text that is not a file has none.
    pub fn attr_pos(&mut self, origin: OriginId, name: Sym) -> Option<Pos> {
        self.attr_place(origin, name).filter(|pos| self.is_in_file(pos.file))
    }

    /// As `attr_pos`, but also for a name in the text of `-E`. Error messages show it.
    pub fn attr_place(&mut self, origin: OriginId, name: Sym) -> Option<Pos> {
        match self.written(origin, name)? {
            (OriginEntry::Lit(literal), name) => self.literal_pos(literal, name),
            (OriginEntry::Formals(body), name) => self.formal_pos(body, name),
            (OriginEntry::Dynamic { at, .. }, _) => Some(at),
            (OriginEntry::Host(set), name) => self.place_in_host_set(set, name),
            _ => None,
        }
    }

    /// `Bindings::pos` in N/include/nix/expr/attr-set.hh: only a literal has it. The result of `removeAttrs` has the origin of
    /// a literal, but another shape.
    pub fn set_place(&mut self, origin: OriginId, shape: ShapeId) -> Option<Pos> {
        match self.origins.entry(origin) {
            OriginEntry::Lit(literal) if origin != 0 && self.code.lits.get(literal).shape == shape => {
                self.literal_pos(literal, WHOLE_SET)
            }
            _ => None,
        }
    }

    /// The file of `attr_pos`. It is known without a compile.
    pub fn attr_file(&mut self, origin: OriginId, name: Sym) -> Option<FileId> {
        let file = match self.written(origin, name)? {
            (OriginEntry::Lit(literal), _) => self.code.units.get(self.code.unit_of_literal(literal)?).of.file,
            (OriginEntry::Formals(body), _) => self.code.units.get(self.code.unit_of(self.code.body(body).pc)?).of.file,
            (OriginEntry::Dynamic { at, .. }, _) => at.file,
            (OriginEntry::Host(set), name) => return self.place_in_host_set(set, name).map(|pos| pos.file),
            _ => return None,
        };
        Some(file).filter(|&file| self.is_in_file(file))
    }

    /// The part of a source that has a name: a `Lit`, `Dynamic` or `Formals`, and the name there.
    fn written(&mut self, mut origin: OriginId, mut name: Sym) -> Option<(OriginEntry, Sym)> {
        while origin != 0 {
            let entry = self.origins.entry(origin);
            match entry {
                OriginEntry::Lit(literal) => {
                    let shape = self.code.lits.get(literal).shape;
                    return self.shapes.find(shape, name).map(|_| (entry, name));
                }
                OriginEntry::Formals(body) => {
                    let form = self.code.form(self.code.body(body).form);
                    return form.names.binary_search(&name).ok().map(|_| (entry, name));
                }
                OriginEntry::Dynamic { .. } | OriginEntry::Host(_) => return Some((entry, name)),
                OriginEntry::Pair { left, right, right_shape } => {
                    origin = if self.shapes.find(right_shape, name).is_some() { right } else { left };
                }
                OriginEntry::Name { left, right, name: new } => origin = if name == new { right } else { left },
                OriginEntry::Value(element) => (origin, name) = (element, sym::VALUE),
                OriginEntry::Each(list) => {
                    let element = self.element_named(list, name)?;
                    (origin, name) = (self.origin_of(element), sym::VALUE);
                }
            }
        }
        None
    }

    /// The first element that `listToAttrs` used for a name. It has forced all of this.
    fn element_named(&mut self, list: Word, name: Sym) -> Option<Word> {
        for i in 0..self.length(list) {
            let element = self.heap.done(self.heap.item(list, i))?;
            let cell = self.get(element, sym::NAME)?;
            let text = self.heap.done(cell)?;
            if *self.text_of(text) == *self.syms.text(name) {
                return Some(element);
            }
        }
        None
    }

    fn literal_pos(&mut self, literal: LitId, name: Sym) -> Option<Pos> {
        let unit = self.code.unit_of_literal(literal)?;
        let file = self.code.units.get(unit).of.file;
        self.source_of(unit).name(literal, name).map(|byte| Pos { file, byte })
    }

    pub(crate) fn formal_pos(&mut self, b: BodyId, name: Sym) -> Option<Pos> {
        let form = self.code.form(self.code.body(b).form);
        let at = form.names.binary_search(&name).ok()?;
        let (file, source) = self.body_source(b)?;
        Some(Pos { file, byte: source.formals[at] })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::eval;

    /// The positions of names, as `line:column`, or `-` if there is none.
    const POSITIONS: &str = r#"
let
  at = n: s: let p = builtins.unsafeGetAttrPos n s; in if p == null then "-" else "${toString p.line}:${toString p.column}";
  dyn = n: s: s // { ${n} = 1; };
"#;

    /// The value of a file. The text of `-E` has no positions.
    fn eval_file(name: &str, text: &str) -> String {
        let path = std::env::temp_dir().join(format!("nixeval-{name}-{}.nix", std::process::id()));
        std::fs::write(&path, text).expect("a temporary file");
        let value = eval(&format!("import {}", path.display()));
        std::fs::remove_file(&path).expect("the temporary file");
        value
    }

    fn positions(name: &str, rest: &str) -> String {
        eval_file(name, &format!("{}{rest}", &POSITIONS[1..]))
    }

    #[test]
    fn a_loop_makes_few_entries() {
        let mut origins = Origins::default();
        let literals: Vec<OriginId> = (0..5).map(|literal| origins.literal(literal)).collect();
        let mut state = origins.pair(0, literals[4], 4);
        for i in 0..1000 {
            state = origins.pair(state, literals[i % 4], i as ShapeId % 4);
        }
        assert!(origins.all.entries.len() < 60, "{}", origins.all.entries.len());
    }

    #[test]
    fn a_dead_list_gives_its_number_back() {
        let mut origins = Origins::default();
        let first = [16, 24, 32].map(|list| origins.intern(OriginEntry::Each(list)));
        let pair = origins.pair(first[0], 0, 7);
        origins.move_lists(&|list| (list != 24).then_some(list - 8));
        assert_eq!(origins.entry(first[0]), OriginEntry::Each(8));
        assert!(origins.is_all(pair, &|list| list == 8) && !origins.is_all(pair, &|list| list == 24));
        assert_eq!(origins.intern(OriginEntry::Each(24)), first[2]);
        assert_eq!((origins.intern(OriginEntry::Each(40)), origins.pair(first[0], 0, 7)), (first[1], pair));
        let len = origins.len();
        assert_eq!(origins.intern(OriginEntry::Each(48)) as usize, len);
    }

    #[test]
    fn unused_pairs_go_away() {
        let mut origins = Origins::default();
        let literals: Vec<OriginId> = (0..5).map(|literal| origins.literal(literal)).collect();
        let list = origins.intern(OriginEntry::Each(16));
        let old = origins.pair(literals[0], list, 1);
        let count = origins.len() as OriginId;
        let deep = origins.pair(literals[1], literals[2], 2);
        let used = origins.pair(deep, literals[3], 3);
        let value = origins.intern(OriginEntry::Value(used));
        let unused = origins.pair(literals[3], literals[4], 4);
        assert!(origins.bytes_made().1 > 0);
        let entries = [old, deep, used, value].map(|number| (number, origins.entry(number)));
        // The marks name all parts of what is live.
        origins.free_unused(count, |number| [deep, used, value].contains(&number));
        assert_eq!(origins.bytes_made().1, 0);
        for (number, entry) in entries {
            assert_eq!((origins.entry(number), origins.intern(entry)), (entry, number));
        }
        assert_eq!(origins.entry(list), OriginEntry::Each(16));
        assert_eq!(origins.pair(literals[2], literals[4], 9), unused, "the number comes again");
    }

    /// Native code has the entry, and its number is smaller than the one of its part.
    #[test]
    fn a_part_of_an_old_pair_stays() {
        let mut origins = Origins::default();
        let literals: Vec<OriginId> = (0..3).map(|literal| origins.literal(literal)).collect();
        let first = origins.pair(literals[0], literals[1], 1);
        origins.pair(literals[0], literals[2], 2);
        origins.free_unused(first, |_| false);
        let part = origins.pair(literals[1], literals[0], 3);
        let whole = origins.pair(part, literals[2], 4);
        assert_eq!((whole, part), (first, first + 1));
        let entries = [whole, part].map(|number| origins.entry(number));
        origins.free_unused(part, |_| false);
        assert_eq!([whole, part].map(|number| origins.entry(number)), entries);
    }

    #[test]
    fn names_of_a_loop() {
        let text = "  a = { a = 1; c = 1; };\n  b = { b = 1; c = 2; };\n  c = { c = 3; };\n\
                    in map (s: map (n: at n s) [ \"a\" \"b\" \"c\" \"d\" ])\n\
                    [ (a // b // a) (a // b // a // b) (a // b // c // a) (a // b // c // a // b) ({ d = 1; } // a // b // c // b // a // c) ]";
        let expected = r#"[ [ "4:9" "5:9" "4:16" "-" ] [ "4:9" "5:9" "5:16" "-" ] [ "4:9" "5:9" "4:16" "-" ] [ "4:9" "5:9" "5:16" "-" ] [ "4:9" "5:9" "6:9" "8:82" ] ]"#;
        assert_eq!(positions("loop", text), expected);
    }

    #[test]
    fn names_of_literals() {
        let text = "  s = { a = 1; b.c = 2; b.d = 3; inherit at; inherit (s.b) c; b = { e = 4; }; };\n\
                    in [ (at \"a\" s) (at \"b\" s) (at \"c\" s.b) (at \"d\" s.b) (at \"e\" s.b) (at \"at\" s) (at \"c\" s) ]";
        assert_eq!(positions("literals", text), r#"[ "4:9" "4:16" "4:16" "4:25" "4:69" "4:42" "4:60" ]"#);
    }

    #[test]
    fn names_that_come_from_operations() {
        let text = "  s = { a = 1; b = 2; };\n  l = builtins.listToAttrs;\n\
                    in [ (at \"a\" (s // { b = 1; })) (at \"b\" (s // { b = 1; })) (at \"x\" (dyn \"x\" s)) (at \"a\" (dyn \"x\" s))\n\
                    (at \"b\" (removeAttrs s [ \"a\" ])) (at \"a\" (builtins.intersectAttrs { a = 1; } s))\n\
                    (at \"a\" (builtins.mapAttrs (n: v: v) s)) (at \"b\" (builtins.mapAttrs (n: v: v) s // { b = 1; }))\n\
                    (at \"b\" (l (map (name: { inherit name; value = 1; }) [ \"a\" \"b\" ])))\n\
                    (at \"b\" (l [ { name = \"a\"; value = 1; } { name = \"b\"; value = 2; } { name = \"b\"; value = 3; } ]))\n\
                    (at \"b\" (builtins.functionArgs ({ a, b ? 1 }: a))) ]";
        let expected = r#"[ "4:9" "6:49" "3:22" "4:9" "4:16" "4:9" "-" "8:86" "9:40" "10:55" "11:38" ]"#;
        assert_eq!(positions("operations", text), expected);
    }

    /// 300 names make an overlay. The second one is made flat.
    #[test]
    fn names_of_large_sets() {
        let text = "  many = builtins.listToAttrs (builtins.genList (i: { name = \"n${toString i}\"; value = i; }) 300);\n\
                    \x20 a = many // { n5 = 1; x = 1; };\n  b = { y = 1; n6 = 1; } // a;\n\
                    in builtins.deepSeq (builtins.attrValues b) (map (n: at n b) [ \"n4\" \"n5\" \"n6\" \"x\" \"y\" ])";
        assert_eq!(positions("large", text), r#"[ "4:80" "5:17" "4:80" "5:25" "6:9" ]"#);
    }

    #[test]
    fn a_text_has_no_positions() {
        assert_eq!(eval("builtins.unsafeGetAttrPos \"a\" { a = 1; }"), "null");
        assert_eq!(eval("__curPos"), "null");
    }

    #[test]
    fn the_own_position() {
        let text = "let p = __curPos; in [\n p.line p.column __curPos.line (builtins.baseNameOf p.file == \"\") ]";
        assert_eq!(eval_file("own", text), "[ 1 9 2 false ]");
    }
}
