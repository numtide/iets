//! The colors of Nix in its messages. Nix removes them if nobody can see them. Without a host there are none.

/// What starts a color, as in N/../libutil/include/nix/util/ansicolor.hh.
#[derive(Clone, Copy)]
pub(crate) struct Color(&'static [u8]);

pub(crate) const FAINT: Color = Color(b"\x1b[2m");
pub(crate) const RED: Color = Color(b"\x1b[31;1m");
pub(crate) const GREEN: Color = Color(b"\x1b[32;1m");
pub(crate) const BLUE: Color = Color(b"\x1b[34;1m");
/// Also for each argument of a message: `HintFmt` in Nix.
pub(crate) const MAGENTA: Color = Color(b"\x1b[35;1m");
pub(crate) const CYAN: Color = Color(b"\x1b[36;1m");
const NORMAL: &[u8] = b"\x1b[0m";

pub(crate) fn are_on() -> bool {
    native::host::is_there()
}

/// Adds what `write` adds, in this color.
pub(crate) fn paint(color: Color, out: &mut Vec<u8>, write: impl FnOnce(&mut Vec<u8>)) {
    if !are_on() {
        return write(out);
    }
    out.extend_from_slice(color.0);
    write(out);
    out.extend_from_slice(NORMAL);
}
