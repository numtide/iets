//! Texts and lists whose content lies in another object, the owner.
//!
//! `foldl' (text: x: text + x) ""` makes each text from the one before it. If each one had its own bytes, a loop of n steps
//! would need n² bytes. So a long text that `+` made and that gets another `+` moves to a buffer, which has room on both sides,
//! and from then on each text of the loop is a view of this buffer. The same is true for `++`.
//!
//! Content that a view shows never changes, so each older text stays right. The room beside it belongs to the first join that
//! claims it, also with several threads. Another join of the same text makes a copy.
//!
//! The words of a buffer: header, capacity, start and end of the part that is in use, content. The numbers are units: bytes of a
//! text, or items of a list.

use std::cell::Cell;
use std::ops::Range;

use super::*;

/// A shorter text or list costs less as a copy than as a view.
const LEAST_BYTES: usize = 128;
const LEAST_ITEMS: usize = 16;

/// In the header of a string: the third word is the owner, and the fourth one is the first byte, from the start of the owner.
pub(super) const VIEW: u32 = 2;
/// In the header of a string: two bits count the joins that made it from its longest part. In that of a list: `++` made it, and
/// the other bits are the length.
const JOINED: u32 = 4;
const MOST_JOINS: u32 = 3;
const JOINED_LIST: u32 = FIRST_SPECIAL;
/// From this number on, the header of a list has not just the length.
pub(crate) const FIRST_SPECIAL: u32 = 0x80_0000;
pub(crate) const LONG_LIST: u32 = 0xFF_FFFF;
/// The numbers in a buffer have 32 bits.
const MOST_GROWN: usize = 1 << 30;
/// The next words are the length, the owner, and the first item in words from the start of the owner.
const VIEW_LIST: u32 = 0xFF_FFFE;
/// Such a list goes to a buffer at its first join. So the header of a joined list is never `VIEW_LIST`.
const LARGE_LIST: usize = FIRST_SPECIAL as usize / 2;

/// The header of a buffer has this for items, and 0 for bytes.
const OF_ITEMS: u32 = 1;
const CAPACITY: usize = 1;
/// The start and the end. They change together.
const USED: usize = 2;
const CONTENT: usize = 4;

/// The two kinds of content.
trait Unit {
    const BYTES: usize;
    /// Where the content of a buffer starts, in units.
    const FIRST: usize;
}

struct Byte;
struct Item;

impl Unit for Byte {
    const BYTES: usize = 1;
    const FIRST: usize = CONTENT * 4;
}

impl Unit for Item {
    const BYTES: usize = 4;
    const FIRST: usize = CONTENT;
}

/// Some units of an owner, from its start.
#[derive(Clone, Copy)]
pub(crate) struct View {
    pub owner: Word,
    pub first: usize,
    pub len: usize,
}

impl View {
    #[inline(always)]
    fn start<U: Unit>(self) -> *mut u8 {
        at(self.owner).cast::<u8>().wrapping_add(self.first * U::BYTES)
    }
}

/// What a join can do with its longest part.
enum Growth {
    /// Only few joins made it, so this one makes a copy, too. The result comes from so many joins.
    Copy(u32),
    /// It gets a buffer.
    Move,
    /// It is in a buffer that has room.
    Stay(View),
}

/// The bytes of a string that is a view.
///
/// # Safety
/// `object` is such a string.
#[inline(always)]
pub(super) unsafe fn bytes_of_view(object: *const u32) -> *const u8 {
    unsafe { at(*object.add(3)).cast::<u8>().add(*object.add(4) as usize) }
}

/// The items of a list with a special header.
///
/// # Safety
/// `object` is such a list.
#[inline(never)]
pub(super) unsafe fn special_items(object: *const u32) -> (*const Word, usize) {
    unsafe {
        match *object >> 8 {
            LONG_LIST => (object.add(2), *object.add(1) as usize),
            VIEW_LIST => (at(*object.add(2)).add(*object.add(3) as usize), *object.add(1) as usize),
            joined => (object.add(1), (joined & !JOINED_LIST) as usize),
        }
    }
}

/// The number of words of a list object, from its header and its second word.
#[inline(always)]
pub(crate) fn size_of_list(x: u32, second: u32) -> usize {
    match x {
        LONG_LIST => 2 + second as usize,
        VIEW_LIST => 4,
        _ => 1 + (x & !JOINED_LIST) as usize,
    }
}

/// The words of a list object that are items. A view has none.
#[inline(always)]
pub(crate) fn items_in_list(x: u32, second: u32) -> Range<usize> {
    match x {
        LONG_LIST => 2..2 + second as usize,
        VIEW_LIST => 0..0,
        _ => 1..1 + (x & !JOINED_LIST) as usize,
    }
}

/// The number of words of a string or a path.
///
/// # Safety
/// `object` is one.
#[inline(always)]
pub(crate) unsafe fn size_of_text(object: *const u32) -> usize {
    unsafe { if *object & VIEW << 8 != 0 { 5 } else { text_words(*object.add(2)) } }
}

/// The place of the word of the owner, if a text or a list is a view.
///
/// # Safety
/// `object` is a text or a list.
#[inline(always)]
pub(crate) unsafe fn owner_of_view(object: *mut u32) -> Option<*mut Word> {
    let head = unsafe { *object };
    if head as u8 == Kind::List as u8 {
        (head >> 8 == VIEW_LIST).then(|| object.wrapping_add(2))
    } else {
        (head & VIEW << 8 != 0).then(|| object.wrapping_add(3))
    }
}

/// What a text or a list shows, if it is a view.
///
/// # Safety
/// `object` is a text or a list.
#[inline(always)]
pub(crate) unsafe fn view_at(object: *mut u32) -> Option<View> {
    unsafe {
        let owner = owner_of_view(object)?;
        let is_list = *object as u8 == Kind::List as u8;
        let len = if is_list { *object.add(1) } else { *object.add(2) };
        Some(View { owner: *owner, first: *owner.add(1) as usize, len: len as usize })
    }
}

/// The number of words of a buffer.
///
/// # Safety
/// `buffer` is one.
pub(crate) unsafe fn size_of_buffer(buffer: *mut u32) -> usize {
    let (head, capacity) = unsafe { read_pair(buffer) };
    CONTENT + if head >> 8 == OF_ITEMS { capacity as usize } else { (capacity as usize).div_ceil(4) }
}

/// The words of a buffer that are items in use.
///
/// # Safety
/// `buffer` is one, and no other thread runs.
pub(crate) unsafe fn items_in_buffer(buffer: *mut u32) -> Range<usize> {
    unsafe {
        let (start, end) = read_pair(buffer.add(USED));
        if *buffer >> 8 == OF_ITEMS { CONTENT + start as usize..CONTENT + end as usize } else { 0..0 }
    }
}

/// The addresses of the part of a buffer that is in use.
#[cfg(any(test, debug_assertions))]
pub(super) fn used_bytes(buffer: *mut u32) -> (usize, usize) {
    let (unit, start, end) =
        unsafe { (if *buffer >> 8 == OF_ITEMS { 4 } else { 1 }, *buffer.add(USED), *buffer.add(USED + 1)) };
    let content = buffer.addr() + CONTENT * 4;
    (content + start as usize * unit, content + end as usize * unit)
}

/// The sizes of the parts of a join.
struct Sizes {
    /// Of all parts.
    len: usize,
    /// The longest part, its size, and the size of all parts before it.
    longest: usize,
    size: usize,
    before: usize,
}

impl Sizes {
    #[inline(never)]
    fn of(parts: &[Word], len: usize, size: impl Fn(Word) -> usize) -> Sizes {
        let mut sizes = Sizes { len, longest: 0, size: 0, before: 0 };
        let mut before = 0;
        for (i, &part) in parts.iter().enumerate() {
            let n = size(part);
            if n > sizes.size {
                sizes = Sizes { len, longest: i, size: n, before };
            }
            before += n;
        }
        sizes
    }

    fn after(&self) -> usize {
        self.len - self.before - self.size
    }
}

impl Heap {
    /// The string of the bytes of some strings and paths.
    pub fn join_texts(&mut self, y: &Syms, parts: &[Word], context: CtxId) -> Word {
        let len = parts.iter().map(|&part| self.text_of(y, part).len()).sum();
        if len >= LEAST_BYTES {
            return self.join_long_texts(y, parts, len, context);
        }
        let (word, room) = self.text_object(Kind::Str, 0, len, context);
        let mut to = room.as_mut_ptr();
        for &part in parts {
            let text = self.text_of(y, part);
            unsafe {
                crate::lanes_text::copy_text(text, to);
                to = to.add(text.len());
            }
        }
        self.shared(word)
    }

    #[inline(never)]
    fn join_long_texts(&mut self, y: &Syms, parts: &[Word], len: usize, context: CtxId) -> Word {
        let sizes = Sizes::of(parts, len, |part| self.text_of(y, part).len());
        let growth = self.growth_of_text(parts[sizes.longest], &sizes);
        self.joined_text(parts, &sizes, growth, context, |heap, part| {
            let text = heap.text_of(y, part);
            (text.as_ptr(), text.len())
        })
    }

    /// The string of `before`, the bytes of a long string, and `after`.
    pub fn surround(&mut self, y: &Syms, before: &[u8], text: Word, after: &[u8], context: CtxId) -> Word {
        let size = self.text_of(y, text).len();
        if before.is_empty() && after.is_empty() {
            return self.slice(y, text, 0..size, context);
        }
        let sizes = Sizes { len: before.len() + size + after.len(), longest: 1, size, before: before.len() };
        let growth = self.growth_of_text(text, &sizes);
        self.joined_text(&[0, 1, 2], &sizes, growth, context, |heap, part| {
            let bytes = [before, heap.text_of(y, text), after][part as usize];
            (bytes.as_ptr(), bytes.len())
        })
    }

    #[inline(always)]
    fn joined_text(
        &mut self,
        parts: &[Word],
        sizes: &Sizes,
        growth: Growth,
        context: CtxId,
        bytes: impl Fn(&Heap, Word) -> (*const u8, usize),
    ) -> Word {
        let Growth::Copy(joins) = growth else {
            let view = self.grown::<Byte>(parts, sizes, growth, bytes);
            return self.text_view(view, context);
        };
        let (word, room) = self.text_object(Kind::Str, joins * JOINED, sizes.len, context);
        let to = room.as_mut_ptr();
        self.copy_parts::<Byte>(to, parts, None, bytes);
        self.shared(word)
    }

    /// The list of all items of some lists.
    pub fn join_lists(&mut self, lists: &[Word]) -> Word {
        self.join_lists_while(lists, || true).expect("nobody ends it")
    }

    /// The same. `None` if `goes_on` says no, which it can only do for a large result.
    pub fn join_lists_while(&mut self, lists: &[Word], goes_on: impl Fn() -> bool) -> Option<Word> {
        const LARGE: usize = 1 << 20;
        let len = lists.iter().map(|&list| self.items(list).expect("a list").len()).sum();
        if len == 0 {
            return Some(EMPTY_LIST);
        }
        let is_over = Cell::new(false);
        let items = |heap: &Heap, list: Word| {
            is_over.set(is_over.get() || len > LARGE && !goes_on());
            if is_over.get() {
                return (std::ptr::dangling(), 0);
            }
            let items = heap.items(list).expect("a list");
            (items.as_ptr().cast(), items.len())
        };
        let mut mark = 0;
        if len >= LEAST_ITEMS {
            let sizes = Sizes::of(lists, len, |list| self.items(list).expect("a list").len());
            match self.growth_of_list(lists[sizes.longest], &sizes) {
                Growth::Copy(_) if len < LARGE_LIST => mark = JOINED_LIST << 8,
                Growth::Copy(_) => {}
                growth => {
                    let view = self.grown::<Item>(lists, &sizes, growth, items);
                    return (!is_over.get()).then(|| self.list_view(view));
                }
            }
        }
        let (word, to) = self.new_list(len);
        self.copy_parts::<Item>(to.cast(), lists, None, items);
        unsafe { *at(word) |= mark };
        (!is_over.get()).then_some(word)
    }

    /// A part of a string or a path, with a new context. A small one is a copy: a view keeps all of its owner, and several views can
    /// keep what lies between them. A loop that takes away one end after the other makes few copies, because each one is the owner
    /// from then on.
    pub fn slice(&mut self, y: &Syms, w: Word, range: Range<usize>, context: CtxId) -> Word {
        let from = self.text_of(y, w)[range.clone()].as_ptr();
        if range.len() >= LEAST_BYTES && is_obj(w) {
            let text = self.view_of_text(w);
            if range.len() == text.len && self.is_plain(w, context) {
                return w;
            }
            if range.len() * 2 >= self.used_of_owner(&text) {
                return self.text_view(View { first: text.first + range.start, len: range.len(), ..text }, context);
            }
        }
        // SAFETY: a new text does not move this one.
        self.string(unsafe { std::slice::from_raw_parts(from, range.len()) }, context)
    }

    /// Whether a text is a string with this context, and `+` treats it as any other string.
    fn is_plain(&self, w: Word, context: CtxId) -> bool {
        self.is_kind(w, Kind::Str) && !self.is_from_set(w) && self.context(w) == context
    }

    /// The items of a list that is not empty, without the first one.
    pub fn tail(&mut self, list: Word) -> Word {
        let len = self.items(list).expect("a list").len() - 1;
        if len < LEAST_ITEMS {
            return self.list_of(len, |heap, i| heap.item(list, i + 1));
        }
        let items = self.view_of_list(list);
        self.list_view(View { first: items.first + 1, len, ..items })
    }

    fn text_view(&mut self, view: View, context: CtxId) -> Word {
        let object = self.alloc(5);
        unsafe {
            write_pair(object, header(Kind::Str, VIEW), context);
            write_pair(object.add(2), view.len as u32, view.owner);
            *object.add(4) = view.first as u32;
        }
        word_of(object)
    }

    fn list_view(&mut self, view: View) -> Word {
        let object = self.alloc(4);
        unsafe {
            write_pair(object, header(Kind::List, VIEW_LIST), view.len as u32);
            write_pair(object.add(2), view.owner, view.first as u32);
        }
        word_of(object)
    }

    /// Where the bytes of a string or a path are that is no symbol.
    fn view_of_text(&self, w: Word) -> View {
        let len = self.text_of_object(w).len();
        unsafe {
            let object = at(w);
            if *object & VIEW << 8 == 0 {
                View { owner: w, first: STRING_BYTES * 4, len }
            } else {
                View { owner: *object.add(3), first: *object.add(4) as usize, len }
            }
        }
    }

    /// The bytes that the owner of a view has.
    fn used_of_owner(&self, view: &View) -> usize {
        let owner = at(view.owner);
        if self.is_kind(view.owner, Kind::Buffer) {
            // SAFETY: another thread can claim room now.
            let (start, end) = unsafe { read_shared::<true>(owner.add(USED)) };
            return (end - start) as usize;
        }
        self.text_of_object(view.owner).len()
    }

    fn view_of_list(&self, list: Word) -> View {
        let items = self.items(list).expect("a list");
        unsafe {
            let object = at(list);
            if *object >> 8 == VIEW_LIST {
                View { owner: *object.add(2), first: *object.add(3) as usize, len: items.len() }
            } else {
                View { owner: list, first: (items.as_ptr().addr() - object.addr()) / 4, len: items.len() }
            }
        }
    }

    /// What the join of some texts does. `text` is the longest one.
    #[inline(always)]
    fn growth_of_text(&mut self, text: Word, sizes: &Sizes) -> Growth {
        if !is_obj(text) || sizes.size * 2 <= sizes.len {
            return Growth::Copy(1);
        }
        let flags = unsafe { *at(text) } >> 8;
        if flags & VIEW != 0 {
            return self.growth_of_view::<Byte>(self.view_of_text(text), sizes);
        }
        let joins = flags / JOINED;
        if joins < MOST_JOINS || sizes.len > MOST_GROWN {
            Growth::Copy(MOST_JOINS.min(joins + 1))
        } else {
            Growth::Move
        }
    }

    #[inline(always)]
    fn growth_of_list(&mut self, list: Word, sizes: &Sizes) -> Growth {
        if sizes.size * 2 <= sizes.len {
            return Growth::Copy(1);
        }
        let x = unsafe { *at(list) } >> 8;
        if x == VIEW_LIST {
            return self.growth_of_view::<Item>(self.view_of_list(list), sizes);
        }
        let is_joined = x >= FIRST_SPECIAL || sizes.size >= LARGE_LIST;
        if is_joined && sizes.len <= MOST_GROWN { Growth::Move } else { Growth::Copy(1) }
    }

    /// Claims the room beside a view.
    #[inline(never)]
    fn growth_of_view<U: Unit>(&mut self, view: View, sizes: &Sizes) -> Growth {
        let (before, after) = (sizes.before, sizes.after());
        let new = if sizes.len <= MOST_GROWN { Growth::Move } else { Growth::Copy(1) };
        if !self.is_kind(view.owner, Kind::Buffer) {
            return new;
        }
        unsafe {
            let buffer = at(view.owner);
            let (start, end) = read_shared::<true>(buffer.add(USED));
            let first = view.first - U::FIRST;
            if before != 0 && start as usize != first || after != 0 && end as usize != first + view.len {
                return Growth::Copy(1);
            }
            if before > start as usize || after > (*buffer.add(CAPACITY) - end) as usize {
                return new;
            }
            let used = both(start - before as u32, end + after as u32);
            if !par::is_on() {
                (buffer.add(USED) as *mut u64).write(used);
            } else if !par::change_both(buffer.add(USED), both(start, end), used) {
                return Growth::Copy(1);
            }
        }
        Growth::Stay(View { first: view.first - before, len: sizes.len, ..view })
    }

    /// Joins the parts where `growth` says. It is no `Copy`.
    #[inline(never)]
    fn grown<U: Unit>(
        &mut self,
        parts: &[Word],
        sizes: &Sizes,
        growth: Growth,
        content: impl Fn(&Heap, Word) -> (*const u8, usize),
    ) -> View {
        let (view, there) = match growth {
            Growth::Stay(view) => (view, Some(sizes.longest)),
            _ => (self.new_buffer::<U>(sizes), None),
        };
        self.copy_parts::<U>(view.start::<U>(), parts, there, content);
        view
    }

    /// A buffer with twice the room of its first content, on the sides that grow.
    fn new_buffer<U: Unit>(&mut self, sizes: &Sizes) -> View {
        let len = sizes.len;
        let capacity = len * 2;
        let start = match (sizes.before, sizes.after()) {
            (0, _) => 0,
            (_, 0) => len,
            _ => len / 2,
        };
        let object = self.alloc(CONTENT + (capacity * U::BYTES).div_ceil(4));
        unsafe {
            write_pair(
                object,
                header(Kind::Buffer, if U::BYTES == Item::BYTES { OF_ITEMS } else { 0 }),
                capacity as u32,
            );
            write_pair(object.add(USED), start as u32, (start + len) as u32);
        }
        View { owner: word_of(object), first: U::FIRST + start, len }
    }

    /// Writes the content of all parts to `to`, one after the other. Part `there` has its place already.
    #[inline(always)]
    fn copy_parts<U: Unit>(
        &self,
        mut to: *mut u8,
        parts: &[Word],
        there: Option<usize>,
        content: impl Fn(&Heap, Word) -> (*const u8, usize),
    ) {
        for (i, &part) in parts.iter().enumerate() {
            let (from, units) = content(self, part);
            unsafe {
                if there != Some(i) {
                    std::ptr::copy_nonoverlapping(from, to, units * U::BYTES);
                }
                to = to.add(units * U::BYTES);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Random, eval, eval_with_threads, heap};

    /// Joins and parts of older values, in any order. In the end, each value still has its content.
    #[test]
    fn older_texts_and_lists_stay_right() {
        let (_lock, mut heap) = heap();
        let syms = Syms::new();
        let mut random = Random::new(7);
        let mut texts = vec![(heap.string(&[b'x'; LEAST_BYTES], 1), vec![b'x'; LEAST_BYTES])];
        let mut lists = vec![(heap.list(&[NULL; LEAST_ITEMS]), vec![NULL; LEAST_ITEMS])];
        for step in 0..if cfg!(miri) { 200 } else { 6000 } {
            // Mostly the last value, as a loop does.
            let pick = |random: &mut Random, count: usize| {
                if random.below(4) != 0 { count - 1 } else { random.below(count as u32) as usize }
            };
            let (text, list) =
                (texts[pick(&mut random, texts.len())].clone(), lists[pick(&mut random, lists.len())].clone());
            let small: Vec<u8> = (0..random.below(40)).map(|i| (step + i) as u8).collect();
            let items: Vec<Word> = small.iter().map(|&c| sym_word(c as Sym)).collect();
            let (short, few) = (heap.string(&small, 0), heap.list(&items));
            let (new_text, new_list) = match random.below(if text.1.len() > 4000 { 5 } else { 4 }) {
                0 | 1 => (vec![text.clone(), (short, small)], vec![list.clone(), (few, items)]),
                2 => (vec![(short, small), text.clone()], vec![(few, items), list.clone()]),
                3 => {
                    let ends = [(short, small.clone()), (few, small)];
                    let (first, last) = ((few, items.clone()), (few, items));
                    (vec![ends[0].clone(), text.clone(), ends[0].clone()], vec![first, list.clone(), last])
                }
                _ => {
                    let (start, end) = (random.below(90) as usize, text.1.len() - random.below(90) as usize);
                    texts.push((heap.slice(&syms, text.0, start..end, 1), text.1[start..end].to_vec()));
                    let tail = (heap.tail(list.0), list.1[1..].to_vec());
                    (vec![texts[texts.len() - 1].clone()], vec![tail])
                }
            };
            let words = |parts: &[(Word, Vec<u8>)]| parts.iter().map(|part| part.0).collect::<Vec<Word>>();
            let joined = match &new_text[..] {
                [before, text, after] if step % 2 == 0 => heap.surround(&syms, &before.1, text.0, &after.1, 1),
                parts => heap.join_texts(&syms, &words(parts), 1),
            };
            texts.push((joined, new_text.into_iter().flat_map(|part| part.1).collect()));
            let words: Vec<Word> = new_list.iter().map(|part| part.0).collect();
            lists.push((heap.join_lists(&words), new_list.into_iter().flat_map(|part| part.1).collect()));
        }
        for (word, bytes) in &texts {
            assert_eq!(heap.str(&syms, *word), Some((&bytes[..], 1)));
        }
        for (word, items) in &lists {
            assert_eq!(heap.items(*word), Some(&items[..]));
        }
        let has_view = |words: Vec<Word>, mark: u32| words.iter().filter(|&&w| unsafe { *at(w) } >> 8 == mark).count();
        assert!(has_view(texts.iter().map(|text| text.0).collect(), VIEW) > 100);
        assert!(has_view(lists.iter().map(|list| list.0).collect(), VIEW_LIST) > 100);
    }

    #[test]
    fn a_loop_needs_little_memory() {
        let (_lock, mut heap) = heap();
        let syms = Syms::new();
        let (part, item) = (heap.string(b"0123456789", 0), heap.list(&[NULL]));
        let before = heap.used().0;
        let (mut after, mut in_front, mut list) = (part, part, item);
        for _ in 0..10_000 {
            after = heap.join_texts(&syms, &[after, part], 0);
            in_front = heap.join_texts(&syms, &[part, in_front], 0);
            list = heap.join_lists(&[list, item]);
        }
        assert_eq!(heap.text_of(&syms, after), heap.text_of(&syms, in_front));
        assert_eq!(heap.items(list).unwrap().len(), 10_001);
        // Without buffers, this would be 1,000 MB.
        assert!(heap.used().0 - before < 3 << 20);
    }

    #[test]
    fn two_ends_of_one_text() {
        let program = "let
              base = builtins.foldl' (a: b: a + b) \"\" (builtins.genList (i: \"line ${toString i} \") 100);
              list = builtins.foldl' (a: b: a ++ [ b ]) [ ] (builtins.genList (i: i) 100);
              ends = builtins.genList (i: base + toString i) 200;
              starts = builtins.genList (i: \"${toString i}${base}\") 200;
              seps = builtins.genList (i: builtins.concatStringsSep \"|\" [ \"a\" (toString i) long \"b\" ]) 200;
              long = builtins.concatStringsSep \"\" (builtins.genList (i: \"line ${toString i} \") 1000);
              lists = builtins.genList (i: [ i ] ++ list ++ [ i ]) 200;
              size = builtins.stringLength base;
              is_right = i: builtins.elemAt ends i == base + toString i && builtins.substring size 9 (builtins.elemAt ends i) == toString i
                && builtins.elemAt starts i == toString i + base && builtins.elemAt seps i == \"a|\" + toString i + \"|\" + long + \"|b\"
                && builtins.elemAt lists i == [ i ] ++ list ++ [ i ];
            in [ (builtins.all is_right (builtins.genList (i: i) 200)) (builtins.length list) (builtins.substring 0 14 base) ]";
        assert_eq!(eval(program), "[ true 100 \"line 0 line 1 \" ]");
        assert_eq!(eval_with_threads(8, program), eval(program));
    }
}

#[cfg(all(test, not(miri)))]
mod real {
    use super::*;
    use crate::testing::{many, vm_with};
    use crate::vm::Options;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Sent(Heap);
    // SAFETY: as the evaluator of a helper.
    unsafe impl Send for Sent {}
    impl Sent {
        fn get(&mut self) -> &mut Heap {
            &mut self.0
        }
    }

    /// Two threads make the same text longer, again and again. Each byte of the room is for one of them.
    #[test]
    fn two_joins_want_the_same_room() {
        const ROOM: u32 = 1 << 20;
        let (_lock, mut vm) = vm_with(Options { threads: many(2), ..Options::default() });
        let mut helper = Sent(vm.heap.again(vm.par.team.again(1)));
        let sizes = Sizes { len: ROOM as usize, longest: 0, size: ROOM as usize, before: 0 };
        // On a computer with much work, one thread can sleep for a whole round.
        let mut rounds = 0;
        for _ in 0..64 {
            let buffer = vm.heap.new_buffer::<Byte>(&sizes).owner;
            unsafe { *(at(buffer).add(USED) as *mut u64) = 0 };
            let started = AtomicU32::new(0);
            let claim = |heap: &mut Heap| {
                started.fetch_add(1, Ordering::SeqCst);
                crate::par::wait_until(|| started.load(Ordering::SeqCst) == 2);
                let mut count = 0u32;
                loop {
                    let (_, end) = unsafe { read_shared::<true>(at(buffer).add(USED)) };
                    if end >= ROOM {
                        return count;
                    }
                    let sizes = Sizes { len: end as usize + 1, longest: 0, size: end as usize, before: 0 };
                    let view = View { owner: buffer, first: Byte::FIRST, len: end as usize };
                    count += u32::from(matches!(heap.growth_of_view::<Byte>(view, &sizes), Growth::Stay(_)));
                }
            };
            let (own, other) = std::thread::scope(|scope| {
                let other = scope.spawn(|| claim(helper.get()));
                (claim(&mut vm.heap), other.join().unwrap())
            });
            assert_eq!(own + other, ROOM);
            rounds += u32::from(own != ROOM && other != ROOM);
            if rounds == 8 {
                break;
            }
        }
        assert!(rounds > 0, "one after the other");
    }
}
