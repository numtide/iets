//! The candidates close enough to a word to be what a typo meant: a flag, a
//! command, an attribute or a variable.

/// The edit distance of `a` and `b`, in characters (Levenshtein).
pub fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let sub = diag + usize::from(ca != *cb);
            diag = row[j + 1];
            row[j + 1] = sub.min(row[j] + 1).min(diag + 1);
        }
    }
    row[b.len()]
}

/// At most `n` candidates close enough to `word` to be a typo of it, all
/// at the smallest distance found, in name order: a third of the
/// candidate, or two edits once the candidate is long enough for two to
/// be a slip rather than another word ('buidl' for 'build'). A `__` name,
/// the internal spelling of a builtin, is offered only for a `__` word.
pub fn closest<'a>(
    word: &str,
    candidates: impl IntoIterator<Item = &'a str>,
    n: usize,
) -> Vec<&'a str> {
    let internal = word.starts_with("__");
    let mut close: Vec<(usize, &str)> = (candidates.into_iter())
        .filter(|c| internal || !c.starts_with("__"))
        .map(|c| (distance(word, c), c))
        .filter(|(d, c)| {
            // in characters, as `distance` counts
            let len = c.chars().count();
            d * 3 <= len || (*d <= 2 && len >= 5)
        })
        .collect();
    close.sort_unstable();
    close.dedup();
    // a name one edit away makes one two edits away a worse guess
    let nearest = close.first().map(|(d, _)| *d);
    (close.into_iter())
        .take_while(|(d, _)| Some(*d) == nearest)
        .take(n)
        .map(|(_, c)| c)
        .collect()
}

/// The closest candidate, when it is close enough to be a typo.
pub fn suggest<'a>(word: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    closest(word, candidates, 1).into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_nearest_names_are_offered() {
        let names = ["hello", "halloy", "helion", "jello"];
        assert_eq!(closest("helloo", names, 3), ["hello"]);
        // ties come in name order
        assert_eq!(closest("hallo", names, 3), ["halloy", "hello"]);
    }

    #[test]
    fn an_internal_name_is_offered_for_an_internal_word_only() {
        let names = ["mapAttrs", "__mapAttrs"];
        assert_eq!(closest("mapAtrs", names, 3), ["mapAttrs"]);
        assert_eq!(closest("__mapAtrs", names, 3), ["__mapAttrs"]);
    }

    #[test]
    fn a_candidate_is_measured_in_characters() {
        // two characters, both edits away: six bytes long, but no typo
        assert_eq!(closest("ab", ["变量"], 3), Vec::<&str>::new());
    }
}
