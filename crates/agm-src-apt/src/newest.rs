//! The newest-N selection (B16, `docs/refs/apt.md` §6): vendors such as
//! Microsoft and Docker keep every version they ever published in one
//! `Packages`, and apt installs the newest unless pinned, so a view may
//! carry the newest N versions of each package and leave the rest out.
//! The index is served unchanged: an older version is a `404`.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::version::compare_versions;

/// The items of `items` whose version is one of the `versions` newest of
/// their name, in Debian version order, in the order `items` has them. An
/// index may list one version twice (an `amd64` and an `all` build, say):
/// both stay.
#[must_use]
pub fn newest<T>(
    items: &[T],
    versions: usize,
    name: impl Fn(&T) -> &str,
    version: impl Fn(&T) -> &str,
) -> Vec<&T> {
    let mut by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for item in items {
        by_name.entry(name(item)).or_default().push(version(item));
    }
    for listed in by_name.values_mut() {
        listed.sort_by(|left, right| compare_versions(right, left));
        listed.dedup_by(|left, right| compare_versions(left, right) == Ordering::Equal);
        listed.truncate(versions);
    }
    items
        .iter()
        .filter(|item| {
            by_name[name(item)]
                .iter()
                .any(|kept| compare_versions(kept, version(item)) == Ordering::Equal)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_versions_of_each_name_stay_in_order() {
        let items = [
            ("code", "1.9.0-1"),
            ("code", "1.10.0-1"),
            ("code-insiders", "1.0-1"),
            ("code", "1:0.1-1"),
            ("code", "1.10.0~rc1-1"),
            ("code", "1.10.0-1"),
        ];
        let kept = newest(&items, 2, |item| item.0, |item| item.1);
        assert_eq!(
            kept,
            [
                &("code", "1.10.0-1"),
                &("code-insiders", "1.0-1"),
                &("code", "1:0.1-1"),
                &("code", "1.10.0-1"),
            ]
        );
        assert_eq!(newest(&items, 9, |item| item.0, |item| item.1).len(), 6);
    }
}
