//! The files that are a part of the evaluator. Nix has them in file trees of their own, beside the disk.

/// The start of each path in the tree of `<nix/…>`. A path of Nix knows its tree; here, only its text can tell.
const TREE: &[u8] = b"/__corepkgs__";
const TREE_NAMES: [&[u8]; 1] = [b"fetchurl.nix"];

pub(crate) const CALL_FLAKE: &[u8] = b"/__internal__/call-flake.nix";
pub(crate) const DERIVATION: &[u8] = b"/__internal__/derivation-internal.nix";
pub(crate) const TO_DERIVATION: &[u8] = b"/__internal__/imported-drv-to-derivation.nix";

pub(crate) struct Internal {
    path: &'static [u8],
    /// The path in its tree, which `__curPos` gives.
    pub inner: &'static [u8],
    /// The path in messages.
    pub shown: &'static [u8],
    pub text: &'static [u8],
}

const FILES: [Internal; 4] = [
    Internal {
        path: b"/__corepkgs__/fetchurl.nix",
        inner: b"/fetchurl.nix",
        shown: b"<nix/fetchurl.nix>",
        text: include_str!("nix/fetchurl.nix").as_bytes(),
    },
    Internal {
        path: CALL_FLAKE,
        inner: b"/call-flake.nix",
        shown: "«flakes-internal»/call-flake.nix".as_bytes(),
        text: include_str!("nix/call-flake.nix").as_bytes(),
    },
    Internal {
        path: DERIVATION,
        inner: b"/derivation-internal.nix",
        shown: "«nix-internal»/derivation-internal.nix".as_bytes(),
        text: include_str!("nix/derivation.nix").as_bytes(),
    },
    Internal {
        path: TO_DERIVATION,
        inner: b"/imported-drv-to-derivation.nix",
        shown: "«nix-internal»/imported-drv-to-derivation.nix".as_bytes(),
        text: include_str!("nix/imported-drv-to-derivation.nix").as_bytes(),
    },
];

pub(crate) fn find(path: &[u8]) -> Option<&'static Internal> {
    const ALL: &[Internal] = &FILES;
    if !path.starts_with(b"/__") {
        return None;
    }
    ALL.iter().find(|file| file.path == path)
}

/// The names in a folder of the tree of `<nix/…>`.
pub(crate) fn names_in(path: &[u8]) -> Option<&'static [&'static [u8]]> {
    (path == TREE).then_some(&TREE_NAMES)
}

/// The path of `<nix/x>`. `inner` is `/x`, without `..` in it.
pub fn path_in_tree(inner: &[u8]) -> Vec<u8> {
    if inner == b"/" { TREE.to_vec() } else { [TREE, inner].concat() }
}

/// `/x` for the path of `<nix/x>`.
pub fn inner_path(path: &[u8]) -> Option<&[u8]> {
    match path.strip_prefix(TREE)? {
        b"" => Some(b"/"),
        inner if inner.starts_with(b"/") => Some(inner),
        _ => None,
    }
}

/// The text of a path without its tree, as `CanonPath::abs` of Nix gives it.
pub fn plain_path(path: &[u8]) -> &[u8] {
    inner_path(path).unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_in_the_tree() {
        assert_eq!(inner_path(b"/__corepkgs__/a/b"), Some(&b"/a/b"[..]));
        assert_eq!(inner_path(b"/__corepkgs__"), Some(&b"/"[..]));
        assert_eq!(inner_path(b"/__corepkgs"), None);
        assert_eq!(inner_path(b"/__corepkgs__2"), None);
        assert_eq!(inner_path(b"/"), None);
        assert_eq!(inner_path(&path_in_tree(b"/")), Some(&b"/"[..]));
        assert_eq!(plain_path(b"/a"), b"/a");
    }
}
