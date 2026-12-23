//! Other programs. Rattle's library has no `std::process::Command`.

use std::io::{Error, Result};

unsafe extern "C" {
    fn native_run(argv: *const *const u8, input: *const u8, output: *const u8) -> i32;
}

fn with_zero(text: &[u8]) -> Result<Vec<u8>> {
    if text.contains(&0) { Err(Error::from_raw_os_error(22)) } else { Ok([text, b"\0"].concat()) }
}

/// Runs a program and gives its exit status. The first of `args` is its name. `input` and `output` are the paths of files.
/// The messages of the program go nowhere.
pub fn run(args: &[&[u8]], input: Option<&[u8]>, output: &[u8]) -> Result<i32> {
    let args = args.iter().map(|arg| with_zero(arg)).collect::<Result<Vec<_>>>()?;
    let mut argv: Vec<*const u8> = args.iter().map(|arg| arg.as_ptr()).collect();
    argv.push(std::ptr::null());
    let input = with_zero(input.unwrap_or(b"/dev/null"))?;
    let output = with_zero(output)?;
    match unsafe { native_run(argv.as_ptr(), input.as_ptr(), output.as_ptr()) } {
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
        assert_eq!(run(&[b"sh", b"-c", b"cat; exit 3"], Some(&input), &output).unwrap(), 3);
        assert_eq!(std::fs::read(path(&output)).unwrap(), b"a\nb\n");
        assert_eq!(run(&[b"no-such-program"], None, &output).unwrap_err().raw_os_error(), Some(2));
        std::fs::remove_file(path(&input)).unwrap();
        std::fs::remove_file(path(&output)).unwrap();
    }
}
