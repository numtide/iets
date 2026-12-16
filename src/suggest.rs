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

/// At most `n` candidates close enough to `word` to be a typo of it,
/// closest first, then by name: a third of the candidate, or two edits once
/// the candidate is long enough for two to be a slip rather than another
/// word ('buidl' for 'build').
pub fn closest<'a>(
    word: &str,
    candidates: impl IntoIterator<Item = &'a str>,
    n: usize,
) -> Vec<&'a str> {
    let mut close: Vec<(usize, &str)> = (candidates.into_iter())
        .map(|c| (distance(word, c), c))
        .filter(|(d, c)| d * 3 <= c.len() || (*d <= 2 && c.len() >= 5))
        .collect();
    close.sort_unstable();
    close.dedup();
    close.into_iter().take(n).map(|(_, c)| c).collect()
}

/// The closest candidate, when it is close enough to be a typo.
pub fn suggest<'a>(word: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    closest(word, candidates, 1).into_iter().next()
}
