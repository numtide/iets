//! Other programs. Rattle's library has no `std::process::Command`.

use std::io::{Error, Result};

unsafe extern "C" {
    fn native_run(
        argv: *const *const u8,
        hidden: *const u8,
        extra: *const *const u8,
        input: *const u8,
        output: *const u8,
    ) -> i32;
}

fn with_zero(text: &[u8]) -> Result<Vec<u8>> {
    if text.contains(&0) { Err(Error::from_raw_os_error(22)) } else { Ok([text, b"\0"].concat()) }
}

/// The environment of a program.
pub struct Environment<'a> {
    /// It gets the variables of this process, but not those whose names start with this text, which is not empty.
    pub hidden: &'a [u8],
    /// More variables, `NAME=VALUE`.
    pub extra: &'a [&'a [u8]],
}

/// Texts for C, and the list of their addresses with a null at its end.
struct List {
    _texts: Vec<Vec<u8>>,
    addresses: Vec<*const u8>,
}

impl List {
    fn new(texts: &[&[u8]]) -> Result<List> {
        let texts = texts.iter().map(|text| with_zero(text)).collect::<Result<Vec<_>>>()?;
        let addresses = texts.iter().map(|text| text.as_ptr()).chain([std::ptr::null()]).collect();
        Ok(List { _texts: texts, addresses })
    }
}

/// Runs a program and gives its exit status. The first of `args` is its name. `input` and `output` are the paths of files.
/// The messages of the program go nowhere.
pub fn run(args: &[&[u8]], environment: Environment, input: Option<&[u8]>, output: &[u8]) -> Result<i32> {
    let (args, extra, hidden) = (List::new(args)?, List::new(environment.extra)?, with_zero(environment.hidden)?);
    let input = with_zero(input.unwrap_or(b"/dev/null"))?;
    let output = with_zero(output)?;
    let (argv, extra) = (args.addresses.as_ptr(), extra.addresses.as_ptr());
    match unsafe { native_run(argv, hidden.as_ptr(), extra, input.as_ptr(), output.as_ptr()) } {
        error if error < 0 => Err(Error::from_raw_os_error(-error)),
        status => Ok(status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gives_output_and_status() {
        let file = |name: &str| format!("/tmp/native-program-{}-{name}", std::process::id()).into_bytes();
        let (input, output) = (file("in"), file("out"));
        let path = |path: &[u8]| String::from_utf8_lossy(path).into_owned();
        std::fs::write(path(&input), "a\nb\n").unwrap();
        let environment = || Environment { hidden: b"HO", extra: &[b"X=x y"] };
        assert_eq!(run(&[b"sh", b"-c", b"cat; exit 3"], environment(), Some(&input), &output).unwrap(), 3);
        assert_eq!(std::fs::read(path(&output)).unwrap(), b"a\nb\n");
        assert_eq!(run(&[b"sh", b"-c", b"echo $X$HOME; test \"$PATH\""], environment(), None, &output).unwrap(), 0);
        assert_eq!(std::fs::read(path(&output)).unwrap(), b"x y\n");
        assert_eq!(run(&[b"no-such-program"], environment(), None, &output).unwrap_err().raw_os_error(), Some(2));
        std::fs::remove_file(path(&input)).unwrap();
        std::fs::remove_file(path(&output)).unwrap();
    }
}
