//! "Did you mean ...?" for mistyped names.

/// Up to `limit` candidates close to `target`, closest first.
pub fn closest<'a>(target: &str, candidates: impl IntoIterator<Item = &'a str>, limit: usize) -> Vec<&'a str> {
    let target = target.to_lowercase();
    let max = (target.chars().count() / 3).max(1);
    let mut scored: Vec<(usize, &str)> = candidates
        .into_iter()
        .filter_map(|c| {
            let lower = c.to_lowercase();
            let d = distance(&target, &lower);
            // `vscode` for `code`, `python3` for `python`.
            let related = lower.starts_with(&target) || lower.contains(&target) && target.len() >= 4;
            (d <= max || related).then_some((if related { d.min(max) } else { d }, c))
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.len().cmp(&b.1.len())).then(a.1.cmp(b.1)));
    scored.into_iter().take(limit).map(|(_, c)| c).collect()
}

/// Optimal string alignment distance (Levenshtein plus transpositions).
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut d = (rows[i - 1][j] + 1).min(rows[i][j - 1] + 1).min(rows[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = d;
        }
    }
    rows[a.len()][b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_close_names() {
        let names = ["firefox", "firefox-esr", "firejail", "hello", "vscode", "vscodium"];
        assert_eq!(closest("firefxo", names, 3), ["firefox"]);
        assert_eq!(closest("firefox", names, 3), ["firefox", "firefox-esr"]);
        assert_eq!(closest("code", names, 3), ["vscode"]);
        assert!(closest("zzzzzz", names, 3).is_empty());
    }
}
