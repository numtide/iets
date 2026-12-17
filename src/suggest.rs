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

/// The most cells of `distance` one `closest` fills, about a tenth of a
/// second: a long name missing from a large generated set would otherwise
/// hold its report for minutes.
const WORK: usize = 1 << 25;

/// At most `n` candidates close enough to `word` to be a typo of it, all
/// at the smallest distance found, in name order: a third of the
/// candidate, or two edits once the candidate is long enough for two to
/// be a slip rather than another word ('buidl' for 'build'). A `__` name,
/// the internal spelling of a builtin, is offered only for a `__` word.
/// None when the search would cost more than `WORK`.
pub fn closest<'a>(
    word: &str,
    candidates: impl IntoIterator<Item = &'a str>,
    n: usize,
) -> Vec<&'a str> {
    let internal = word.starts_with("__");
    // the edits a candidate of `len` characters may be away, as `distance`
    // counts them
    let most = |len: usize| match len >= 5 {
        true => (len / 3).max(2),
        false => len / 3,
    };
    // a candidate whose length differs by more is further away than that
    let chars = word.chars().count();
    let near: Vec<(&str, usize)> = (candidates.into_iter())
        .filter(|c| internal || !c.starts_with("__"))
        .map(|c| (c, c.chars().count()))
        .filter(|&(_, len)| chars.abs_diff(len) <= most(len))
        .collect();
    // saturating: on a 32-bit target two names of 65,536 characters wrap
    let work = (near.iter()).fold(0usize, |w, &(_, len)| {
        w.saturating_add(chars.saturating_mul(len))
    });
    if work > WORK {
        return Vec::new();
    }
    let mut close: Vec<(usize, &str)> = (near.into_iter())
        .map(|(c, len)| (distance(word, c), c, len))
        .filter(|&(d, _, len)| d <= most(len))
        .map(|(d, c, _)| (d, c))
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

    #[test]
    fn a_search_that_would_cost_too_much_offers_nothing() {
        // one edit from each of 40 names of 1,000 characters: 40 million
        // cells, more than `WORK`
        let word = "a".repeat(1_000);
        let names: Vec<String> = (0..40)
            .map(|i| format!("{}{}", "a".repeat(999), char::from(b'b' + i)))
            .collect();
        assert_eq!(
            closest(&word, names.iter().map(String::as_str), 3),
            Vec::<&str>::new()
        );
        // a tenth of them is in budget
        assert_eq!(
            closest(&word, names.iter().take(4).map(String::as_str), 1),
            [&*names[0]]
        );
    }
}
