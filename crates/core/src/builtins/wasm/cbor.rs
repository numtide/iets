//! RFC 8949 Section 4.2.1 deterministic CBOR codec for `nix_eval_v1`.
//!
//! Two custom CBOR tags represent Nix values outside standard CBOR:
//!
//! - Tag `40000` wraps `[root_handle, rel_path]` for a scoped Nix path.
//! - Tag `40001` wraps `[content, [ctx, ...]]` for a Nix string with context.

use std::cmp::Ordering;
use std::fmt;
use std::str::from_utf8;

use indexmap::IndexSet;
use minicbor::data::{Tag, Type};
use minicbor::decode::Decoder;
use minicbor::encode::{Encoder, Write as CborWrite};

use crate::eval::{Error, ErrorKind, EvalResult, Evaluator, Pos, bail};
use crate::print::ctx_display;
use crate::runtime::{
    AttrsObj, Ctx, FloatObj, IntObj, ListObj, PathObj, StringObj, Value, Word, ctx_to_arena,
    split_built,
};
use crate::store::path::StorePath;
use crate::syntax::symbol::FxBuild;

/// CBOR tag for a scoped Nix path (`[root_handle, rel_path]`).
pub const TAG_NIX_PATH: u64 = 40_000;
/// CBOR tag for a Nix string with store context (`[content, [ctx, ...]]`).
pub const TAG_NIX_STRING_WITH_CONTEXT: u64 = 40_001;

pub const MAX_CBOR_DEPTH: usize = 256;
pub const MAX_CBOR_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_CBOR_ITEMS: usize = 4_000_000;
/// Maximum byte length of a relative path in `fs_*` imports and output tag `40000`.
pub const MAX_REL_PATH_BYTES: usize = 4096;
/// Fixed cap on total Nix arena value bytes constructed from one CBOR output.
pub const MAX_DECODE_HOST_BYTES: usize = 256 * 1024 * 1024;

/// Canonical quiet NaN encoded as IEEE-754 half precision (`0xf9 0x7e 0x00`).
const CANONICAL_NAN_F16: u16 = 0x7e00;
/// Canonical quiet NaN as IEEE-754 binary64.
const CANONICAL_NAN_F64: f64 = f64::from_bits(0x7ff8_0000_0000_0000);

/// Scoped 1-based root path table built in canonical pre-order during input
/// encoding so Wasm guests never see absolute host directory paths.
#[derive(Debug, Default)]
pub struct PathRoots {
    roots: IndexSet<Vec<u8>, FxBuild>,
}

impl PathRoots {
    pub fn intern(&mut self, canonical_path: &[u8]) -> u32 {
        if let Some(idx) = self.roots.get_index_of(canonical_path) {
            return (idx + 1) as u32;
        }
        let (idx, _) = self.roots.insert_full(canonical_path.to_vec());
        (idx + 1) as u32
    }

    pub fn get(&self, handle: u32) -> Option<&[u8]> {
        let idx = handle.checked_sub(1)? as usize;
        self.roots.get_index(idx).map(Vec::as_slice)
    }

    pub fn len(&self) -> usize {
        self.roots.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        self.roots.iter().map(Vec::as_slice)
    }
}

/// Validates a normalized relative path (`""` for the root itself; otherwise
/// `/`-separated UTF-8 segments with no leading `/`, NUL, `""`, `.`, or `..`).
/// A segment holds no `\` or `:` on any host: Windows splits `a\..\..\x` at
/// each `\`, and reads `c:x` against a drive and `x:s` as a stream of `x`.
pub fn validate_rel_path(rel: &str) -> Result<(), &'static str> {
    if rel.is_empty() {
        return Ok(());
    }
    if rel.len() > MAX_REL_PATH_BYTES {
        return Err("relative path exceeds maximum length of 4096 bytes");
    }
    if let Some(i) = memchr::memchr3(0, b'\\', b':', rel.as_bytes()) {
        return Err(if rel.as_bytes()[i] == 0 {
            "relative path cannot contain a NUL byte"
        } else {
            "path components cannot contain '\\' or ':'"
        });
    }
    if rel.starts_with('/') {
        return Err("path must be relative");
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err("path must be normalized without empty, '.', or '..' components");
        }
    }
    Ok(())
}

/// Joins a validated normalized `rel` onto a canonical absolute `root`.
pub fn join_root(root: &[u8], rel: &str) -> Vec<u8> {
    if rel.is_empty() {
        return root.to_vec();
    }
    let mut out = Vec::with_capacity(root.len() + 1 + rel.len());
    if root != b"/" {
        out.extend_from_slice(root);
    }
    out.push(b'/');
    out.extend_from_slice(rel.as_bytes());
    out
}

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
    Nul(&'static str),
    Context(String),
    Eval(Box<Error>),
}

impl From<minicbor::encode::Error<CapacityExceeded>> for EncodeErr {
    fn from(_: minicbor::encode::Error<CapacityExceeded>) -> Self {
        Self::Capacity
    }
}

fn map_encode_err(err: EncodeErr, pos: Pos) -> Box<Error> {
    match err {
        EncodeErr::Capacity => Error::boxed(
            ErrorKind::Eval,
            format!("CBOR payload exceeds maximum size of {MAX_CBOR_BYTES} bytes"),
            pos,
        ),
        // Catchable by `builtins.tryEval` on input; output decode stays uncatchable.
        EncodeErr::Depth => Error::boxed(
            ErrorKind::Throw,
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
            "cannot pass a Nix function to `builtins.wasm`",
            pos,
        ),
        EncodeErr::Nul(what) => Error::boxed(
            ErrorKind::Eval,
            format!("CBOR {what} cannot contain a NUL byte"),
            pos,
        ),
        EncodeErr::Eval(e) => e,
    }
}

/// Recursively forces `word` and encodes it into RFC 8949 Section 4.2.1
/// deterministic CBOR, assigning 1-based handles for each distinct Nix path.
pub fn encode_arg(ev: &mut Evaluator, word: Word, pos: Pos) -> EvalResult<(Vec<u8>, PathRoots)> {
    let mut enc = Encoder::new(BoundedBuf::new(MAX_CBOR_BYTES));
    let mut roots = PathRoots::default();
    let mut items = 0usize;
    encode_value(ev, word, 0, &mut items, &mut roots, &mut enc)
        .map_err(|e| map_encode_err(e, pos))?;
    Ok((enc.into_writer().buf, roots))
}

/// Encodes a directory listing `{ entry_name: type_code }` as RFC 8949
/// Section 4.2.1 canonical CBOR for `fs_read_dir`.
pub fn encode_dir_listing<T: Copy>(
    entries: &[(Vec<u8>, T)],
    code: impl Fn(T) -> u8,
) -> Result<Vec<u8>, ()> {
    let mut sorted: Vec<(Result<&str, &[u8]>, u8)> = entries
        .iter()
        .map(|(name, kind)| (from_utf8(name).map_err(|_| name.as_slice()), code(*kind)))
        .collect();
    sorted.sort_unstable_by(|a, b| canonical_key_cmp(a.0, b.0));
    sorted.dedup_by(|a, b| key_bytes(a.0) == key_bytes(b.0));

    let mut enc = Encoder::new(BoundedBuf::new(MAX_CBOR_BYTES));
    enc.map(sorted.len() as u64).map_err(|_| ())?;
    for (name, kind) in sorted {
        match name {
            Ok(s) => enc.str(s),
            Err(b) => enc.bytes(b),
        }
        .map_err(|_| ())?;
        enc.u8(kind).map_err(|_| ())?;
    }
    Ok(enc.into_writer().buf)
}

/// Decodes one CBOR Nix value from guest memory into the evaluator arena.
pub fn decode_output(
    ev: &mut Evaluator,
    bytes: &[u8],
    roots: &PathRoots,
    pos: Pos,
) -> EvalResult<Word> {
    if bytes.len() > MAX_CBOR_BYTES {
        bail!(
            ErrorKind::Eval,
            pos,
            "CBOR payload exceeds maximum size of {MAX_CBOR_BYTES} bytes"
        );
    }
    let mut dec = Decoder::new(bytes);
    let mut tally = Tally {
        items: 0,
        built: 0,
        room: MAX_DECODE_HOST_BYTES,
    };
    let word = decode_value(ev, &mut dec, roots, 0, &mut tally, pos)?;
    if dec.position() != bytes.len() {
        bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: trailing bytes after root value"
        );
    }
    Ok(word)
}

fn key_bytes<'a>(k: Result<&'a str, &'a [u8]>) -> &'a [u8] {
    match k {
        Ok(s) => s.as_bytes(),
        Err(b) => b,
    }
}

/// RFC 8949 Section 4.2.1 bytewise order for CBOR string keys:
/// major type 2 (`bstr`, `Err`) sorts before major type 3 (`tstr`, `Ok`),
/// then by encoded length (monotone with byte length), then bytewise.
fn canonical_key_cmp(a: Result<&str, &[u8]>, b: Result<&str, &[u8]>) -> Ordering {
    let (ab, bb) = (key_bytes(a), key_bytes(b));
    a.is_ok()
        .cmp(&b.is_ok())
        .then_with(|| ab.len().cmp(&bb.len()))
        .then_with(|| ab.cmp(bb))
}

/// Encodes an IEEE-754 float in its shortest RFC 8949 Section 4.2.1 form,
/// canonicalizing every NaN to quiet NaN.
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

/// Writes already NUL-checked bytes as `tstr` when valid UTF-8, else `bstr`.
fn write_nix_bytes(bytes: &[u8], enc: &mut Encoder<BoundedBuf>) -> Result<(), EncodeErr> {
    match from_utf8(bytes) {
        Ok(text) => enc.str(text)?,
        Err(_) => enc.bytes(bytes)?,
    };
    Ok(())
}

fn encode_string(s: &StringObj, enc: &mut Encoder<BoundedBuf>) -> Result<(), EncodeErr> {
    if memchr::memchr(0, s.bytes).is_some() {
        return Err(EncodeErr::Nul("string"));
    }
    if s.ctx.is_empty() {
        return write_nix_bytes(s.bytes, enc);
    }

    let out = enc.writer();
    let mut room = out.max_bytes.saturating_sub(out.buf.len());
    let mut ctx_strs = Vec::with_capacity(s.ctx.len());
    for c in s.ctx.iter() {
        // Lint-only taint markers (`Ctx::Impure`, e.g. `toString ./x` or
        // `self.rev`) are not Nix store context.
        if !c.is_store() {
            continue;
        }
        let entry = ctx_display(c);
        room = room
            .checked_sub(entry.len() + 1)
            .ok_or(EncodeErr::Capacity)?;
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
    if ctx_strs.is_empty() {
        return write_nix_bytes(s.bytes, enc);
    }
    ctx_strs.sort_unstable();
    ctx_strs.dedup();

    enc.tag(Tag::new(TAG_NIX_STRING_WITH_CONTEXT))?;
    enc.array(2)?;
    write_nix_bytes(s.bytes, enc)?;
    enc.array(ctx_strs.len() as u64)?;
    for entry in &ctx_strs {
        enc.str(entry)?;
    }
    Ok(())
}

fn fits_items(len: usize, used: usize) -> Result<(), EncodeErr> {
    if len > MAX_CBOR_ITEMS.saturating_sub(used) {
        return Err(EncodeErr::Items);
    }
    Ok(())
}

fn encode_value(
    ev: &mut Evaluator,
    word: Word,
    depth: usize,
    items: &mut usize,
    roots: &mut PathRoots,
    enc: &mut Encoder<BoundedBuf>,
) -> Result<(), EncodeErr> {
    if depth >= MAX_CBOR_DEPTH {
        return Err(EncodeErr::Depth);
    }
    *items += 1;
    if *items > MAX_CBOR_ITEMS {
        return Err(EncodeErr::Items);
    }
    let w = ev.force(word).map_err(EncodeErr::Eval)?;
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
            if memchr::memchr(0, p.path).is_some() {
                return Err(EncodeErr::Nul("path"));
            }
            let handle = roots.intern(p.path);
            enc.tag(Tag::new(TAG_NIX_PATH))?;
            enc.array(2)?;
            enc.u32(handle)?;
            enc.str("")?;
        }
        Value::List(list) => {
            fits_items(list.len as usize, *items)?;
            enc.array(list.len as u64)?;
            for cell in list.cells() {
                encode_value(ev, cell.get(), depth + 1, items, roots, enc)?;
            }
        }
        Value::Attrs(attrs) => {
            fits_items(attrs.len(), *items)?;
            let mut entries: Vec<(Result<&'static str, &'static [u8]>, Word)> =
                Vec::with_capacity(attrs.len());
            for attr in attrs.iter() {
                let raw = ev.interner.name(attr.sym);
                if memchr::memchr(0, raw).is_some() {
                    return Err(EncodeErr::Nul("attribute name"));
                }
                entries.push((from_utf8(raw).map_err(|_| raw), attr.cell.get()));
            }
            entries.sort_unstable_by(|a, b| canonical_key_cmp(a.0, b.0));
            enc.map(entries.len() as u64)?;
            for (name, val) in entries {
                match name {
                    Ok(s) => enc.str(s)?,
                    Err(b) => enc.bytes(b)?,
                };
                encode_value(ev, val, depth + 1, items, roots, enc)?;
            }
        }
        Value::Lambda(_) | Value::PrimOp(_) | Value::PrimOpApp(_) => {
            return Err(EncodeErr::Function);
        }
    }
    Ok(())
}

struct Tally {
    items: usize,
    built: usize,
    room: usize,
}

impl Tally {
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

    fn mk_int(&mut self, ev: &mut Evaluator, n: i64, pos: Pos) -> EvalResult<Word> {
        if !Word::fits_imm(n) {
            self.build(size_of::<IntObj>(), pos)?;
        }
        Ok(ev.mk_int(n))
    }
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

fn read_definite_str<'b>(dec: &mut Decoder<'b>, pos: Pos) -> EvalResult<&'b str> {
    match dec.datatype().map_err(|e| map_dec_err(e, pos))? {
        Type::String => dec.str().map_err(|e| map_dec_err(e, pos)),
        Type::StringIndef => bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: indefinite-length text string is not allowed"
        ),
        _ => bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: expected UTF-8 text string"
        ),
    }
}

fn read_nix_string_bytes<'b>(dec: &mut Decoder<'b>, what: &str, pos: Pos) -> EvalResult<&'b [u8]> {
    let bytes = match dec.datatype().map_err(|e| map_dec_err(e, pos))? {
        Type::String => dec.str().map_err(|e| map_dec_err(e, pos))?.as_bytes(),
        Type::Bytes => dec.bytes().map_err(|e| map_dec_err(e, pos))?,
        Type::StringIndef | Type::BytesIndef => bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: indefinite-length {what} is not allowed"
        ),
        _ => bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: expected text or byte string for {what}"
        ),
    };
    if memchr::memchr(0, bytes).is_some() {
        bail!(
            ErrorKind::Eval,
            pos,
            "CBOR {what} cannot contain a NUL byte"
        );
    }
    Ok(bytes)
}

fn check_item_budget(len: usize, used: usize, pos: Pos) -> EvalResult<()> {
    if len > MAX_CBOR_ITEMS.saturating_sub(used) {
        bail!(
            ErrorKind::Eval,
            pos,
            "CBOR value exceeds maximum of {MAX_CBOR_ITEMS} items"
        );
    }
    Ok(())
}

fn decode_value(
    ev: &mut Evaluator,
    dec: &mut Decoder<'_>,
    roots: &PathRoots,
    depth: usize,
    tally: &mut Tally,
    pos: Pos,
) -> EvalResult<Word> {
    if depth >= MAX_CBOR_DEPTH {
        bail!(
            ErrorKind::Eval,
            pos,
            "CBOR nesting exceeds maximum depth of {MAX_CBOR_DEPTH}"
        );
    }
    tally.items += 1;
    if tally.items > MAX_CBOR_ITEMS {
        bail!(
            ErrorKind::Eval,
            pos,
            "CBOR value exceeds maximum of {MAX_CBOR_ITEMS} items"
        );
    }

    let ty = dec.datatype().map_err(|e| map_dec_err(e, pos))?;
    match ty {
        Type::U8 | Type::U16 | Type::U32 | Type::U64 => {
            let n = dec.u64().map_err(|e| map_dec_err(e, pos))?;
            let i = i64::try_from(n).map_err(|_| {
                Error::boxed(
                    ErrorKind::Eval,
                    format!("CBOR integer {n} overflows Nix 64-bit signed int"),
                    pos,
                )
            })?;
            tally.mk_int(ev, i, pos)
        }
        Type::I8 | Type::I16 | Type::I32 | Type::I64 => {
            let n = dec.i64().map_err(|e| map_dec_err(e, pos))?;
            tally.mk_int(ev, n, pos)
        }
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
            let x = dec.f64().map_err(|e| map_dec_err(e, pos))?;
            tally.build(size_of::<FloatObj>(), pos)?;
            Ok(ev.mk_float(if x.is_nan() { CANONICAL_NAN_F64 } else { x }))
        }
        Type::String | Type::Bytes => {
            let bytes = read_nix_string_bytes(dec, "string", pos)?;
            tally.build(size_of::<StringObj>() + bytes.len(), pos)?;
            Ok(ev.mk_string(bytes))
        }
        Type::StringIndef | Type::BytesIndef | Type::ArrayIndef | Type::MapIndef => bail!(
            ErrorKind::Eval,
            pos,
            "invalid CBOR: indefinite-length items are not allowed"
        ),
        Type::Array => {
            let raw_len = dec.array().map_err(|e| map_dec_err(e, pos))?;
            let remaining = dec.input().len() - dec.position();
            let len = checked_definite_len(raw_len, remaining, 1, "array", pos)?;
            check_item_budget(len, tally.items, pos)?;
            tally.build(size_of::<ListObj>() + len * size_of::<Word>(), pos)?;
            let mut elems = Vec::with_capacity(len);
            for _ in 0..len {
                elems.push(decode_value(ev, dec, roots, depth + 1, tally, pos)?);
            }
            Ok(ev.mk_list(&elems))
        }
        Type::Map => {
            let raw_len = dec.map().map_err(|e| map_dec_err(e, pos))?;
            let remaining = dec.input().len() - dec.position();
            let len = checked_definite_len(raw_len, remaining, 2, "map", pos)?;
            check_item_budget(len, tally.items, pos)?;
            tally.build(AttrsObj::flat_bytes(len), pos)?;
            let mut entries = Vec::with_capacity(len);
            for _ in 0..len {
                let key = read_nix_string_bytes(dec, "map key", pos)?;
                tally.build(key.len(), pos)?;
                let sym = ev.sym(key);
                let val = decode_value(ev, dec, roots, depth + 1, tally, pos)?;
                entries.push((sym, Pos::NONE, val));
            }
            ev.arena.mk_attrs(&mut entries).map_err(|dup| {
                Error::boxed(
                    ErrorKind::Eval,
                    format!(
                        "invalid CBOR: duplicate map key '{}'",
                        ev.interner.name_str(dup)
                    ),
                    pos,
                )
            })
        }
        Type::Tag => decode_tagged(ev, dec, roots, tally, pos),
        other => bail!(
            ErrorKind::Eval,
            pos,
            "unsupported CBOR value type: {other:?}"
        ),
    }
}

fn decode_tagged(
    ev: &mut Evaluator,
    dec: &mut Decoder<'_>,
    roots: &PathRoots,
    tally: &mut Tally,
    pos: Pos,
) -> EvalResult<Word> {
    let tag_num: u64 = dec.tag().map_err(|e| map_dec_err(e, pos))?.as_u64();
    match tag_num {
        TAG_NIX_PATH => {
            let raw_arr = dec.array().map_err(|e| map_dec_err(e, pos))?;
            if raw_arr != Some(2) {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "CBOR tag {TAG_NIX_PATH} expects a 2-element array [root_handle, rel_path]"
                );
            }
            let handle = dec.u32().map_err(|e| map_dec_err(e, pos))?;
            let Some(root) = roots.get(handle) else {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "CBOR path references unknown root handle {handle}"
                );
            };
            let rel = read_definite_str(dec, pos)?;
            if let Err(why) = validate_rel_path(rel) {
                bail!(ErrorKind::Eval, pos, "invalid CBOR path '{rel}': {why}");
            }
            let joined = join_root(root, rel);
            tally.build(size_of::<PathObj>() + joined.len(), pos)?;
            Ok(ev.arena.mk_path(&joined))
        }
        TAG_NIX_STRING_WITH_CONTEXT => {
            let raw_arr = dec.array().map_err(|e| map_dec_err(e, pos))?;
            if raw_arr != Some(2) {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "CBOR tag {TAG_NIX_STRING_WITH_CONTEXT} expects a 2-element array [content, [ctx, ...]]"
                );
            }
            let content = read_nix_string_bytes(dec, "string", pos)?;
            tally.build(size_of::<StringObj>() + content.len(), pos)?;
            let raw_ctx = dec.array().map_err(|e| map_dec_err(e, pos))?;
            let remaining = dec.input().len() - dec.position();
            let ctx_len = checked_definite_len(raw_ctx, remaining, 1, "context array", pos)?;
            if ctx_len == 0 {
                bail!(
                    ErrorKind::Eval,
                    pos,
                    "CBOR tag {TAG_NIX_STRING_WITH_CONTEXT} requires a non-empty context array"
                );
            }
            let mut ctxs = Vec::new();
            let mut prev: Option<&str> = None;
            for _ in 0..ctx_len {
                let entry = read_definite_str(dec, pos)?;
                if prev.is_some_and(|p| p >= entry) {
                    bail!(
                        ErrorKind::Eval,
                        pos,
                        "CBOR string context entries must be sorted and unique; '{entry}' is out of order"
                    );
                }
                prev = Some(entry);
                tally.build(size_of::<Ctx>() + entry.len(), pos)?;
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
            Ok(ev.arena.mk_string_shared(content, ctx))
        }
        _ => bail!(ErrorKind::Eval, pos, "unsupported CBOR tag {tag_num}"),
    }
}

enum CtxEntry<'a> {
    Opaque(&'a str),
    DrvDeep(&'a str),
    Built { output: &'a str, drv: &'a str },
}

fn parse_ctx_entry(entry: &str) -> Result<CtxEntry<'_>, String> {
    if memchr::memchr(0, entry.as_bytes()).is_some() {
        return Err("CBOR string context entry cannot contain a NUL byte".into());
    }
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
        derivation(from_utf8(base).unwrap_or_default(), "built")?;
        return Ok(CtxEntry::Built { output, drv });
    }
    StorePath::parse(entry)
        .map_err(|_| format!("invalid store path in CBOR string context: '{entry}'"))?;
    Ok(CtxEntry::Opaque(entry))
}

#[cfg(test)]
mod tests {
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
        let (encoded, roots) = encode_arg(&mut ev, w, Pos::NONE).expect("encode");
        assert_eq!(
            roots.iter().collect::<Vec<_>>(),
            vec![b"/tmp/example/file.nix".as_slice()]
        );
        assert!(!encoded.windows(12).any(|s| s == b"/tmp/example"));
        let decoded = decode_output(&mut ev, &encoded, &roots, Pos::NONE).expect("decode");
        let (reencoded, _) = encode_arg(&mut ev, decoded, Pos::NONE).expect("re-encode");
        assert_eq!(encoded, reencoded);
        assert_eq!(format_word(&mut ev, w), format_word(&mut ev, decoded));
    }

    #[test]
    fn tag_40000_joins_relative_paths_and_rejects_escapes() {
        let mut ev = Evaluator::new();
        let mut roots = PathRoots::default();
        let h = roots.intern(b"/tmp/workspace");
        assert_eq!(h, 1);

        let path_cbor = |handle: u32, rel: &str| {
            let mut enc = Encoder::new(Vec::new());
            enc.tag(Tag::new(TAG_NIX_PATH)).unwrap();
            enc.array(2).unwrap().u32(handle).unwrap().str(rel).unwrap();
            enc.into_writer()
        };

        let ok = decode_output(
            &mut ev,
            &path_cbor(1, "crates/a/Cargo.toml"),
            &roots,
            Pos::NONE,
        )
        .expect("valid relative path");
        assert_eq!(
            format_word(&mut ev, ok),
            "/tmp/workspace/crates/a/Cargo.toml"
        );

        for bad in ["/abs", "../escape", "a/../b", "a//b", "a/", "./a", "a\0b"] {
            assert!(
                decode_output(&mut ev, &path_cbor(1, bad), &roots, Pos::NONE).is_err(),
                "expected reject for {bad:?}"
            );
        }
        assert!(decode_output(&mut ev, &path_cbor(0, ""), &roots, Pos::NONE).is_err());
        assert!(decode_output(&mut ev, &path_cbor(2, ""), &roots, Pos::NONE).is_err());
    }

    #[test]
    fn non_utf8_strings_roundtrip_via_bstr_and_reject_nul() {
        let mut ev = Evaluator::new();
        let raw = ev.mk_string(b"\xff\xfehello");
        let (encoded, roots) = encode_arg(&mut ev, raw, Pos::NONE).expect("encode bstr");
        let decoded = decode_output(&mut ev, &encoded, &roots, Pos::NONE).expect("decode bstr");
        match decoded.view() {
            Value::String(s) => assert_eq!(s.bytes, b"\xff\xfehello"),
            _ => panic!("expected string, got {}", decoded.value_type().name()),
        }

        let mut enc = Encoder::new(Vec::new());
        enc.bytes(b"a\0b").unwrap();
        assert!(decode_output(&mut ev, &enc.into_writer(), &roots, Pos::NONE).is_err());
    }

    #[test]
    fn relative_paths_hold_no_separator_another_host_reads() {
        for ok in ["", "a", "a/b.txt", "a b/.hidden", "..a/b..", "\u{e9}/x"] {
            assert_eq!(validate_rel_path(ok), Ok(()), "{ok:?}");
        }
        for bad in [
            "/a",
            "a//b",
            "a/./b",
            "a/../b",
            "a\\..\\..\\outside.txt",
            "..\\x",
            "c:x",
            "a/c:/b",
            "f.txt:stream",
            "a\0b",
        ] {
            assert!(validate_rel_path(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn rejects_duplicate_map_keys_and_accepts_any_float_width() {
        let mut ev = Evaluator::new();
        let roots = PathRoots::default();

        // Duplicate map key "a"
        let mut dup = Encoder::new(Vec::new());
        dup.map(2)
            .unwrap()
            .str("a")
            .unwrap()
            .u8(1)
            .unwrap()
            .str("a")
            .unwrap()
            .u8(2)
            .unwrap();
        assert!(decode_output(&mut ev, &dup.into_writer(), &roots, Pos::NONE).is_err());

        // Non-shortest float64 (1.0 encoded as f64) is accepted on guest->host decode
        let mut flt = Encoder::new(Vec::new());
        flt.f64(1.0).unwrap();
        let w = decode_output(&mut ev, &flt.into_writer(), &roots, Pos::NONE).expect("f64 ok");
        assert!(matches!(w.view(), Value::Float(x) if x == 1.0));

        // Non-canonical NaN decodes to exact quiet NaN 0x7ff8_0000_0000_0000
        let mut nan = Encoder::new(Vec::new());
        nan.f64(f64::from_bits(0xfff8_0000_0000_1234)).unwrap();
        let w = decode_output(&mut ev, &nan.into_writer(), &roots, Pos::NONE).expect("nan ok");
        assert!(matches!(w.view(), Value::Float(x) if x.to_bits() == 0x7ff8_0000_0000_0000));
    }

    #[test]
    fn skips_impure_taint_rejects_ctx_nul_and_throws_on_deep_input() {
        let mut ev = Evaluator::new();
        // `toString /tmp/x` carries a lint-only `Ctx::Impure` marker, not store context.
        let w = ev.eval_string("toString /tmp/x", b"/").expect("eval");
        let (encoded, roots) = encode_arg(&mut ev, w, Pos::NONE).expect("encode tainted string");
        assert_eq!(roots.len(), 0);
        let decoded = decode_output(&mut ev, &encoded, &roots, Pos::NONE).expect("decode");
        assert!(
            matches!(decoded.view(), Value::String(s) if s.bytes == b"/tmp/x" && s.ctx.is_empty())
        );

        // Tag 40001 rejects NUL bytes inside built-output names.
        let mut bad_ctx = Encoder::new(Vec::new());
        bad_ctx.tag(Tag::new(TAG_NIX_STRING_WITH_CONTEXT)).unwrap();
        bad_ctx
            .array(2)
            .unwrap()
            .str("hi")
            .unwrap()
            .array(1)
            .unwrap()
            .str("!out\0x!/nix/store/00000000000000000000000000000000-a.drv")
            .unwrap();
        assert!(decode_output(&mut ev, &bad_ctx.into_writer(), &roots, Pos::NONE).is_err());

        // Input nesting past MAX_CBOR_DEPTH is catchable (Throw); output is not (Eval).
        let mut deep = Word::NULL;
        for _ in 0..=MAX_CBOR_DEPTH {
            deep = ev.mk_list(&[deep]);
        }
        let err = encode_arg(&mut ev, deep, Pos::NONE).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Throw);

        let mut deep_cbor = vec![0x81; MAX_CBOR_DEPTH + 1];
        deep_cbor.push(0xf6);
        let err = decode_output(&mut ev, &deep_cbor, &roots, Pos::NONE).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Eval);
    }
}
