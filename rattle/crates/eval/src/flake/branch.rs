//! Which names Git allows for a branch or a tag. `isLegalRefName` of git-utils.cc asks libgit2.

pub fn is_branch_name(name: &str) -> bool {
    // libgit2 allows both of these, so Nix looks for them.
    if name == "@" || name.contains('\x7F') {
        return false;
    }
    let is_full = name.contains('/') || name.bytes().all(|c| c.is_ascii_uppercase() || c == b'_');
    (is_full || !name.starts_with('-'))
        && !name.contains("..")
        && !name.contains("@{")
        && !name.ends_with('.')
        && name.split('/').all(is_part)
}

fn is_part(part: &str) -> bool {
    let is_allowed = |c: u8| c > b' ' && !b"~^:\\?[*".contains(&c);
    !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock") && part.bytes().all(is_allowed)
}

#[cfg(test)]
mod tests {
    use super::is_branch_name;

    /// From `isLegalRefName` in the tests of libfetchers.
    #[test]
    fn names() {
        for name in [
            "A/b",
            "FOO/BAR/BAZ",
            "HEAD",
            "refs/tags/1.2.3",
            "1337",
            "foo./bar",
            "heads/foo@bar",
            "heads/fu\u{df}",
            "branch#",
            "$1",
            "foo.locke",
        ] {
            assert!(is_branch_name(name), "{name}");
        }
        for name in [
            "",
            "@",
            "*",
            "\x1F",
            "\x7F",
            "/foo",
            ".foo",
            "foo bar",
            "foo?bar",
            "foo^bar",
            "foo~bar",
            "foo:bar",
            "foo[bar",
            "foo/*/bar",
            "foo/./bar",
            "heads/foo/",
            "heads/foo..bar",
            "heads/foo\x08ar",
            "heads/v@{ation",
            "refs/heads/foo.",
            "refs///heads/foo",
            "foo.lock/bar",
        ] {
            assert!(!is_branch_name(name), "{name}");
        }
    }
}
