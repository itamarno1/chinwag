//! Small fuzzy matcher for the quick switcher.

/// Scores how well `query` matches `text` (higher is better), or `None` if
/// the query's characters don't all appear in order. Case-insensitive.
pub fn score(query: &str, text: &str) -> Option<i64> {
    let q: Vec<char> = query.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    if q.is_empty() {
        return Some(0);
    }
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let mut score = 0i64;
    let mut ti = 0usize;
    let mut prev: Option<usize> = None;
    for &qc in &q {
        let found = (ti..t.len()).find(|&i| t[i] == qc)?;
        score += 10;
        let boundary = found == 0 || !t[found - 1].is_alphanumeric();
        if boundary {
            score += 15;
        }
        match prev {
            Some(p) if found == p + 1 => score += 8,
            Some(p) => score -= (found - p - 1).min(10) as i64,
            None => score -= found.min(10) as i64,
        }
        prev = Some(found);
        ti = found + 1;
    }
    let needle: String = q.iter().collect();
    let hay: String = t.iter().collect();
    if hay.starts_with(&needle) {
        score += 40;
    } else if hay.contains(&needle) {
        score += 20;
    }
    // Prefer shorter names when everything else is equal.
    score -= (t.len() as i64 - q.len() as i64).max(0) / 4;
    Some(score)
}

#[cfg(test)]
mod tests {
    use super::score;

    #[test]
    fn ranks_prefix_and_word_starts_first() {
        assert!(score("gen", "general").unwrap() > score("gen", "off-topic-agenda").unwrap());
        assert!(score("ot", "off-topic").unwrap() > score("ot", "photos").unwrap());
        assert!(score("GEN", "general").is_some());
        assert!(score("xyz", "general").is_none());
        assert!(score("gnrl", "general").is_some());
        assert_eq!(score("", "anything"), Some(0));
    }
}
