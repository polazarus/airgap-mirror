//! What a hole breaks in an apt repository (B8, protocol §7.1.1): `agm
//! holes --affected`.
//!
//! apt keeps its upstream index, so a site whose `.deb` was removed in
//! transit still lists the package; apt only notices when it downloads,
//! and then the whole transaction fails. An operator needs the removed
//! packages and every package that needs one:
//!
//! - through `Pre-Depends`, `Depends` or `Recommends` (apt installs
//!   recommendations by default);
//! - through the **first alternative** of `a | b` only: apt picks `a` and
//!   fails, and installing `b` explicitly works around it;
//! - a name is broken when the newest version of the package of that name
//!   is broken in some architecture (apt installs the newest), or, for a
//!   name no package has, when every package that `Provides` it is broken;
//! - repeated until nothing changes: what needs an affected package is
//!   affected too.
//!
//! The universe is every `Packages` index of the snapshot, as one: the
//! site does not know the online side's dist sets.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::closure::{FOLLOWED, relation};
use crate::version::compare_versions;
use crate::{Error, PackageEntry};

/// The packages a set of holes breaks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Affected {
    /// The removed packages, as indexes into the entries given, sorted.
    pub removed: Vec<usize>,
    /// The packages that need a broken one, each with the first
    /// relationship that does, as `Field name`, sorted by index.
    pub affected: Vec<(usize, String)>,
}

/// The packages of `entries` that `removed` breaks: `removed[i]` says
/// whether the `.deb` of `entries[i]` is a hole.
///
/// # Errors
/// Returns [`Error::Relation`] for a relationship field this crate cannot
/// read.
///
/// # Panics
/// When `removed` is not as long as `entries`.
pub fn affected(entries: &[PackageEntry], removed: &[bool]) -> Result<Affected, Error> {
    assert_eq!(entries.len(), removed.len(), "one flag per entry");
    // Name -> the newest version, and the entries of that version.
    let mut newest: BTreeMap<&str, (&str, Vec<usize>)> = BTreeMap::new();
    let mut providers: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    let mut needs: Vec<Vec<(String, &'static str)>> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let slot = newest
            .entry(&entry.package)
            .or_insert((&entry.version, Vec::new()));
        match compare_versions(&entry.version, slot.0) {
            Ordering::Greater => *slot = (&entry.version, vec![index]),
            Ordering::Equal => slot.1.push(index),
            Ordering::Less => {}
        }
        for (_, group) in relation(entry, "Provides", &entry.relations.provides)? {
            for name in group {
                providers.entry(name).or_default().push(&entry.package);
            }
        }
        let fields = [
            &entry.relations.pre_depends,
            &entry.relations.depends,
            &entry.relations.recommends,
        ];
        let mut first = Vec::new();
        for (field, value) in FOLLOWED.into_iter().zip(fields) {
            for (_, group) in relation(entry, field, value)? {
                if let Some(name) = group.into_iter().next() {
                    first.push((name, field));
                }
            }
        }
        needs.push(first);
    }

    let mut broken: Vec<bool> = removed.to_vec();
    let mut via: BTreeMap<usize, String> = BTreeMap::new();
    loop {
        let name_broken = |name: &str, broken: &[bool]| match newest.get(name) {
            Some((_, indexes)) => indexes.iter().any(|&index| broken[index]),
            None => providers.get(name).is_some_and(|packages| {
                packages.iter().all(|package| {
                    newest
                        .get(package)
                        .is_some_and(|(_, indexes)| indexes.iter().any(|&index| broken[index]))
                })
            }),
        };
        let mut changed = Vec::new();
        for (index, first) in needs.iter().enumerate() {
            if broken[index] {
                continue;
            }
            if let Some((name, field)) = first.iter().find(|(name, _)| name_broken(name, &broken)) {
                changed.push((index, format!("{field} {name}")));
            }
        }
        if changed.is_empty() {
            break;
        }
        for (index, reason) in changed {
            broken[index] = true;
            via.insert(index, reason);
        }
    }
    let removed_set: BTreeSet<usize> = (0..entries.len()).filter(|&i| removed[i]).collect();
    Ok(Affected {
        removed: removed_set.into_iter().collect(),
        affected: via.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Relations;

    fn package(name: &str, version: &str, relations: Relations) -> PackageEntry {
        PackageEntry {
            package: name.to_string(),
            version: version.to_string(),
            architecture: "amd64".to_string(),
            filename: format!("pool/main/{name}_{version}_amd64.deb"),
            sha256: "0".repeat(64),
            size: 1,
            relations,
            source: String::new(),
            built_using: String::new(),
        }
    }

    fn rel(depends: &str, recommends: &str, provides: &str) -> Relations {
        Relations {
            depends: depends.to_string(),
            recommends: recommends.to_string(),
            provides: provides.to_string(),
            ..Relations::default()
        }
    }

    #[test]
    fn what_needs_a_hole_is_affected_through_first_alternatives_and_providers() {
        let entries = vec![
            package("libgone", "1.0", rel("", "", "")),
            package("app", "1.0", rel("libgone (>= 1)", "", "")),
            package("tool", "1.0", rel("app", "", "")),
            package("suggests", "1.0", rel("", "app", "")),
            package("second", "1.0", rel("libc6 | libgone", "", "")),
            package("first", "1.0", rel("libgone | libc6", "", "")),
            package("libc6", "1.0", rel("", "", "")),
            // A virtual name all of whose providers are broken.
            package("mta-a", "1.0", rel("libgone", "", "mail-transport-agent")),
            package("mailer", "1.0", rel("mail-transport-agent", "", "")),
            // A virtual name with one provider intact.
            package("www-a", "1.0", rel("libgone", "", "httpd")),
            package("www-b", "1.0", rel("", "", "httpd")),
            package("browser", "1.0", rel("httpd", "", "")),
            // An old version removed, the newest intact: apt takes the newest.
            package("libold", "1.0", rel("", "", "")),
            package("libold", "2.0", rel("", "", "")),
            package("user", "1.0", rel("libold", "", "")),
        ];
        let mut removed = vec![false; entries.len()];
        removed[0] = true;
        removed[12] = true;
        let result = affected(&entries, &removed).unwrap();
        assert_eq!(result.removed, [0, 12]);
        let named: Vec<(&str, &str)> = result
            .affected
            .iter()
            .map(|(index, why)| (entries[*index].package.as_str(), why.as_str()))
            .collect();
        assert_eq!(
            named,
            [
                ("app", "Depends libgone"),
                ("tool", "Depends app"),
                ("suggests", "Recommends app"),
                ("first", "Depends libgone"),
                ("mta-a", "Depends libgone"),
                ("mailer", "Depends mail-transport-agent"),
                ("www-a", "Depends libgone"),
            ]
        );
    }
}
