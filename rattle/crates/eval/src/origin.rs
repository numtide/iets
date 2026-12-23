//! Origins: where the names of a set were written.
//!
//! A set has a number of 24 bits. 0 means that no position is known.
//!
//! STAND-IN (team C): no literal has an origin yet, so every set has 0, and `attr_pos` finds nothing. `set.rs` and `gen.rs`
//! already call these functions at the right places.

use crate::pos::Pos;
use crate::vm::Vm;
use crate::word::*;

/// Section 9.4 of the design has the meaning of each form.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum OriginEntry {
    /// The names of a literal.
    Lit(LitId),
    /// `left // right`, with the shape of the right side.
    Pair { left: OriginId, right: OriginId, right_shape: ShapeId },
    /// One dynamic name of a literal, added to a set with the origin `base`.
    Dynamic { base: OriginId, name: Sym, literal: LitId, index: u32 },
    /// `listToAttrs` of elements with one origin.
    Value(OriginId),
    /// `listToAttrs` of a list with different origins.
    Each(Word),
    /// `functionArgs` of a function.
    Formals(BodyId),
}

/// The fields of `Vm` for this module.
#[derive(Default)]
pub struct Origins {}

impl Origins {
    pub fn literal(&mut self, _literal: LitId) -> OriginId {
        0
    }

    /// At least one side is not 0.
    pub fn pair(&mut self, _left: OriginId, _right: OriginId, _right_shape: ShapeId) -> OriginId {
        0
    }
}

impl Vm {
    /// The number of an entry. The same entry has the same number.
    pub fn origin(&mut self, _entry: OriginEntry) -> OriginId {
        0
    }

    pub fn attr_pos(&mut self, _origin: OriginId, _name: Sym) -> Option<Pos> {
        None
    }
}
