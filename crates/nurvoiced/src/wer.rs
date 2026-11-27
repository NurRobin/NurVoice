/// Word error rate after normalisation (lowercase, punctuation and hyphens dropped,
/// so "Feature-Flag" equals "Feature Flag"). Used by the voice-test benchmark.
pub fn normalize(s: &str) -> Vec<String> {
    words(&s.to_lowercase())
}

/// Words of `s` with punctuation and hyphens dropped; the case stays.
pub fn words(s: &str) -> Vec<String> {
    s.chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

pub fn wer(reference: &str, hypothesis: &str) -> f64 {
    let r = normalize(reference);
    let h = normalize(hypothesis);
    if r.is_empty() {
        return if h.is_empty() { 0.0 } else { 1.0 };
    }
    distance(&r, &h) as f64 / r.len() as f64
}

/// Substituted, missing and extra words that turn `r` into `h`.
pub fn distance(r: &[String], h: &[String]) -> usize {
    let mut prev: Vec<usize> = (0..=h.len()).collect();
    for i in 1..=r.len() {
        let mut cur = vec![i; h.len() + 1];
        for j in 1..=h.len() {
            let sub = prev[j - 1] + usize::from(r[i - 1] != h[j - 1]);
            cur[j] = sub.min(prev[j] + 1).min(cur[j - 1] + 1);
        }
        prev = cur;
    }
    prev[h.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basics() {
        assert_eq!(wer("a b c", "a b c"), 0.0);
        assert_eq!(wer("Feature-Flag packen.", "feature flag packen"), 0.0);
        assert!((wer("a b c d", "a x c") - 0.5).abs() < 1e-9);
    }
}
