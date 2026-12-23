//! String contexts: which store paths a string refers to. The empty context has number 0.

use std::collections::HashSet;

use crate::table::{NumberMap, pair};
use crate::word::{CtxId, Sym};

/// The low bits of `Elem::tag`.
pub mod tag {
    /// The path itself.
    pub const PATH: u32 = 0;
    /// A derivation with all its outputs and all that it needs.
    pub const WHOLE: u32 = 1;
    /// One output of a derivation: `OUTPUT | output symbol << 2`.
    pub const OUTPUT: u32 = 2;
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
#[repr(C)]
pub struct Elem {
    /// The symbol of a store path.
    pub item: Sym,
    pub tag: u32,
}

#[derive(Clone, Copy)]
enum Context {
    /// Some of `Ctxs::elems`.
    Known { start: u32, end: u32, hash: u32 },
    /// A large union that nobody has read. It has `most` elements at most, and a known part of it has `known`.
    Union { a: CtxId, b: CtxId, most: u32, known: u32 },
    /// A union that is known now.
    Same(CtxId),
}

/// A larger union waits until somebody reads it. So a text of many parts does not make a list for each part.
const LONG: u32 = 64;

pub struct Ctxs {
    all: Vec<Context>,
    elems: Vec<Elem>,
    /// Context number + 1 by hash, or 0.
    slots: Vec<u32>,
    /// The context with only this element.
    single: NumberMap,
    /// The union of two contexts.
    joined: NumberMap,
}

fn hash(elems: &[Elem]) -> u32 {
    let mut state = elems.len() as u64;
    for elem in elems {
        state = (state.rotate_left(5) ^ pair(elem.item, elem.tag)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    (state >> 32) as u32
}

/// The union of two sorted lists.
fn merge(a: &[Elem], b: &[Elem]) -> Vec<Elem> {
    let mut union = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut k) = (0, 0);
    while i < a.len() && k < b.len() {
        union.push(a[i].min(b[k]));
        (i, k) = (i + (a[i] <= b[k]) as usize, k + (b[k] <= a[i]) as usize);
    }
    union.extend_from_slice(&a[i..]);
    union.extend_from_slice(&b[k..]);
    union
}

impl Ctxs {
    pub fn new() -> Ctxs {
        let mut ctxs = Ctxs {
            all: Vec::new(),
            elems: Vec::new(),
            slots: vec![0; 1 << 12],
            single: NumberMap::new(1 << 12),
            joined: NumberMap::new(1 << 12),
        };
        ctxs.intern(&[]);
        ctxs
    }

    /// `elems` is sorted, without double elements.
    fn intern(&mut self, elems: &[Elem]) -> CtxId {
        let (hash, mask) = (hash(elems), self.slots.len() - 1);
        let mut at = hash as usize;
        while self.slots[at & mask] != 0 {
            let context = self.slots[at & mask] - 1;
            if let Context::Known { start, end, hash: other } = self.all[context as usize]
                && other == hash
                && &self.elems[start as usize..end as usize] == elems
            {
                return context;
            }
            at += 1;
        }
        let context = self.all.len() as CtxId;
        let start = self.elems.len() as u32;
        self.elems.extend_from_slice(elems);
        self.all.push(Context::Known { start, end: self.elems.len() as u32, hash });
        self.slots[at & mask] = context + 1;
        if self.all.len() * 2 > self.slots.len() {
            self.grow();
        }
        context
    }

    fn grow(&mut self) {
        let mask = self.slots.len() * 2 - 1;
        self.slots = vec![0; mask + 1];
        for (context, &known) in self.all.iter().enumerate() {
            let Context::Known { hash, .. } = known else { continue };
            let mut at = hash as usize;
            while self.slots[at & mask] != 0 {
                at += 1;
            }
            self.slots[at & mask] = context as u32 + 1;
        }
    }

    pub fn one(&mut self, e: Elem) -> CtxId {
        let key = pair(e.item, e.tag);
        if let Some(context) = self.single.get(key) {
            return context;
        }
        let context = self.intern(&[e]);
        self.single.insert(key, context);
        context
    }

    pub fn from_elems(&mut self, mut elems: Vec<Elem>) -> CtxId {
        elems.sort_unstable();
        elems.dedup();
        self.intern(&elems)
    }

    #[inline(always)]
    pub fn join(&mut self, a: CtxId, b: CtxId) -> CtxId {
        if a == b || b == 0 {
            a
        } else if a == 0 {
            b
        } else {
            self.join_different(a, b)
        }
    }

    #[inline(never)]
    fn join_different(&mut self, a: CtxId, b: CtxId) -> CtxId {
        let key = pair(a.min(b), a.max(b));
        if let Some(context) = self.joined.get(key) {
            return context;
        }
        let context = match (self.known(a), self.known(b)) {
            (Some(x), Some(y)) if x.len() + y.len() <= LONG as usize => {
                let union = merge(x, y);
                self.intern(&union)
            }
            _ => self.join_long(a, b),
        };
        self.joined.insert(key, context);
        context
    }

    fn join_long(&mut self, a: CtxId, b: CtxId) -> CtxId {
        let (long, other) = if self.most(a) >= self.most(b) { (a, b) } else { (b, a) };
        if let (Some(all), Some(some)) = (self.known(long), self.known(other))
            && some.iter().all(|elem| all.binary_search(elem).is_ok())
        {
            return long;
        }
        let (most, known) = (self.most(a) + self.most(b), self.size_known(a).max(self.size_known(b)).max(LONG));
        let context = self.all.len() as CtxId;
        self.all.push(Context::Union { a, b, most, known });
        // The known part doubles each time. So all lists together stay small, and double elements do not add up.
        if most > 2 * known { self.settled(context) } else { context }
    }

    /// The number of elements at most.
    fn most(&self, c: CtxId) -> u32 {
        match self.all[c as usize] {
            Context::Known { start, end, .. } => end - start,
            Context::Union { most, .. } => most,
            Context::Same(c) => self.most(c),
        }
    }

    fn size_known(&self, c: CtxId) -> u32 {
        if let Context::Union { known, .. } = self.all[c as usize] { known } else { self.most(c) }
    }

    fn known(&self, c: CtxId) -> Option<&[Elem]> {
        match self.all[c as usize] {
            Context::Known { start, end, .. } => Some(&self.elems[start as usize..end as usize]),
            Context::Union { .. } => None,
            Context::Same(c) => self.known(c),
        }
    }

    /// The one number that all equal contexts share.
    pub fn settled(&mut self, c: CtxId) -> CtxId {
        match self.all[c as usize] {
            Context::Known { .. } => c,
            Context::Same(same) => same,
            Context::Union { .. } => {
                let same = self.from_elems(self.parts(c));
                self.all[c as usize] = Context::Same(same);
                same
            }
        }
    }

    /// The elements of all known parts of a union.
    fn parts(&self, c: CtxId) -> Vec<Elem> {
        let (mut waiting, mut seen, mut elems) = (vec![c], HashSet::new(), Vec::new());
        while let Some(c) = waiting.pop() {
            if let Context::Union { a, b, .. } = self.all[c as usize] {
                waiting.extend([a, b].into_iter().filter(|&part| seen.insert(part)));
            } else {
                elems.extend_from_slice(self.known(c).expect("a known context"));
            }
        }
        elems
    }

    pub fn elems(&mut self, c: CtxId) -> &[Elem] {
        let c = self.settled(c);
        self.known(c).expect("a known context")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_is_a_union() {
        let mut ctxs = Ctxs::new();
        let (a, b) = (Elem { item: 5, tag: tag::PATH }, Elem { item: 2, tag: tag::OUTPUT | 9 << 2 });
        let (one, two) = (ctxs.one(a), ctxs.one(b));
        let both = ctxs.join(one, two);
        assert_eq!(ctxs.elems(both), [b, a]);
        assert_eq!(ctxs.join(two, one), both);
        assert_eq!(ctxs.join(both, two), both);
        assert_eq!(ctxs.join(0, two), two);
        assert_eq!(ctxs.join(two, 0), two);
        assert_eq!(ctxs.elems(0), []);
    }

    #[test]
    fn long_unions_of_the_same_parts_are_equal() {
        let mut ctxs = Ctxs::new();
        let elem = |i: u32| Elem { item: i * 7 % 1000, tag: tag::PATH };
        let ones: Vec<CtxId> = (0..300).map(|i| ctxs.one(elem(i))).collect();
        let up = ones.iter().fold(0, |all, &one| ctxs.join(all, one));
        let down = ones.iter().rev().fold(0, |all, &one| ctxs.join(one, all));
        let both = ctxs.join(up, down);
        assert_eq!(ctxs.settled(up), ctxs.settled(down));
        assert_eq!(ctxs.settled(up), ctxs.settled(both));
        let count = ctxs.all.len();
        let again = (0..100_000).fold(both, |all, i| ctxs.join(all, ones[i % 300]));
        assert_eq!(ctxs.settled(again), ctxs.settled(up));
        assert!(ctxs.all.len() < count + 2000);
    }

    #[test]
    fn many_contexts_keep_their_numbers() {
        let mut ctxs = Ctxs::new();
        let elem = |i: u32| Elem { item: i / 3, tag: i % 3 };
        let ones: Vec<CtxId> = (0..10_000).map(|i| ctxs.one(elem(i))).collect();
        let all = ones.iter().fold(0, |all, &one| ctxs.join(all, one));
        assert_eq!(ctxs.elems(all), (0..10_000).map(elem).collect::<Vec<_>>());
        assert_eq!(ctxs.from_elems((0..10_000).rev().map(elem).collect()), ctxs.settled(all));
        assert!(ctxs.elems.len() < 50_000);
        assert_eq!(ctxs.one(elem(7)), ones[7]);
    }
}
