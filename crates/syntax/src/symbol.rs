/// Interned identifier or attribute name. Ids are dense and start at 0.
/// Attrsets sort by id, so id order is arbitrary but stable within a run.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Sym(pub u32);

/// Parser and compiler symbol requests in first-use order.
pub type FileSymbols = indexmap::IndexSet<Sym, FxBuild>;

pub use crate::interner::Interner;
pub use crate::sys::fx::{FxBuild, FxHashMap, FxHashSet, FxHasher, fx_bytes};
