//! The 32-bit word that every Nix value is.
//!
//! | Range | Meaning |
//! |---|---|
//! | `0x0000_0000..0x8000_0000` | object at `BASE + 8 * word` |
//! | `0x8000_0000..0xC000_0000` | thunk at `BASE + 8 * word` |
//! | `0xC000_0000..0xC100_0000` | the constants below |
//! | `0xC100_0000..0xD000_0000` | builtin by number |
//! | `0xD000_0000..0xE000_0000` | string without context, by symbol |
//! | `0xE000_0000..=0xFFFF_FFFF` | integer of 29 bits |
//!
//! A *cell word* is what a slot or an argument holds. It is the identity of a Nix value cell, and it can be a thunk word,
//! also of a thunk that is done. A *value word* is never a thunk word. `Vm::force` maps the first to the second.

pub type Word = u32;
pub type Sym = u32;
pub type ShapeId = u32;
pub type BodyId = u32;
pub type OriginId = u32;
pub type CtxId = u32;
pub type FileId = u32;
pub type LitId = u32;

/// The address of the heap. It lies directly after the tables of `sys.rs`. So the end of the operand stacks fits in a signed number
/// of 32 bits, too, and a comparison with it is one instruction.
///
/// macOS closes the first 4 GiB of a process. There, the heap is far above all that the system places itself, and at a multiple of
/// 32 GiB, so that `word_of` subtracts nothing.
pub const BASE: usize = if cfg!(target_os = "macos") { 1 << 44 } else { 0x5C00_0000 };

/// The address in the code or in a stack that has these low 32 bits.
#[inline(always)]
pub const fn whole_address(low: u32) -> usize {
    BASE >> 32 << 32 | low as usize
}

/// "Absent", for every kind of number.
pub const NONE: u32 = u32::MAX;

pub const FIRST_THUNK: Word = 0x8000_0000;
pub const FIRST_IMMEDIATE: Word = 0xC000_0000;
pub const NULL: Word = 0xC000_0000;
pub const FALSE: Word = 0xC000_0001;
pub const TRUE: Word = 0xC000_0002;
/// An entry of a mapped set that nobody has read. It never leaves `set.rs`.
pub const HOLE: Word = 0xC000_0003;
/// A failure. The error is in `vm.error`.
pub const ERR: Word = 0xC000_0004;
/// The only empty list, and the only empty set.
pub const EMPTY_LIST: Word = 0xC000_0005;
pub const EMPTY_SET: Word = 0xC000_0006;
pub const FIRST_BUILTIN: Word = 0xC100_0000;
pub const FIRST_SYMBOL: Word = 0xD000_0000;
pub const FIRST_INT: Word = 0xE000_0000;

/// The low byte of an object's header.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Kind {
    Set = 1,
    List,
    Lambda,
    Str,
    Path,
    Float,
    Big,
    Pap,
    Frame,
    Mapped,
    Overlay,
    Buffer,
}

#[inline(always)]
pub fn is_thunk(w: Word) -> bool {
    (w as i32) < (FIRST_IMMEDIATE as i32)
}

#[inline(always)]
pub fn is_obj(w: Word) -> bool {
    (w as i32) >= 0
}

#[inline(always)]
pub fn is_small_int(w: Word) -> bool {
    w >= FIRST_INT
}

#[inline(always)]
pub fn is_symbol(w: Word) -> bool {
    w >> 28 == FIRST_SYMBOL >> 28
}

#[inline(always)]
pub fn is_builtin(w: Word) -> bool {
    (FIRST_BUILTIN..FIRST_SYMBOL).contains(&w)
}

/// The value of a small integer.
#[inline(always)]
pub fn small_int(w: Word) -> i64 {
    (((w << 3) as i32) >> 3) as i64
}

#[inline(always)]
pub fn small_int_word(i: i64) -> Option<Word> {
    if (-(1 << 28)..1 << 28).contains(&i) { Some(FIRST_INT | (i as u32 & 0x1FFF_FFFF)) } else { None }
}

#[inline(always)]
pub fn bool_word(b: bool) -> Word {
    FALSE + b as u32
}

#[inline(always)]
pub fn sym_word(s: Sym) -> Word {
    FIRST_SYMBOL | s
}

/// The symbol of a word for which `is_symbol` holds.
#[inline(always)]
pub fn word_sym(w: Word) -> Sym {
    w & 0x0FFF_FFFF
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_ints_keep_their_sign() {
        for i in [0, 1, -1, 12345, -12345, (1 << 28) - 1, -(1 << 28)] {
            let w = small_int_word(i).unwrap();
            assert!(is_small_int(w) && !is_thunk(w) && !is_obj(w));
            assert_eq!(small_int(w), i);
        }
        assert_eq!(small_int_word(1 << 28), None);
        assert_eq!(small_int_word(-(1 << 28) - 1), None);
    }

    #[test]
    fn ranges_do_not_overlap() {
        let words = [0, FIRST_THUNK, NULL, EMPTY_SET, FIRST_BUILTIN, FIRST_SYMBOL, FIRST_INT];
        for w in words {
            let kinds = [is_obj(w), is_thunk(w), is_builtin(w), is_symbol(w), is_small_int(w)];
            assert!(kinds.iter().filter(|&&yes| yes).count() <= 1, "{w:x}");
        }
        assert!(is_thunk(0xBFFF_FFFF) && !is_thunk(NULL) && is_obj(0x7FFF_FFFF));
    }
}
