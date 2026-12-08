//! Python `str` semantics the ported hooks rely on. Lengths and slices count
//! code points, as Python does.

use crate::unicode_tables::{DECIMAL, WORD};

/// `str.isspace()`, also what `str.split()`, `strip()` and `re`'s `\s` use.
/// Rust's `char::is_whitespace` lacks U+001C..U+001F.
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn in_table(table: &[u32], c: char) -> bool {
    let c = c as u32;
    let (mut lo, mut hi) = (0, table.len() / 2);
    while lo < hi {
        let mid = usize::midpoint(lo, hi);
        if c < table[2 * mid] {
            hi = mid;
        } else if c > table[2 * mid + 1] {
            lo = mid + 1;
        } else {
            return true;
        }
    }
    false
}

/// `re`'s `\d` on a str pattern.
pub fn is_decimal(c: char) -> bool {
    in_table(DECIMAL, c)
}

/// `re`'s `\w` on a str pattern.
pub fn is_word(c: char) -> bool {
    in_table(WORD, c)
}

/// `s.split()`.
pub fn split_ws(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_space).filter(|p| !p.is_empty())
}

/// `" ".join(s.split())`.
pub fn join_ws(s: &str) -> String {
    split_ws(s).collect::<Vec<_>>().join(" ")
}

/// `s.strip()`.
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `s.rstrip()`.
pub fn rstrip(s: &str) -> &str {
    s.trim_end_matches(is_space)
}

/// `s[:n]`.
pub fn take(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// `len(s)`.
pub fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// `s.splitlines()`: every Unicode line boundary Python knows, `\r\n` as one.
pub fn splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        let boundary = matches!(
            c,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !boundary {
            continue;
        }
        out.push(&s[start..i]);
        let mut end = i + c.len_utf8();
        if c == '\r' {
            if let Some(&(j, '\n')) = it.peek() {
                it.next();
                end = j + 1;
            }
        }
        start = end;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// `s.lower()`. Rust's tables are a newer Unicode than CPython 3.14's for 48
/// code points; none of them changes an ASCII match or a length.
pub fn lower(s: &str) -> String {
    s.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitlines_matches_python() {
        assert_eq!(splitlines(""), Vec::<&str>::new());
        assert_eq!(splitlines("\n"), vec![""]);
        assert_eq!(splitlines("a\r\nb\rc\u{2028}d\n"), vec!["a", "b", "c", "d"]);
        assert_eq!(splitlines("a\n\nb"), vec!["a", "", "b"]);
    }

    #[test]
    fn whitespace_matches_python() {
        assert_eq!(join_ws(" a\u{1c}b\u{a0}c\t"), "a b c");
        assert_eq!(strip("\u{1f} x \u{3000}"), "x");
        assert!(!is_space('\u{200b}'));
    }

    #[test]
    fn classes_match_python() {
        assert!(is_decimal('7') && is_decimal('\u{663}') && !is_decimal('\u{b2}'));
        assert!(is_word('_') && is_word('\u{e9}') && !is_word('-') && !is_word('\u{301}'));
    }
}
