//! String contexts: which store paths a string refers to. The empty context has number 0.

use crate::table::{NumberMap, Table, filled, give_back, pair};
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
struct Span {
    start: u32,
    end: u32,
    hash: u32,
}

pub struct Ctxs {
    spans: Table<Span>,
    elems: Table<Elem>,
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
            spans: Table::growing(1 << 10),
            elems: Table::growing(1 << 10),
            slots: filled(1 << 12, 0),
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
            if self.spans.get(context).hash == hash && self.elems(context) == elems {
                return context;
            }
            at += 1;
        }
        let start = self.elems.extend(elems);
        let context = self.spans.push(Span { start, end: self.elems.len(), hash });
        self.slots[at & mask] = context + 1;
        if self.spans.len() as usize * 2 > self.slots.len() {
            self.grow();
        }
        context
    }

    fn grow(&mut self) {
        let mask = self.slots.len() * 2 - 1;
        give_back(std::mem::replace(&mut self.slots, filled(mask + 1, 0)));
        for (context, span) in self.spans.all().iter().enumerate() {
            let mut at = span.hash as usize;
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
        let union = merge(self.elems(a), self.elems(b));
        let context = self.intern(&union);
        self.joined.insert(key, context);
        context
    }

    pub fn bytes(&self) -> usize {
        let lists = self.spans.bytes() + self.elems.bytes() + self.slots.len() * 4;
        lists + self.single.bytes() + self.joined.bytes()
    }

    pub fn elems(&self, c: CtxId) -> &[Elem] {
        let span = self.spans.get(c);
        &self.elems.all()[span.start as usize..span.end as usize]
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
    fn many_contexts_keep_their_numbers() {
        let mut ctxs = Ctxs::new();
        let elem = |i: u32| Elem { item: i / 3, tag: i % 3 };
        let ones: Vec<CtxId> = (0..10_000).map(|i| ctxs.one(elem(i))).collect();
        let all = ones.iter().fold(0, |all, &one| ctxs.join(all, one));
        assert_eq!(ctxs.elems(all), (0..10_000).map(elem).collect::<Vec<_>>());
        assert_eq!(ctxs.from_elems((0..10_000).rev().map(elem).collect()), all);
        assert_eq!(ctxs.one(elem(7)), ones[7]);
    }
}
