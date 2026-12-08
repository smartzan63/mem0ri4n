//! The archive guard: would archiving one memory in favour of another lose a
//! concrete detail? Why it exists: docs/DECISIONS.md, "Archive guard".
//!
//! A concrete token is a backticked span, or a word that contains a digit, a
//! slash, an `=`, or an inner `.` or `_`; a flag (`-x`, `--name`); a `#123`
//! reference; or an `UPPER_CASE` name of three or more characters.

use std::collections::BTreeSet;

const STRIP: &[char] = &[
    '.', ',', ';', ':', '(', ')', '[', ']', '{', '}', '"', '\'', '!', '?', '*', '<', '>',
];

fn is_concrete(w: &str) -> bool {
    let chars: Vec<char> = w.chars().collect();
    if chars.len() < 2 {
        return false;
    }
    if w.contains('/') || w.contains('=') {
        return true;
    }
    if chars[0] == '-'
        && (chars[1].is_alphabetic()
            || (chars[1] == '-' && chars.len() > 2 && chars[2].is_alphabetic()))
    {
        return true;
    }
    if chars[0] == '#' && chars[1..].iter().all(char::is_ascii_digit) {
        return true;
    }
    if chars.iter().any(char::is_ascii_digit) {
        return true;
    }
    let core: Vec<char> = chars.iter().copied().filter(|c| *c != '_').collect();
    if chars.len() >= 3
        && core.iter().all(|c| c.is_alphanumeric())
        && core.iter().any(|c| c.is_alphabetic())
        && core.iter().all(|c| !c.is_lowercase())
    {
        return true;
    }
    for i in 1..chars.len().saturating_sub(1) {
        if (chars[i] == '.' || chars[i] == '_')
            && chars[i - 1].is_alphanumeric()
            && chars[i + 1].is_alphanumeric()
        {
            return true;
        }
    }
    false
}

/// Lowercased, because coverage is checked case-insensitively.
pub fn tokens(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let parts: Vec<&str> = text.split('`').collect();
    let mut rest = String::new();
    for (k, part) in parts.iter().enumerate() {
        // Odd parts sit between two backticks; an unmatched trailing one is prose.
        if k % 2 == 1 && k < parts.len() - 1 {
            let span = part.trim();
            if !span.is_empty() {
                out.insert(span.to_lowercase());
            }
        } else {
            rest.push_str(part);
            rest.push(' ');
        }
    }
    for word in rest.split_whitespace() {
        let w = word.trim_matches(STRIP);
        if is_concrete(w) {
            out.insert(w.to_lowercase());
        }
    }
    out
}

/// Tokens of `old` that `new` does not contain. Empty means archiving `old`
/// in favour of `new` loses no concrete detail.
pub fn uncovered(old: &str, new: &str) -> Vec<String> {
    let haystack = new.to_lowercase();
    tokens(old)
        .into_iter()
        .filter(|t| !haystack.contains(t.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rewording_loses_nothing() {
        let old = "The server runs mem0ri4n on port 3000.";
        let new = "mem0ri4n listens on port 3000 on the server.";
        assert!(uncovered(old, new).is_empty());
    }

    #[test]
    fn a_dropped_command_value_is_caught() {
        let old = "The loader skips the shim; set `PLUGINOVERRIDES=cache_v2=n,b` to force it.";
        let new = "The shim loads fine under the new runtime.";
        assert_eq!(uncovered(old, new), vec!["pluginoverrides=cache_v2=n,b"]);
    }

    #[test]
    fn numbers_paths_flags_and_references_count() {
        let t = tokens("Use --pooling mean in /etc/app.conf, see #29077, set MAX_JOBS to 40.");
        for want in ["--pooling", "/etc/app.conf", "#29077", "max_jobs", "40"] {
            assert!(t.contains(want), "missing {want} in {t:?}");
        }
    }

    #[test]
    fn plain_prose_has_no_tokens() {
        assert!(tokens("The build is slow on that partition, so use another one.").is_empty());
        assert!(tokens("A a I it").is_empty());
    }

    #[test]
    fn coverage_ignores_case() {
        assert!(uncovered("set MEM0RI4N_URL first", "Set mem0ri4n_url before starting").is_empty());
    }
}
