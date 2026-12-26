//! The glob the `lockfiles` configuration takes (A2, A5), and the site's
//! `redact` patterns (protocol §11.2, I6).
//!
//! `lockfiles = ["inputs/**/Cargo.lock"]` names the operator's lockfiles
//! below the online directory. The syntax is deliberately small: `*` is any
//! run of characters inside one path segment, `?` one character inside one,
//! `[...]` a set of characters (with `!` or `^` to negate), and a segment
//! that is exactly `**` matches any number of segments, including none.
//! Escape characters and brace expansion are not supported; the
//! configuration refuses them (A2).
//!
//! Matching is by path segment, so `*` never crosses `/`, as in a shell.

/// Whether `pattern` matches the relative path `path`.
///
/// Both are `/`-separated and relative; a leading or trailing `/` is
/// significant.
#[must_use]
pub fn matches(pattern: &str, path: &str) -> bool {
    if path.is_empty() {
        // A file always has a name; the empty path is the root.
        return false;
    }
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    segments(&pattern, &path)
}

/// Match the remaining pattern segments against the remaining path.
fn segments(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        // A whole `**` segment covers any number of segments.
        Some((&"**", rest)) => (0..=path.len()).any(|skip| segments(rest, &path[skip..])),
        Some((first, rest)) => match path.split_first() {
            None => false,
            Some((segment, tail)) => one_segment(first, segment) && segments(rest, tail),
        },
    }
}

/// Match `pattern` against one path segment: `*`, `?` and `[...]`.
fn one_segment(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    // Iterative matching with backtracking to the last `*`, which is what
    // makes `*` greedy without memory in the pattern.
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() {
            match pattern[p] {
                '*' => {
                    star = Some((p, t));
                    p += 1;
                    continue;
                }
                '?' => {
                    p += 1;
                    t += 1;
                    continue;
                }
                '[' => {
                    if let Some((true, next)) = set(&pattern, p, text[t]) {
                        p = next;
                        t += 1;
                        continue;
                    }
                }
                literal if literal == text[t] => {
                    p += 1;
                    t += 1;
                    continue;
                }
                _ => {}
            }
        }
        // Backtrack: let the last `*` swallow one more character.
        match star {
            Some((star_p, star_t)) => {
                p = star_p + 1;
                t = star_t + 1;
                star = Some((star_p, star_t + 1));
            }
            None => return false,
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// Match `text` against the set that starts at `pattern[start]` (a `[`).
///
/// Returns whether it matched and the index after the closing `]`, or
/// `None` when the set is unterminated (the configuration refuses those, so
/// this is a guard: it treats the `[` as a literal).
fn set(pattern: &[char], start: usize, text: char) -> Option<(bool, usize)> {
    let mut i = start + 1;
    let negated = pattern.get(i).is_some_and(|&c| c == '!' || c == '^');
    if negated {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while let Some(&c) = pattern.get(i) {
        if c == ']' && !first {
            return Some((matched != negated, i + 1));
        }
        first = false;
        if pattern.get(i + 1) == Some(&'-') && pattern.get(i + 2).is_some_and(|&end| end != ']') {
            let end = *pattern.get(i + 2)?;
            if c <= text && text <= end {
                matched = true;
            }
            i += 3;
        } else {
            if c == text {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn one_segment_wildcards() {
        assert!(matches("Cargo.lock", "Cargo.lock"));
        assert!(!matches("Cargo.lock", "cargo.lock"));
        assert!(matches("*.lock", "Cargo.lock"));
        assert!(!matches("*.lock", "inputs/Cargo.lock"));
        assert!(matches("Cargo.?ock", "Cargo.lock"));
        assert!(matches("Cargo.[Ll]ock", "Cargo.Lock"));
        assert!(!matches("Cargo.[!Ll]ock", "Cargo.Lock"));
        assert!(matches("[a-c]x", "bx"));
        assert!(!matches("[a-c]x", "dx"));
        assert!(matches("**", "anything"));
    }

    #[test]
    fn a_double_star_segment_matches_any_depth() {
        assert!(matches("inputs/**/Cargo.lock", "inputs/Cargo.lock"));
        assert!(matches("inputs/**/Cargo.lock", "inputs/a/Cargo.lock"));
        assert!(matches("inputs/**/Cargo.lock", "inputs/a/b/Cargo.lock"));
        assert!(!matches("inputs/**/Cargo.lock", "other/Cargo.lock"));
        assert!(!matches("inputs/**/Cargo.lock", "inputs/a/Other.lock"));
        assert!(matches("**/Cargo.lock", "a/b/Cargo.lock"));
        assert!(matches("inputs/*/Cargo.lock", "inputs/a/Cargo.lock"));
        assert!(!matches("inputs/*/Cargo.lock", "inputs/a/b/Cargo.lock"));
    }

    #[test]
    fn a_star_does_not_cross_a_segment() {
        assert!(!matches("inputs/*", "inputs/a/b"));
        assert!(matches("inputs/*/b", "inputs/a/b"));
        assert!(matches("*", "x"));
        assert!(!matches("*", ""), "the empty path is not a file");
    }

    #[test]
    fn backtracking_handles_overlapping_stars() {
        assert!(matches("*a*b", "xayb"));
        assert!(!matches("*a*b", "xaybz"), "the trailing z is not covered");
        assert!(matches("a*b*c", "aXbYc"));
        assert!(!matches("a*b*c", "aXbY"));
        assert!(matches("*.tar.gz", "thing.tar.gz"));
        assert!(!matches("*.tar.gz", "thing.tar.bz2"));
    }

    #[test]
    fn an_unterminated_set_is_a_literal_bracket() {
        // The configuration refuses this shape (A2); matching against it
        // matches nothing that is not a literal `[`.
        assert!(!matches("[abc", "a"));
        assert!(!matches("[abc", "[abc]"));
    }
}
