//! What Nix has from the C++ library: see `cxx.cc`.

use std::ffi::c_void;
use std::ptr::{NonNull, null, null_mut};

unsafe extern "C" {
    fn nixcore_regex_new(text: *const u8, size: usize, made: *mut *mut c_void, groups: *mut usize) -> i32;
    fn nixcore_regex_free(expression: *mut c_void);
    fn nixcore_regex_run(
        expression: *mut c_void,
        text: *const u8,
        size: usize,
        is_whole: bool,
        places: *mut *const isize,
        count: *mut usize,
    ) -> i32;
    fn nixcore_order_of_names(text: *const u8, ends: *const usize, count: u32, order: *mut u32);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Invalid,
    TooLarge,
}

const NO_MATCH: i32 = 1;

fn result_of(status: i32) -> Result<bool, Error> {
    match status {
        0 => Ok(true),
        NO_MATCH => Ok(false),
        2 => Err(Error::Invalid),
        _ => Err(Error::TooLarge),
    }
}

pub struct Expression {
    made: NonNull<c_void>,
    pub groups: usize,
}

impl Expression {
    pub fn new(text: &[u8]) -> Result<Expression, Error> {
        // The parser of the library can look at the byte after the end, and Nix has a zero there.
        let text = [text, b"\0"].concat();
        let (mut made, mut groups) = (null_mut(), 0);
        // SAFETY: the call reads only the text and writes only these places.
        result_of(unsafe { nixcore_regex_new(text.as_ptr(), text.len() - 1, &mut made, &mut groups) })?;
        Ok(Expression { made: NonNull::new(made).expect("an expression"), groups })
    }

    /// With `is_whole`, the match of all of the text, or else each match in it. `places` gets the start and the end of all of a match
    /// and of each group, or -1.
    pub fn run(&self, text: &[u8], is_whole: bool, places: &mut Vec<isize>) -> Result<(), Error> {
        let (mut first, mut count) = (null(), 0);
        places.clear();
        // SAFETY: the type is not `Sync`, so nobody else uses the expression now. The places stay until the next call.
        unsafe {
            let status =
                nixcore_regex_run(self.made.as_ptr(), text.as_ptr(), text.len(), is_whole, &mut first, &mut count);
            if result_of(status)? && count > 0 {
                places.extend_from_slice(std::slice::from_raw_parts(first, count));
            }
        }
        Ok(())
    }
}

impl Drop for Expression {
    fn drop(&mut self) {
        // SAFETY: `new` made it, and nobody has it any more.
        unsafe { nixcore_regex_free(self.made.as_ptr()) }
    }
}

/// The numbers of different names in the order of a `std::unordered_map` that gets them one after the other.
pub fn order_of_names(names: &[&[u8]]) -> Vec<u32> {
    let mut end = 0;
    let ends: Vec<usize> = names.iter().map(|name| (end += name.len(), end).1).collect();
    let mut order = vec![0; names.len()];
    // SAFETY: the ends are those of the names in the text. The names are different, so the map has all of them.
    unsafe { nixcore_order_of_names(names.concat().as_ptr(), ends.as_ptr(), names.len() as u32, order.as_mut_ptr()) };
    order
}
