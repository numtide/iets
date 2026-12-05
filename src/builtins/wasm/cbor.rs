//! RFC 8949 Section 4.2.1 deterministic CBOR codec for Nix values built on
//! `minicbor`.
//!
//! Two custom tags represent Nix value types that standard CBOR lacks:
//!
//! - Tag `40000` wraps an absolute UTF-8 path string for a Nix path.
//! - Tag `40001` wraps a two-element array `[text, [ctx, ...]]` for a Nix
//!   string with store context.

use std::fmt;
use std::str::from_utf8;

use minicbor::data::{Tag, Type};
use minicbor::decode::Decoder;
use minicbor::encode::{Encoder, Write as CborWrite};

use crate::compile::canon_path;
use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::print::ctx_display;
use crate::runtime::{Attr, Ctx, StringObj, Value, Word, ctx_to_arena, split_built};
use crate::store::path::StorePath;
use crate::syntax::symbol::FxHashSet;

/// CBOR tag for a Nix path. Wraps an absolute UTF-8 text string.
pub const TAG_NIX_PATH: u64 = 40_000;
/// CBOR tag for a Nix string with store context. Wraps [text, [ctx, ...]].
pub const TAG_NIX_STRING_WITH_CONTEXT: u64 = 40_001;

pub const MAX_CBOR_DEPTH: usize = 512;
pub const MAX_CBOR_BYTES: usize = 64 * 1024 * 1024;
/// Maximum canonical payload size in bytes cached by pure-call memoization.
pub const MAX_MEMO_CBOR_BYTES: usize = 16 * 1024 * 1024;
/// Items in one value, the root included, for encoding and decoding alike,
/// so what one writes the other reads.
pub const MAX_CBOR_ITEMS: usize = 1_000_000;

/// Canonical quiet NaN encoded as IEEE-754 half precision (0xf9 0x7e 0x00).
const CANONICAL_NAN_F16: u16 = 0x7e00;

#[derive(Debug)]
struct CapacityExceeded;

impl fmt::Display for CapacityExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CBOR payload exceeded size limit")
    }
}

struct BoundedBuf {
    buf: Vec<u8>,
    max_bytes: usize,
}

impl BoundedBuf {
    fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_bytes,
        }
    }
}

impl CborWrite for BoundedBuf {
    type Error = CapacityExceeded;

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
        if self.buf.len().saturating_add(bytes.len()) > self.max_bytes {
            return Err(CapacityExceeded);
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }
}

enum EncodeErr {
    Capacity,
    Depth,
    Items,
    Function,
    Unforced,
    InvalidUtf8(&'static str),
    /// A string context entry that `from_cbor` could not read back.
    Context(String),
    /// An attribute with a source position, or a set the argument passed
    /// through, whose positions a memo hit cannot give back:
    /// `builtins.unsafeGetAttrPos` would see another call's, or none.
    Positioned,
    Eval(Box<Error>),
}

impl From<minicbor::encode::Error<CapacityExceeded>> for EncodeErr {
    fn from(_: minicbor::encode::Error<CapacityExceeded>) -> Self {
        Self::Capacity
    }
}

enum EncodeMode<'a> {
    Strict(&'a mut Evaluator),
    Peek(&'a Evaluator),
    /// `Peek` for a result the memo keeps, which also refuses positions:
    /// an attribute's, and any a set may have inside a value in `passed`,
    /// what the argument handed the guest, as the same set written
    /// elsewhere does. `within` is set inside such a value.
    Result {
        ev: &'a Evaluator,
        passed: &'a FxHashSet<Word>,
        within: bool,
    },
}

impl EncodeMode<'_> {
    fn ev(&self) -> &Evaluator {
        match self {
            Self::Strict(ev) => ev,
            Self::Peek(ev) | Self::Result { ev, .. } => ev,
        }
    }

    fn resolve(&mut self, word: Word) -> Result<Word, EncodeErr> {
        match self {
            Self::Strict(ev) => ev.force(word).map_err(EncodeErr::Eval),
            Self::Peek(_) | Self::Result { .. } => word.peek_forced().ok_or(EncodeErr::Unforced),
        }
    }

    /// Notes entering `word`, forced to `w`, and says whether this entered
    /// a value the argument passed.
    fn enter(&mut self, word: Word, w: Word) -> bool {
        match self {
            Self::Result {
                passed,
                within: within @ false,
                ..
            } if passed.contains(&word) || passed.contains(&w) => {
                *within = true;
                true
            }
            _ => false,
        }
    }

    fn leave(&mut self) {
        if let Self::Result { within, .. } = self {
            *within = false;
        }
    }
}

fn map_encode_err(err: EncodeErr, pos: Pos, max_bytes: usize) -> Box<Error> {
    match err {
        EncodeErr::Capacity => Error::boxed(
            ErrorKind::Eval,
            format!("CBOR payload exceeds maximum size of {max_bytes} bytes"),
            pos,
        ),
        EncodeErr::Depth => Error::boxed(
            ErrorKind::Eval,
            format!("CBOR nesting exceeds maximum depth of {MAX_CBOR_DEPTH}"),
            pos,
        ),
        EncodeErr::Items => Error::boxed(
            ErrorKind::Eval,
            format!("CBOR value exceeds maximum of {MAX_CBOR_ITEMS} items"),
            pos,
        ),
        EncodeErr::Context(why) => Error::boxed(
            ErrorKind::Eval,
            format!("cannot serialize string context to CBOR: {why}"),
            pos,
        ),
        EncodeErr::Function => Error::boxed(
            ErrorKind::Type,
            "cannot serialize a Nix function to CBOR",
            pos,
        ),
        EncodeErr::Unforced => Error::boxed(
            ErrorKind::Eval,
            "cannot serialize an unforced thunk without forcing",
            pos,
        ),
        EncodeErr::InvalidUtf8(what) => Error::boxed(
            ErrorKind::Eval,
            format!("CBOR {what} is not valid UTF-8"),
            pos,
        ),
        EncodeErr::Positioned => Error::boxed(
            ErrorKind::Eval,
            "cannot memoize an attribute's source position",
            pos,
        ),
        EncodeErr::Eval(e) => e,
    }
}

/// Forces word and encodes its subtree into deterministic CBOR.
pub fn encode_word(ev: &mut Evaluator, word: Word, pos: Pos) -> EvalResult<Vec<u8>> {
    let mut enc = Encoder::new(BoundedBuf::new(MAX_CBOR_BYTES));
    let mut mode = EncodeMode::Strict(ev);
    encode_value(&mut mode, word, 0, &mut 0, &mut enc)
        .map_err(|e| map_encode_err(e, pos, MAX_CBOR_BYTES))?;
    Ok(enc.into_writer().buf)
}

/// Encodes word into deterministic CBOR without forcing any thunk.
/// Returns None if the value contains an unforced thunk, a function,
/// non-UTF-8 text or a context `from_cbor` cannot read, or if encoding
/// exceeds MAX_MEMO_CBOR_BYTES, MAX_CBOR_ITEMS or MAX_CBOR_DEPTH. Those
/// bounds also bound the walk of a value that shares its parts.
pub fn try_encode_forced(ev: &Evaluator, word: Word) -> Option<Vec<u8>> {
    let mut enc = Encoder::new(BoundedBuf::new(MAX_MEMO_CBOR_BYTES));
    let mut mode = EncodeMode::Peek(ev);
    encode_value(&mut mode, word, 0, &mut 0, &mut enc).ok()?;
    Some(enc.into_writer().buf)
}

/// [`try_encode_forced`] for a call's result, which the memo hands to later
/// calls: also `None` when an attribute in it has a source position, or a
/// set in it came from the argument, whose values `passed` holds: an equal
/// argument with positions would pass them through.
pub fn try_encode_result(ev: &Evaluator, word: Word, passed: &FxHashSet<Word>) -> Option<Vec<u8>> {
    let mut enc = Encoder::new(BoundedBuf::new(MAX_MEMO_CBOR_BYTES));
    let mut mode = EncodeMode::Result {
        ev,
        passed,
        within: false,
    };
    encode_value(&mut mode, word, 0, &mut 0, &mut enc).ok()?;
    Some(enc.into_writer().buf)
}

/// Forces `word` deeply and encodes it into deterministic CBOR up to
/// `MAX_MEMO_CBOR_BYTES`. Returns `Ok(None)` if the value contains a function
/// or non-UTF-8 text, or exceeds `MAX_MEMO_CBOR_BYTES` or `MAX_CBOR_DEPTH`,
/// while propagating evaluation errors raised while forcing thunks.
pub fn try_encode_strict(ev: &mut Evaluator, word: Word) -> EvalResult<Option<Vec<u8>>> {
    let mut enc = Encoder::new(BoundedBuf::new(MAX_MEMO_CBOR_BYTES));
    let mut mode = EncodeMode::Strict(ev);
    match encode_value(&mut mode, word, 0, &mut 0, &mut enc) {
        Ok(()) => Ok(Some(enc.into_writer().buf)),
        Err(EncodeErr::Eval(e)) => Err(e),
        Err(
            EncodeErr::Capacity
            | EncodeErr::Depth
            | EncodeErr::Items
            | EncodeErr::Function
            | EncodeErr::Unforced
            | EncodeErr::InvalidUtf8(_)
            | EncodeErr::Context(_)
            | EncodeErr::Positioned,
        ) => Ok(None),
    }
}

/// Decodes one deterministic CBOR value into the evaluator arena.
pub fn decode_word(ev: &mut Evaluator, bytes: &[u8], pos: Pos) -> EvalResult<Word> {
    decode_word_within(ev, bytes, usize::MAX, pos).0
}

/// [`decode_word`], building at most `room` bytes of Nix values as
/// `builtins.wasm` counts a guest's: list slots, attributes, and the bytes of
/// names, strings and paths, each counted before it is built. Also returns
/// what it counted, past `room` when that is why it failed.
pub fn decode_word_within(
    ev: &mut Evaluator,
    bytes: &[u8],
    room: usize,
    pos: Pos,
) -> (EvalResult<Word>, usize) {
    let mut tally = Tally {
        items: 0,
        built: 0,
        room,
    };
    let word = decode_root(ev, bytes, &mut tally, pos);
    (word, tally.built)
}

fn decode_root(ev: &mut Evaluator, bytes: &[u8], tally: &mut Tally, pos: Pos) -> EvalResult<Word> {
    if bytes.len() > MAX_CBOR_BYTES {
        bail!(
            ErrorKind::Eval,
            pos,
            "CBOR payload exceeds maximum size of {} bytes",
            MAX_CBOR_BYTES
        );
    }
    let mut dec = Decoder::new(bytes);
    let word = decode_value(ev, &mut dec, 0, tally, pos)?;
    if dec.position() != bytes.len() {
        bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: trailing bytes after root value"
        );
    }
    Ok(word)
}

/// What decoding one value has taken so far.
struct Tally {
    items: usize,
    built: usize,
    room: usize,
}

impl Tally {
    /// Counts `bytes` of Nix values about to be built.
    fn build(&mut self, bytes: usize, pos: Pos) -> EvalResult<()> {
        self.built = self.built.saturating_add(bytes);
        if self.built > self.room {
            bail!(
                ErrorKind::Eval,
                pos,
                "CBOR value builds more than {} bytes of Nix values",
                self.room
            );
        }
        Ok(())
    }
}

/// Encodes an IEEE-754 float in its shortest RFC 8949 Section 4.2.1 form.
fn write_canonical_float(enc: &mut Encoder<BoundedBuf>, value: f64) -> Result<(), EncodeErr> {
    if value.is_nan() {
        let b = CANONICAL_NAN_F16.to_be_bytes();
        enc.writer_mut()
            .write_all(&[0xf9, b[0], b[1]])
            .map_err(|_| EncodeErr::Capacity)?;
        return Ok(());
    }
    let f32_val = value as f32;
    if f64::from(f32_val).to_bits() == value.to_bits() {
        let mut probe = [0u8; 3];
        if Encoder::new(probe.as_mut_slice()).f16(f32_val).is_ok()
            && Decoder::new(&probe).f16().ok().map(f32::to_bits) == Some(f32_val.to_bits())
        {
            enc.writer_mut()
                .write_all(&probe)
                .map_err(|_| EncodeErr::Capacity)?;
            return Ok(());
        }
        enc.f32(f32_val)?;
    } else {
        enc.f64(value)?;
    }
    Ok(())
}

fn encode_string(s: &StringObj, enc: &mut Encoder<BoundedBuf>) -> Result<(), EncodeErr> {
    let text = from_utf8(s.bytes).map_err(|_| EncodeErr::InvalidUtf8("string"))?;
    if s.ctx.is_empty() {
        enc.str(text)?;
        return Ok(());
    }

    // each entry takes its bytes and a header byte at least, so a context
    // that cannot fit fails before all of it is rendered and sorted
    let out = enc.writer();
    let mut room = out.max_bytes.saturating_sub(out.buf.len());
    let mut ctx_strs = Vec::with_capacity(s.ctx.len());
    for c in s.ctx.iter() {
        // a lint mark has no CBOR form, and dropping it would lose the lint
        if let Ctx::Impure(_) = c {
            return Err(EncodeErr::Context(
                "a string built from a path outside the store".into(),
            ));
        }
        let entry = ctx_display(c);
        room = room
            .checked_sub(entry.len() + 1)
            .ok_or(EncodeErr::Capacity)?;
        // the entry must read back as this context, not merely as some
        // context: an output named `dev!out` would come back as `dev`
        let same = match (parse_ctx_entry(&entry).map_err(EncodeErr::Context)?, c) {
            (CtxEntry::Opaque(p), Ctx::Opaque(q)) | (CtxEntry::DrvDeep(p), Ctx::DrvDeep(q)) => {
                p.as_bytes() == *q
            }
            (CtxEntry::Built { output, drv }, Ctx::Built { drv: d, output: o }) => {
                output.as_bytes() == *o && drv.as_bytes() == *d
            }
            _ => false,
        };
        if !same {
            return Err(EncodeErr::Context(format!(
                "'{entry}' does not name its context unambiguously"
            )));
        }
        ctx_strs.push(entry);
    }
    ctx_strs.sort_unstable();
    ctx_strs.dedup();

    enc.tag(Tag::new(TAG_NIX_STRING_WITH_CONTEXT))?;
    enc.array(2)?;
    enc.str(text)?;
    enc.array(ctx_strs.len() as u64)?;
    for entry in &ctx_strs {
        enc.str(entry)?;
    }
    Ok(())
}

/// A container of `len` children fits the items left after `used`, as the
/// decoder's `check_item_budget` requires.
fn fits_items(len: usize, used: usize) -> Result<(), EncodeErr> {
    match len > MAX_CBOR_ITEMS.saturating_sub(used) {
        true => Err(EncodeErr::Items),
        false => Ok(()),
    }
}

fn encode_value(
    mode: &mut EncodeMode<'_>,
    word: Word,
    depth: usize,
    items: &mut usize,
    enc: &mut Encoder<BoundedBuf>,
) -> Result<(), EncodeErr> {
    if depth >= MAX_CBOR_DEPTH {
        return Err(EncodeErr::Depth);
    }
    *items += 1;
    if *items > MAX_CBOR_ITEMS {
        return Err(EncodeErr::Items);
    }
    let w = mode.resolve(word)?;
    let entered = mode.enter(word, w);
    match w.view() {
        Value::Int(n) => {
            enc.i64(n)?;
        }
        Value::Float(x) => {
            write_canonical_float(enc, x)?;
        }
        Value::Bool(b) => {
            enc.bool(b)?;
        }
        Value::Null => {
            enc.null()?;
        }
        Value::String(s) => {
            encode_string(s, enc)?;
        }
        Value::Path(p) => {
            let text = from_utf8(p.path).map_err(|_| EncodeErr::InvalidUtf8("path"))?;
            enc.tag(Tag::new(TAG_NIX_PATH))?;
            enc.str(text)?;
        }
        Value::List(list) => {
            fits_items(list.len as usize, *items)?;
            enc.array(list.len as u64)?;
            for cell in list.cells() {
                encode_value(mode, cell.get(), depth + 1, items, enc)?;
            }
        }
        Value::Attrs(attrs) => {
            // before collecting and sorting a set that cannot fit
            fits_items(attrs.len(), *items)?;
            let mut entries: Vec<(&'static str, Word)> = Vec::with_capacity(attrs.len());
            {
                let keeps_positions = matches!(mode, EncodeMode::Result { .. });
                if !attrs.is_empty() && matches!(mode, EncodeMode::Result { within: true, .. }) {
                    return Err(EncodeErr::Positioned);
                }
                let ev = mode.ev();
                for attr in attrs.iter() {
                    if keeps_positions && attr.pos != Pos::NONE {
                        return Err(EncodeErr::Positioned);
                    }
                    let name = from_utf8(ev.interner.name(attr.sym))
                        .map_err(|_| EncodeErr::InvalidUtf8("attribute name"))?;
                    entries.push((name, attr.cell.get()));
                }
            }
            // RFC 8949 Section 4.2.1 orders text keys by byte length first, then by bytes.
            entries.sort_unstable_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(b.0)));
            enc.map(entries.len() as u64)?;
            for (name, val) in entries {
                enc.str(name)?;
                encode_value(mode, val, depth + 1, items, enc)?;
            }
        }
        Value::Lambda(_) | Value::PrimOp(_) | Value::PrimOpApp(_) => {
            return Err(EncodeErr::Function);
        }
    }
    if entered {
        mode.leave();
    }
    Ok(())
}

fn map_dec_err(err: minicbor::decode::Error, pos: Pos) -> Box<Error> {
    Error::boxed(ErrorKind::Eval, format!("invalid CBOR: {err}"), pos)
}

fn checked_definite_len(
    raw: Option<u64>,
    remaining: usize,
    min_bytes_per_item: usize,
    what: &str,
    pos: Pos,
) -> EvalResult<usize> {
    let Some(n) = raw else {
        bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: indefinite-length {what} is not allowed"
        );
    };
    let len = usize::try_from(n).map_err(|_| {
        Error::boxed(
            ErrorKind::Eval,
            format!("invalid CBOR: {what} length overflow"),
            pos,
        )
    })?;
    if len > remaining / min_bytes_per_item {
        bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: truncated {what} of length {len}"
        );
    }
    Ok(len)
}

fn check_definite_uint_canonical(raw_first_byte: u8, val: u64, pos: Pos) -> EvalResult<()> {
    let ai = raw_first_byte & 0x1f;
    let valid = match ai {
        0..=23 => val == u64::from(ai),
        24 => val >= 24 && val <= u64::from(u8::MAX),
        25 => val > u64::from(u8::MAX) && val <= u64::from(u16::MAX),
        26 => val > u64::from(u16::MAX) && val <= u64::from(u32::MAX),
        27 => val > u64::from(u32::MAX),
        _ => false,
    };
    if !valid {
        bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: non-canonical integer encoding"
        );
    }
    Ok(())
}

/// The initial byte of the next item, which canonical checks read before
/// the decoder consumes it.
fn peek_byte(dec: &Decoder<'_>, pos: Pos) -> EvalResult<u8> {
    dec.input()
        .get(dec.position())
        .copied()
        .ok_or_else(|| Error::boxed(ErrorKind::Eval, "invalid CBOR: unexpected EOF", pos))
}

fn read_canonical_text<'b>(dec: &mut Decoder<'b>, pos: Pos) -> EvalResult<&'b str> {
    let first = peek_byte(dec, pos)?;
    if (first >> 5) != 3 {
        bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: expected UTF-8 text string"
        );
    }
    if (first & 0x1f) == 31 {
        bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: indefinite-length text string is not allowed"
        );
    }
    let s = dec.str().map_err(|e| map_dec_err(e, pos))?;
    check_definite_uint_canonical(first, s.len() as u64, pos)?;
    Ok(s)
}

/// Canonical text for a Nix `what`, which cannot hold a NUL byte.
fn read_text_no_nul<'b>(dec: &mut Decoder<'b>, what: &str, pos: Pos) -> EvalResult<&'b str> {
    let text = read_canonical_text(dec, pos)?;
    if text.as_bytes().contains(&0) {
        bail!(
            ErrorKind::Eval,
            pos,
            "CBOR {what} cannot contain a NUL byte"
        );
    }
    Ok(text)
}

fn decode_value(
    ev: &mut Evaluator,
    dec: &mut Decoder<'_>,
    depth: usize,
    tally: &mut Tally,
    pos: Pos,
) -> EvalResult<Word> {
    if depth >= MAX_CBOR_DEPTH {
        bail!(
            ErrorKind::Eval,
            pos,
            "CBOR nesting exceeds maximum depth of {}",
            MAX_CBOR_DEPTH
        );
    }
    tally.items += 1;
    if tally.items > MAX_CBOR_ITEMS {
        bail!(
            ErrorKind::Eval,
            pos,
            "CBOR value exceeds maximum of {} items",
            MAX_CBOR_ITEMS
        );
    }

    let start = dec.position();
    let first = peek_byte(dec, pos)?;
    let ty = dec.datatype().map_err(|e| map_dec_err(e, pos))?;
    match ty {
        Type::U8 | Type::U16 | Type::U32 | Type::U64 => {
            let n = dec.u64().map_err(|e| map_dec_err(e, pos))?;
            check_definite_uint_canonical(first, n, pos)?;
            let i = i64::try_from(n).map_err(|_| {
                Error::boxed(
                    ErrorKind::Eval,
                    format!("CBOR integer {n} overflows Nix 64-bit signed int"),
                    pos,
                )
            })?;
            Ok(ev.mk_int(i))
        }
        // minicbor gives these types only to negative integers, whose
        // argument is `-1 - n`, that is `!n`
        Type::I8 | Type::I16 | Type::I32 | Type::I64 => {
            let n = dec.i64().map_err(|e| map_dec_err(e, pos))?;
            check_definite_uint_canonical(first, !n as u64, pos)?;
            Ok(ev.mk_int(n))
        }
        // and `Int` only to those below `i64::MIN`
        Type::Int => bail!(
            ErrorKind::Eval,
            pos,
            "CBOR integer overflows Nix 64-bit signed int"
        ),
        Type::Bool => {
            let b = dec.bool().map_err(|e| map_dec_err(e, pos))?;
            Ok(Word::from_bool(b))
        }
        Type::Null => {
            dec.null().map_err(|e| map_dec_err(e, pos))?;
            Ok(Word::NULL)
        }
        Type::F16 | Type::F32 | Type::F64 => {
            let x = match ty {
                Type::F16 => dec.f16().map(f64::from),
                Type::F32 => dec.f32().map(f64::from),
                _ => dec.f64(),
            }
            .map_err(|e| map_dec_err(e, pos))?;
            // the encoder's own choice of width is the only canonical one
            let mut canonical = Encoder::new(BoundedBuf::new(9));
            if write_canonical_float(&mut canonical, x).is_err()
                || canonical.writer().buf != dec.input()[start..dec.position()]
            {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "invalid CBOR: non-canonical float encoding"
                );
            }
            Ok(ev.mk_float(if x.is_nan() { f64::NAN } else { x }))
        }
        Type::String => {
            let text = read_text_no_nul(dec, "string", pos)?;
            tally.build(text.len(), pos)?;
            Ok(ev.mk_string(text.as_bytes()))
        }
        Type::StringIndef | Type::BytesIndef | Type::ArrayIndef | Type::MapIndef => bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: indefinite-length items are not allowed"
        ),
        Type::Bytes => bail!(
            ErrorKind::Eval,
            pos,
            "CBOR byte strings are not supported as Nix values"
        ),
        Type::Array => {
            let raw_len = dec.array().map_err(|e| map_dec_err(e, pos))?;
            let remaining = dec.input().len() - dec.position();
            let len = checked_definite_len(raw_len, remaining, 1, "array", pos)?;
            check_definite_uint_canonical(first, len as u64, pos)?;
            check_item_budget(len, tally.items, pos)?;
            tally.build(len.saturating_mul(size_of::<Word>()), pos)?;
            let mut elems = Vec::with_capacity(len);
            for _ in 0..len {
                elems.push(decode_value(ev, dec, depth + 1, tally, pos)?);
            }
            Ok(ev.mk_list(&elems))
        }
        Type::Map => {
            let raw_len = dec.map().map_err(|e| map_dec_err(e, pos))?;
            let remaining = dec.input().len() - dec.position();
            let len = checked_definite_len(raw_len, remaining, 2, "map", pos)?;
            check_definite_uint_canonical(first, len as u64, pos)?;
            check_item_budget(len, tally.items, pos)?;
            tally.build(len.saturating_mul(size_of::<Attr>()), pos)?;
            let mut entries = Vec::with_capacity(len);
            let mut prev: Option<&str> = None;
            for _ in 0..len {
                let key = read_text_no_nul(dec, "map key", pos)?;
                // RFC 8949 Section 4.2.1: by byte length, then bytewise
                if let Some(p) = prev
                    && (key.len(), key.as_bytes()) <= (p.len(), p.as_bytes())
                {
                    bail!(
                        ErrorKind::Eval,
                        pos,
                        "invalid CBOR: map key '{}' is out of canonical order",
                        key
                    );
                }
                prev = Some(key);
                tally.build(key.len(), pos)?;
                let sym = ev.sym(key.as_bytes());
                let val = decode_value(ev, dec, depth + 1, tally, pos)?;
                entries.push((sym, Pos::NONE, val));
            }
            ev.mk_attrs(&mut entries, pos)
        }
        Type::Tag => decode_tagged(ev, dec, first, tally, pos),
        other => bail!(
            ErrorKind::Eval,
            pos,
            "unsupported CBOR value type: {:?}",
            other
        ),
    }
}

fn decode_tagged(
    ev: &mut Evaluator,
    dec: &mut Decoder<'_>,
    first: u8,
    tally: &mut Tally,
    pos: Pos,
) -> EvalResult<Word> {
    let tag = dec.tag().map_err(|e| map_dec_err(e, pos))?;
    let tag_num: u64 = tag.as_u64();
    check_definite_uint_canonical(first, tag_num, pos)?;
    match tag_num {
        TAG_NIX_PATH => {
            let text = read_text_no_nul(dec, "path", pos)?;
            if !text.starts_with('/') {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "CBOR path '{}' must be absolute",
                    text
                );
            }
            // the encoder writes a path as Nix holds it, already canonical
            let canon = canon_path(text.as_bytes());
            if canon != text.as_bytes() {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "CBOR path '{}' is not canonical",
                    text
                );
            }
            tally.build(canon.len(), pos)?;
            Ok(ev.arena.mk_path(&canon))
        }
        TAG_NIX_STRING_WITH_CONTEXT => {
            let arr_first = peek_byte(dec, pos)?;
            let raw_arr = dec.array().map_err(|e| map_dec_err(e, pos))?;
            if raw_arr != Some(2) {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "CBOR tag {} expects a 2-element array [text, [ctx, ...]]",
                    TAG_NIX_STRING_WITH_CONTEXT
                );
            }
            check_definite_uint_canonical(arr_first, 2, pos)?;
            let text = read_text_no_nul(dec, "string", pos)?;
            tally.build(text.len(), pos)?;
            let ctx_first = peek_byte(dec, pos)?;
            let raw_ctx = dec.array().map_err(|e| map_dec_err(e, pos))?;
            let remaining = dec.input().len() - dec.position();
            let ctx_len = checked_definite_len(raw_ctx, remaining, 1, "context array", pos)?;
            check_definite_uint_canonical(ctx_first, ctx_len as u64, pos)?;
            // the encoder writes a string without context as plain text, and
            // the entries sorted and without repeats
            if ctx_len == 0 {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "CBOR tag {} needs a non-empty context; a string without one is plain text",
                    TAG_NIX_STRING_WITH_CONTEXT
                );
            }
            // an entry is a store path of dozens of bytes, so the length
            // checked against one byte each would overreserve
            let mut ctxs = Vec::new();
            let mut prev: Option<&str> = None;
            for _ in 0..ctx_len {
                let entry = read_canonical_text(dec, pos)?;
                if prev.is_some_and(|p| p >= entry) {
                    bail!(
                        ErrorKind::Eval,
                        pos,
                        "CBOR string context entries must be sorted and distinct; '{}' is out of order",
                        entry
                    );
                }
                prev = Some(entry);
                tally.build(entry.len(), pos)?;
                let ctx = match parse_ctx_entry(entry)
                    .map_err(|why| Error::boxed(ErrorKind::Eval, why, pos))?
                {
                    CtxEntry::Opaque(p) => Ctx::Opaque(ev.arena.alloc_bytes(p.as_bytes())),
                    CtxEntry::DrvDeep(d) => Ctx::DrvDeep(ev.arena.alloc_bytes(d.as_bytes())),
                    CtxEntry::Built { output, drv } => Ctx::Built {
                        drv: ev.arena.alloc_bytes(drv.as_bytes()),
                        output: ev.arena.alloc_bytes(output.as_bytes()),
                    },
                };
                ctxs.push(ctx);
            }
            let ctx = ctx_to_arena(&mut ev.arena, ctxs);
            Ok(ev.arena.mk_string_shared(text.as_bytes(), ctx))
        }
        _ => bail!(ErrorKind::Eval, pos, "unsupported CBOR tag {}", tag_num),
    }
}

/// A string context entry in the syntax of value/context.cc.
enum CtxEntry<'a> {
    Opaque(&'a str),
    DrvDeep(&'a str),
    Built { output: &'a str, drv: &'a str },
}

/// `entry` taken apart, or why `from_cbor` rejects it. The encoder runs the
/// same check, so `to_cbor` writes only what this reads.
fn parse_ctx_entry(entry: &str) -> Result<CtxEntry<'_>, String> {
    let derivation = |path: &str, what: &str| -> Result<(), String> {
        let sp = StorePath::parse(path)
            .map_err(|_| format!("invalid derivation path in CBOR string context: '{entry}'"))?;
        if sp.is_derivation() {
            Ok(())
        } else {
            Err(format!(
                "{what} CBOR string context '{entry}' does not name a derivation"
            ))
        }
    };
    if let Some(drv) = entry.strip_prefix('=') {
        derivation(drv, "all-outputs")?;
        return Ok(CtxEntry::DrvDeep(drv));
    }
    if let Some(rest) = entry.strip_prefix('!') {
        // the output name ends at the first `!`, so it cannot hold one
        let Some((output, drv)) = rest.split_once('!') else {
            return Err(format!(
                "invalid built-output entry in CBOR string context: '{entry}'"
            ));
        };
        if output.is_empty() || drv.is_empty() {
            return Err(format!(
                "invalid built-output entry in CBOR string context: '{entry}'"
            ));
        }
        let (layers, base) = split_built(drv.as_bytes());
        if layers.iter().any(|name| name.is_empty()) {
            return Err(format!(
                "invalid built-output entry in CBOR string context: '{entry}'"
            ));
        }
        // `split_built` splits a `str` at ASCII `!`, so `base` is UTF-8
        derivation(from_utf8(base).unwrap_or_default(), "built")?;
        return Ok(CtxEntry::Built { output, drv });
    }
    StorePath::parse(entry)
        .map_err(|_| format!("invalid store path in CBOR string context: '{entry}'"))?;
    Ok(CtxEntry::Opaque(entry))
}

/// A container of `len` children fits the items left after `used`.
fn check_item_budget(len: usize, used: usize, pos: Pos) -> EvalResult<()> {
    if len > MAX_CBOR_ITEMS.saturating_sub(used) {
        bail!(
            ErrorKind::Eval,
            pos,
            "CBOR value exceeds maximum of {} items",
            MAX_CBOR_ITEMS
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::f64::consts::PI;

    use super::*;
    use crate::print::print_ambiguous;
    use crate::syntax::symbol::FxHashSet;

    fn format_word(ev: &mut Evaluator, w: Word) -> String {
        let mut out = Vec::new();
        let mut seen = FxHashSet::default();
        print_ambiguous(ev, w, 0, &mut out, &mut seen, 0).expect("print");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn canonical_cbor_roundtrips_all_serializable_nix_types() {
        let mut ev = Evaluator::new();
        let w = ev
            .eval_string(
                r#"{
                  intPos = 42;
                  intNeg = -9223372036854775807;
                  intZero = 0;
                  fltHalf = 1.5;
                  fltSingle = 0.10000000149011612;
                  fltDouble = 3.141592653589793;
                  bTrue = true;
                  bFalse = false;
                  n = null;
                  s = "hello world";
                  p = /tmp/example/file.nix;
                  list = [ 1 "two" [ true null ] { nested = -5; } ];
                }"#,
                b"/",
            )
            .expect("eval");
        let encoded = encode_word(&mut ev, w, Pos::NONE).expect("encode");
        let decoded = decode_word(&mut ev, &encoded, Pos::NONE).expect("decode");
        let reencoded = encode_word(&mut ev, decoded, Pos::NONE).expect("re-encode");
        assert_eq!(encoded, reencoded, "canonical CBOR must be byte-stable");
        assert_eq!(format_word(&mut ev, w), format_word(&mut ev, decoded));
    }

    /// `from_cbor` takes only what `to_cbor` writes: a path as Nix holds
    /// it, and a context that is non-empty, sorted and without repeats.
    #[test]
    fn non_canonical_paths_and_contexts_are_rejected() {
        let path = |text: &str| {
            let mut enc = Encoder::new(Vec::new());
            enc.tag(Tag::new(TAG_NIX_PATH)).unwrap().str(text).unwrap();
            enc.into_writer()
        };
        let string = |ctx: &[&str]| {
            let mut enc = Encoder::new(Vec::new());
            enc.tag(Tag::new(TAG_NIX_STRING_WITH_CONTEXT)).unwrap();
            enc.array(2).unwrap().str("x").unwrap();
            enc.array(ctx.len() as u64).unwrap();
            for c in ctx {
                enc.str(c).unwrap();
            }
            enc.into_writer()
        };
        let mut ev = Evaluator::new();
        assert!(decode_word(&mut ev, &path("/a/b"), Pos::NONE).is_ok());
        for bad in ["/a/../b", "/a//b", "/a/b/", "/a/./b"] {
            let err = decode_word(&mut ev, &path(bad), Pos::NONE).expect_err(bad);
            assert!(err.msg.contains("not canonical"), "{bad}: {}", err.msg);
        }
        let a = "/nix/store/00000000000000000000000000000000-a";
        let b = "/nix/store/11111111111111111111111111111111-b";
        assert!(decode_word(&mut ev, &string(&[a, b]), Pos::NONE).is_ok());
        for bad in [&[][..], &[b, a], &[a, a]] {
            assert!(
                decode_word(&mut ev, &string(bad), Pos::NONE).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn canonical_map_key_ordering_is_length_first() {
        let mut ev = Evaluator::new();
        let w = ev
            .eval_string(r#"{ aa = 1; z = 2; a = 3; bbb = 4; }"#, b"/")
            .expect("eval");
        let encoded = encode_word(&mut ev, w, Pos::NONE).expect("encode");
        // Expected canonical key order: "a", "z", "aa", "bbb".
        let mut dec = Decoder::new(&encoded);
        assert_eq!(dec.map().unwrap(), Some(4));
        let mut keys = Vec::new();
        for _ in 0..4 {
            keys.push(dec.str().unwrap().to_string());
            let _ = dec.i64().unwrap();
        }
        assert_eq!(keys, vec!["a", "z", "aa", "bbb"]);
    }

    #[test]
    fn preferred_float_encodings_match_rfc8949() {
        let mut ev = Evaluator::new();
        let half = ev.mk_float(1.5);
        assert_eq!(
            encode_word(&mut ev, half, Pos::NONE).unwrap(),
            [0xf9, 0x3e, 0x00]
        );

        let nan = ev.mk_float(f64::from_bits(0x7ff8_0000_0000_1234));
        assert_eq!(
            encode_word(&mut ev, nan, Pos::NONE).unwrap(),
            [0xf9, 0x7e, 0x00]
        );

        let pi = ev.mk_float(PI);
        let pi_bytes = encode_word(&mut ev, pi, Pos::NONE).unwrap();
        assert_eq!(pi_bytes.len(), 9);
        assert_eq!(pi_bytes[0], 0xfb);
    }

    #[test]
    fn string_with_context_roundtrips_all_context_kinds() {
        let mut ev = Evaluator::new();
        let expr = r#"
let
  src = "/nix/store/z4wkdlk69gck09s64a8ghpn6h7bxhkyy-source";
  drv = "/nix/store/00000000000000000000000000000000-pkg.drv";
in builtins.appendContext "payload" {
  ${src} = { path = true; };
  ${drv} = { allOutputs = true; outputs = [ "out" "dev" ]; };
}
"#;
        let w = ev.eval_string(expr, b"/").expect("eval");
        let encoded = encode_word(&mut ev, w, Pos::NONE).expect("encode");
        let decoded = decode_word(&mut ev, &encoded, Pos::NONE).expect("decode");
        let reencoded = encode_word(&mut ev, decoded, Pos::NONE).expect("re-encode");
        assert_eq!(encoded, reencoded);

        let orig = ev.force_string(w, Pos::NONE, "test").unwrap();
        let dec = ev.force_string(decoded, Pos::NONE, "test").unwrap();
        assert_eq!(orig.bytes, dec.bytes);
        assert_eq!(orig.ctx.len(), dec.ctx.len());
    }

    #[test]
    fn decoder_rejects_malformed_and_non_canonical_inputs() {
        let mut ev = Evaluator::new();
        // Indefinite-length array.
        assert!(decode_word(&mut ev, &[0x9f, 0xff], Pos::NONE).is_err());
        // Non-canonical uint 1 encoded with 1-byte argument (0x18 0x01).
        assert!(decode_word(&mut ev, &[0x18, 0x01], Pos::NONE).is_err());
        // Trailing bytes after valid integer 0.
        assert!(decode_word(&mut ev, &[0x00, 0x00], Pos::NONE).is_err());
        // Relative path under tag 40000.
        let mut enc = Encoder::new(Vec::new());
        enc.tag(Tag::new(TAG_NIX_PATH))
            .unwrap()
            .str("rel/path")
            .unwrap();
        assert!(decode_word(&mut ev, enc.writer(), Pos::NONE).is_err());
        // NUL byte inside string.
        let mut enc = Encoder::new(Vec::new());
        enc.str("a\0b").unwrap();
        assert!(decode_word(&mut ev, enc.writer(), Pos::NONE).is_err());
    }

    #[test]
    fn try_encode_forced_never_forces_unforced_thunks() {
        let mut ev = Evaluator::new();
        let w = ev
            .eval_string(r#"{ ok = 1; bad = throw "boom"; }"#, b"/")
            .expect("eval");
        assert!(try_encode_forced(&ev, w).is_none());

        let forced = ev.eval_string(r#"{ ok = 1; }"#, b"/").expect("eval");
        let forced = ev.force_deep(forced).expect("force_deep");
        assert!(try_encode_forced(&ev, forced).is_some());
    }

    /// A value that shares its parts is walked once per path, so the item
    /// budget, not its 40 list objects, bounds the work.
    #[test]
    fn a_shared_value_stops_at_the_item_budget() {
        let mut ev = Evaluator::new();
        let w = ev
            .eval_string(
                "builtins.foldl' (acc: _: [ acc acc ]) [ ] (builtins.genList (x: x) 40)",
                b"/",
            )
            .expect("eval");
        assert!(try_encode_forced(&ev, w).is_none());
        let err = encode_word(&mut ev, w, Pos::NONE).expect_err("over the budget");
        assert!(err.msg.contains("items"), "{}", err.msg);
    }

    /// What the decoder counts, the root included, the encoder counts too.
    #[test]
    fn encoder_and_decoder_share_the_item_budget() {
        let mut ev = Evaluator::new();
        let fits = ev
            .eval_string("builtins.genList (_: null) 999999", b"/")
            .expect("eval");
        let fits = ev.force_deep(fits).expect("force");
        let bytes = try_encode_forced(&ev, fits).expect("999,999 nulls fit");
        decode_word(&mut ev, &bytes, Pos::NONE).expect("and read back");
        let over = ev
            .eval_string("builtins.genList (_: null) 1000000", b"/")
            .expect("eval");
        let over = ev.force_deep(over).expect("force");
        assert!(try_encode_forced(&ev, over).is_none());
        assert!(encode_word(&mut ev, over, Pos::NONE).is_err());
    }

    /// A context entry `from_cbor` would misread or reject is not encoded.
    #[test]
    fn unreadable_context_entries_are_not_encoded() {
        let mut ev = Evaluator::new();
        let drv = "/nix/store/00000000000000000000000000000000-pkg.drv";
        for output in ["dev!out", ""] {
            let expr = format!(
                r#"builtins.appendContext "x" {{ "{drv}" = {{ outputs = [ "{output}" ]; }}; }}"#
            );
            let w = ev.eval_string(&expr, b"/").expect("eval");
            let w = ev.force_deep(w).expect("force");
            assert!(try_encode_forced(&ev, w).is_none(), "{output:?}");
            let err = encode_word(&mut ev, w, Pos::NONE).expect_err("unreadable");
            assert!(err.msg.contains("string context"), "{}", err.msg);
        }
        // a path outside the store marks the string for a lint, which CBOR
        // cannot carry
        let w = ev.eval_string("toString /tmp/x", b"/").expect("eval");
        let w = ev.force_deep(w).expect("force");
        assert!(matches!(w.view(), Value::String(s) if !s.ctx.is_empty()));
        assert!(try_encode_forced(&ev, w).is_none());
        assert!(encode_word(&mut ev, w, Pos::NONE).is_err());
    }

    #[test]
    fn decoder_rejects_non_canonical_floats_and_key_order() {
        let mut ev = Evaluator::new();
        // 1.5 fits a half: as a single or a double it is not canonical
        assert!(decode_word(&mut ev, &[0xf9, 0x3e, 0x00], Pos::NONE).is_ok());
        assert!(decode_word(&mut ev, &[0xfa, 0x3f, 0xc0, 0x00, 0x00], Pos::NONE).is_err());
        let mut double = vec![0xfb];
        double.extend(1.5f64.to_be_bytes());
        assert!(decode_word(&mut ev, &double, Pos::NONE).is_err());
        // NaN only as the documented half
        assert!(decode_word(&mut ev, &[0xf9, 0x7e, 0x00], Pos::NONE).is_ok());
        assert!(decode_word(&mut ev, &[0xf9, 0x7e, 0x01], Pos::NONE).is_err());
        assert!(decode_word(&mut ev, &[0xfa, 0x7f, 0xc0, 0x00, 0x00], Pos::NONE).is_err());
        // keys by length, then bytes: `z` before `aa`
        let ordered = [0xa2, 0x61, b'z', 0x02, 0x62, b'a', b'a', 0x01];
        assert!(decode_word(&mut ev, &ordered, Pos::NONE).is_ok());
        let swapped = [0xa2, 0x62, b'a', b'a', 0x01, 0x61, b'z', 0x02];
        let err = decode_word(&mut ev, &swapped, Pos::NONE).expect_err("out of order");
        assert!(err.msg.contains("canonical order"), "{}", err.msg);
    }

    /// A declared length past the item budget fails before the decoder
    /// reserves room for it.
    #[test]
    fn decoder_checks_lengths_against_the_item_budget() {
        let mut ev = Evaluator::new();
        let n: u32 = 10_000_000;
        let mut array = vec![0x9a];
        array.extend(n.to_be_bytes());
        array.resize(array.len() + n as usize, 0xf6);
        let err = decode_word(&mut ev, &array, Pos::NONE).expect_err("too many");
        assert!(err.msg.contains("items"), "{}", err.msg);
        let mut map = vec![0xba];
        map.extend(n.to_be_bytes());
        map.resize(map.len() + 2 * n as usize, 0xf6);
        let err = decode_word(&mut ev, &map, Pos::NONE).expect_err("too many");
        assert!(err.msg.contains("items"), "{}", err.msg);
    }

    /// Decoding counts the values it builds, a list's slots rather than the
    /// byte of CBOR each null takes, and stops before building past `room`.
    #[test]
    fn decoding_counts_the_values_it_builds() {
        let mut ev = Evaluator::new();
        let mut nulls = vec![0x99, 0x03, 0xe8];
        nulls.resize(nulls.len() + 1000, 0xf6);
        let slots = 1000 * size_of::<Word>();
        let (decoded, built) = decode_word_within(&mut ev, &nulls, slots, Pos::NONE);
        assert!(decoded.is_ok());
        assert_eq!(built, slots);
        let (decoded, built) = decode_word_within(&mut ev, &nulls, slots - 1, Pos::NONE);
        assert!(decoded.is_err());
        assert!(built > slots - 1);
        // a string counts its bytes, and a set its attributes and their names
        let set = [0xa1, 0x61, b'k', 0x63, b'a', b'b', b'c'];
        let (decoded, built) = decode_word_within(&mut ev, &set, usize::MAX, Pos::NONE);
        assert!(decoded.is_ok());
        assert_eq!(built, size_of::<Attr>() + 1 + 3);
    }
}
