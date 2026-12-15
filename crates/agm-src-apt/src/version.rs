//! Debian version order (Debian Policy §5.6.12), as `dpkg --compare-versions`
//! applies it: `[epoch:]upstream[-revision]`, compared part by part, each
//! part as alternating non-digit and digit runs.

use std::cmp::Ordering;

/// Compare two Debian versions.
///
/// A missing epoch is `0` and a missing revision is empty. In non-digit
/// runs `~` sorts before everything, even the end of the run, and letters
/// sort before other characters; digit runs compare as numbers. Versions
/// that are not well formed still compare, by the same rule, so an odd
/// upstream index cannot stop a closure.
#[must_use]
pub fn compare_versions(left: &str, right: &str) -> Ordering {
    let (left_epoch, left_upstream, left_revision) = split(left);
    let (right_epoch, right_upstream, right_revision) = split(right);
    left_epoch
        .cmp(&right_epoch)
        .then_with(|| compare_part(left_upstream, right_upstream))
        .then_with(|| compare_part(left_revision, right_revision))
}

/// The epoch, upstream version and revision of `version`.
fn split(version: &str) -> (u64, &str, &str) {
    let (epoch, rest) = match version.split_once(':') {
        Some((epoch, rest)) if epoch.bytes().all(|byte| byte.is_ascii_digit()) => {
            (epoch.parse().unwrap_or(u64::MAX), rest)
        }
        _ => (0, version),
    };
    match rest.rsplit_once('-') {
        Some((upstream, revision)) => (epoch, upstream, revision),
        None => (epoch, rest, ""),
    }
}

/// The weight of one character of a non-digit run.
fn weight(byte: Option<u8>) -> i32 {
    match byte {
        Some(b'~') => -1,
        None => 0,
        Some(byte) if byte.is_ascii_alphabetic() => i32::from(byte),
        Some(byte) => i32::from(byte) + 256,
    }
}

/// Compare one part (upstream version or revision).
fn compare_part(left: &str, right: &str) -> Ordering {
    let (mut left, mut right) = (left.as_bytes(), right.as_bytes());
    while !left.is_empty() || !right.is_empty() {
        let left_text = left
            .iter()
            .take_while(|byte| !byte.is_ascii_digit())
            .count();
        let right_text = right
            .iter()
            .take_while(|byte| !byte.is_ascii_digit())
            .count();
        let mut index = 0;
        while index < left_text || index < right_text {
            let left_byte = (index < left_text).then(|| left[index]);
            let right_byte = (index < right_text).then(|| right[index]);
            match weight(left_byte).cmp(&weight(right_byte)) {
                Ordering::Equal => index += 1,
                other => return other,
            }
        }
        left = &left[left_text..];
        right = &right[right_text..];
        let left_digits = left.iter().take_while(|byte| byte.is_ascii_digit()).count();
        let right_digits = right
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        match number(&left[..left_digits]).cmp(&number(&right[..right_digits])) {
            Ordering::Equal => {}
            other => return other,
        }
        left = &left[left_digits..];
        right = &right[right_digits..];
    }
    Ordering::Equal
}

/// A digit run without its leading zeros, compared by length then bytes.
fn number(digits: &[u8]) -> Number<'_> {
    let start = digits.iter().take_while(|byte| **byte == b'0').count();
    Number(&digits[start..])
}

/// A decimal number of any length.
#[derive(PartialEq, Eq)]
struct Number<'a>(&'a [u8]);

impl Ord for Number<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .len()
            .cmp(&other.0.len())
            .then_with(|| self.0.cmp(other.0))
    }
}

impl PartialOrd for Number<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pairs in increasing order, from Debian Policy and dpkg's own tests.
    #[test]
    fn versions_sort_as_dpkg_sorts_them() {
        for (lower, higher) in [
            ("1.0~rc1", "1.0"),
            ("1.0~~", "1.0~"),
            ("1.0", "1.0a"),
            ("1.0a", "1.0+"),
            ("1.0", "1.0.1"),
            ("1.9", "1.10"),
            ("1.0-1", "1.0-2"),
            ("1.0-9", "1.0-10"),
            ("9.9", "1:0.1"),
            ("2.41-12", "2.41-12+deb13u1"),
            ("2.41-12+deb13u1", "2.41-12+deb13u2"),
            ("1.2.3-1ubuntu1", "1.2.3-1ubuntu1.1"),
            ("0001", "2"),
            ("a", "b"),
            ("1.0-1~bpo13+1", "1.0-1"),
        ] {
            assert_eq!(
                compare_versions(lower, higher),
                Ordering::Less,
                "{lower} < {higher}"
            );
            assert_eq!(
                compare_versions(higher, lower),
                Ordering::Greater,
                "{higher} > {lower}"
            );
        }
        for (left, right) in [
            ("1.0", "1.0"),
            ("0:1.0", "1.0"),
            ("1.01", "1.1"),
            ("1.0-", "1.0"),
            ("1.0", "1.0-0"),
        ] {
            assert_eq!(
                compare_versions(left, right),
                Ordering::Equal,
                "{left} = {right}"
            );
        }
    }
}
