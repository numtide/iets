//! Copies and escapes of texts, 32 bytes at once.

use crate::lanes::{Half, copy_lane, half, half_of_words, quoted, quoted_halves};

/// The bytes that `escape` handles at once.
pub const LANE: usize = 32;

/// Copies a text, without a call for a short one.
#[inline(always)]
pub unsafe fn copy_text(text: &[u8], to: *mut u8) {
    let size = text.len();
    unsafe {
        if size > LANE {
            return std::ptr::copy_nonoverlapping(text.as_ptr(), to, size);
        }
        // The first and the last bytes, which can overlap.
        macro_rules! ends {
            ($bytes:literal) => {
                if let (Some(first), Some(last)) = (text.first_chunk::<$bytes>(), text.last_chunk::<$bytes>()) {
                    (to as *mut [u8; $bytes]).write_unaligned(*first);
                    (to.add(size.wrapping_sub($bytes)) as *mut [u8; $bytes]).write_unaligned(*last);
                    return;
                }
            };
        }
        ends!(16);
        ends!(8);
        ends!(4);
        if let [first, .., last] = text {
            *to = *first;
            *to.add(1) = text[1];
            *to.add(size.wrapping_sub(1)) = *last;
        } else if let [only] = text {
            *to = *only;
        }
    }
}

/// Adds a text without a call for a short one.
#[inline(always)]
pub fn append(text: &[u8], out: &mut Vec<u8>) {
    out.reserve(text.len());
    // SAFETY: there is room for the text.
    unsafe {
        copy_text(text, out.as_mut_ptr().add(out.len()));
        out.set_len(out.len().wrapping_add(text.len()));
    }
}

/// Adds a text of up to `LANE` bytes with quotes, if no byte needs an escape. The result says whether all bytes are ASCII.
#[inline(always)]
pub fn append_plain(text: &[u8], out: &mut Vec<u8>) -> Option<bool> {
    let size = text.len();
    assert!(size <= LANE);
    out.reserve(LANE + 2);
    // SAFETY: there is room for `LANE + 2` bytes, and `copy_ends` writes `size` of them.
    unsafe {
        let to = out.as_mut_ptr().add(out.len());
        let (low, high) = copy_ends(text, to.add(1));
        let (special, high) = quoted_halves(low, high);
        if special != 0 {
            return None;
        }
        *to = b'"';
        *to.add(size.wrapping_add(1)) = b'"';
        out.set_len(out.len().wrapping_add(size.wrapping_add(2)));
        Some(high == 0)
    }
}

/// Copies a text of up to `LANE` bytes. The results have all its bytes, some of them twice, and spaces.
#[inline(always)]
unsafe fn copy_ends(text: &[u8], to: *mut u8) -> (Half, Half) {
    let size = text.len();
    let spaces = half([b' '; 16]);
    unsafe {
        if let (Some(first), Some(last)) = (text.first_chunk::<16>(), text.last_chunk::<16>()) {
            (to as *mut [u8; 16]).write_unaligned(*first);
            (to.add(size.wrapping_sub(16)) as *mut [u8; 16]).write_unaligned(*last);
            return (half(*first), half(*last));
        }
        if let (Some(first), Some(last)) = (text.first_chunk::<8>(), text.last_chunk::<8>()) {
            (to as *mut [u8; 8]).write_unaligned(*first);
            (to.add(size.wrapping_sub(8)) as *mut [u8; 8]).write_unaligned(*last);
            return (half_of_words([u64::from_le_bytes(*first), u64::from_le_bytes(*last)]), spaces);
        }
        let mut bytes = [b' '; 16];
        for (i, &c) in text.iter().enumerate() {
            bytes[i] = c;
            *to.add(i) = c;
        }
        (half(bytes), spaces)
    }
}

/// Escapes the text from `start` to the end, where it is. `letters` has what comes after the backslash. A control character
/// without a letter stays, or with `as_numbers` becomes `\u0000`. The result is true if all bytes are ASCII.
#[inline(always)]
pub fn escape(text: &mut Vec<u8>, start: usize, letters: &[u8; 256], as_numbers: bool) -> bool {
    let end = text.len();
    assert!(start <= end);
    text.reserve(LANE);
    // SAFETY: each lane starts before `end`, and there are `LANE` bytes after `end`.
    let (count, first, high) = unsafe {
        let bytes = text.as_mut_ptr();
        (bytes.add(end) as *mut [u8; LANE]).write([b' '; LANE]);
        let (mut count, mut first, mut high) = (0usize, end, 0);
        let mut at = start;
        while at < end {
            let (special, more) = quoted(&*(bytes.add(at) as *const [u8; LANE]));
            high |= more;
            if special != 0 {
                if count == 0 {
                    first = at;
                }
                count = count.wrapping_add(special.count_ones() as usize);
            }
            at = at.wrapping_add(LANE);
        }
        (count, first, high)
    };
    if count != 0 {
        expand(text, first, count, letters, as_numbers);
    }
    high == 0
}

/// `count` bytes from `first` on need an escape.
fn expand(text: &mut Vec<u8>, first: usize, count: usize, letters: &[u8; 256], as_numbers: bool) {
    let end = text.len();
    // The text moves so far that a write of a whole lane cannot reach a byte that is not read yet.
    let gap = count + LANE;
    text.reserve(gap + 2 * LANE);
    // SAFETY: `to + LANE <= from` at the start. An escape adds one byte at most, and there are `count` escapes. So this stays
    // true, also when `from` and the lanes go up to `LANE` bytes over the end. There is room for the lane after that.
    unsafe {
        let bytes = text.as_mut_ptr();
        std::ptr::copy(bytes.add(first), bytes.add(first + gap), end - first);
        (bytes.add(end + gap) as *mut [u8; 2 * LANE]).write([b' '; 2 * LANE]);
        let (mut from, mut to) = (bytes.add(first + gap), bytes.add(first));
        let last = bytes.add(end + gap);
        let mut lane = from;
        while lane < last {
            let (mut special, _) = quoted(&*(lane as *const [u8; LANE]));
            while special != 0 {
                let at = lane.add(special.trailing_zeros() as usize);
                special &= special.wrapping_sub(1);
                let c = *at;
                let letter = letters[c as usize];
                if letter == 0 && as_numbers {
                    let rest = std::slice::from_raw_parts(from, last.addr() - from.addr()).to_vec();
                    text.set_len(to.addr() - bytes.addr());
                    return expand_with_numbers(&rest, text, letters);
                }
                copy_lane(from, to);
                to = to.add(at.addr().wrapping_sub(from.addr()));
                from = at.add(1);
                if letter == 0 {
                    *to = c;
                    to = to.add(1);
                    continue;
                }
                (to as *mut [u8; 2]).write_unaligned([b'\\', letter]);
                to = to.add(2);
            }
            lane = lane.add(LANE);
            copy_lane(from, to);
            to = to.add(lane.addr().wrapping_sub(from.addr()));
            from = lane;
        }
        text.set_len(to.addr() - bytes.addr() - (from.addr() - last.addr()));
    }
}

/// For the rare text with a control character that has no letter.
#[cold]
fn expand_with_numbers(from: &[u8], to: &mut Vec<u8>, letters: &[u8; 256]) {
    for &c in from {
        match letters[c as usize] {
            0 if c < b' ' => to.extend_from_slice(format!("\\u{c:04x}").as_bytes()),
            0 => to.push(c),
            letter => to.extend_from_slice(&[b'\\', letter]),
        }
    }
}
