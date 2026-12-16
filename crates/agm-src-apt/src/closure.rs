//! The subset closure (B5; DESIGN §7.3): which packages of a dist set a
//! subset mirror carries.
//!
//! A dist set is the suites of one repository (for example `trixie`,
//! `trixie-updates` and `trixie-security`), resolved as one universe. The
//! roots are the pins, every `Essential: yes` package and every
//! `Priority: required` one. From each package selected, the closure
//! follows `Pre-Depends`, `Depends` and `Recommends` (apt installs
//! recommendations by default), and conservatively:
//!
//! - every alternative of `a | b`;
//! - for every name, the real package of that name and every package that
//!   `Provides` it, whatever the version a relationship asks for;
//! - multi-arch qualifiers (`:any`, `:native`, `:amd64`) are dropped: the
//!   name is taken in every architecture the dist set has, `all` included.
//!
//! For each name taken, the newest version of each architecture in each
//! suite is selected: what apt installs, whichever suite its pinning
//! prefers (a `-backports` suite is not preferred by default, so the
//! release's own version stays). A relationship nothing satisfies is
//! reported, not an error: the rest of the closure is kept (an
//! unsatisfiable optional branch must not cut its root, the lesson of the
//! cargo planner, DESIGN §6.1).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::version::compare_versions;
use crate::{Error, PackageEntry};

/// The packages a subset carries.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Closure {
    /// The entries selected, as `(suite, index)` into the suites given,
    /// sorted.
    pub selected: Vec<(usize, usize)>,
    /// Relationships nothing in the dist set satisfies, as
    /// `package: relationship`, sorted.
    pub unresolved: Vec<String>,
    /// Pins the dist set has no package of, sorted.
    pub missing_pins: Vec<String>,
}

/// The relationship fields the closure follows.
pub(crate) const FOLLOWED: [&str; 3] = ["Pre-Depends", "Depends", "Recommends"];

/// The closure of `pins` over `suites`, the parsed `Packages` of each suite
/// of one dist set (every component and architecture of a suite in one
/// list; an entry listed twice, as `binary-amd64` and `binary-all` list
/// `all` packages, counts once).
///
/// # Errors
/// [`Error::Relation`] when a relationship or `Provides` field of a
/// selected package, or a `Provides` field anywhere, is not well formed.
pub fn closure(suites: &[Vec<PackageEntry>], pins: &[String]) -> Result<Closure, Error> {
    closure_from(suites, pins, &[])
}

/// [`closure`] with more roots, `groups`: each a label and the names of
/// its alternatives, every one of which is taken, as the closure takes a
/// relationship's (B29: the build dependencies of a source package,
/// from [`crate::build_roots`]). A group nothing satisfies is reported
/// in [`Closure::unresolved`] by its label.
///
/// # Errors
/// As [`closure`].
pub fn closure_from(
    suites: &[Vec<PackageEntry>],
    pins: &[String],
    groups: &[(String, Vec<String>)],
) -> Result<Closure, Error> {
    // Name -> (suite, architecture) -> the newest entry.
    let mut newest: BTreeMap<&str, BTreeMap<(usize, &str), usize>> = BTreeMap::new();
    // Virtual name -> the packages that provide it.
    let mut providers: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    let mut roots: BTreeSet<&str> = BTreeSet::new();
    for (suite, entries) in suites.iter().enumerate() {
        for (index, entry) in entries.iter().enumerate() {
            let slot = newest
                .entry(entry.package.as_str())
                .or_default()
                .entry((suite, entry.architecture.as_str()))
                .or_insert(index);
            if compare_versions(&entry.version, &entries[*slot].version) == Ordering::Greater {
                *slot = index;
            }
            for (_, group) in relation(entry, "Provides", &entry.relations.provides)? {
                for name in group {
                    providers.entry(name).or_default().insert(&entry.package);
                }
            }
            if entry.relations.essential || entry.relations.priority == "required" {
                roots.insert(&entry.package);
            }
        }
    }

    let mut closure = Closure::default();
    let mut queue: Vec<&str> = Vec::new();
    for pin in pins {
        if newest.contains_key(pin.as_str()) || providers.contains_key(pin) {
            queue.push(pin);
        } else {
            closure.missing_pins.push(pin.clone());
        }
    }
    queue.extend(roots);
    let mut unresolved: BTreeSet<String> = BTreeSet::new();
    for (label, names) in groups {
        let mut satisfied = false;
        for name in names {
            if let Some((&known, _)) = newest.get_key_value(name.as_str()) {
                satisfied = true;
                queue.push(known);
            }
            if let Some((known, _)) = providers.get_key_value(name) {
                satisfied = true;
                queue.push(known);
            }
        }
        if !satisfied {
            unresolved.insert(label.clone());
        }
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut selected: BTreeSet<(usize, usize)> = BTreeSet::new();
    while let Some(name) = queue.pop() {
        if !seen.insert(name) {
            continue;
        }
        if let Some(provided) = providers.get(name) {
            queue.extend(provided.iter().copied());
        }
        let Some(entries) = newest.get(name) else {
            continue;
        };
        for (&(suite, _), &index) in entries {
            selected.insert((suite, index));
            let entry = &suites[suite][index];
            let fields = [
                &entry.relations.pre_depends,
                &entry.relations.depends,
                &entry.relations.recommends,
            ];
            for (field, value) in FOLLOWED.into_iter().zip(fields) {
                for (text, group) in relation(entry, field, value)? {
                    let mut satisfied = false;
                    for alternative in group {
                        if let Some((&known, _)) = newest.get_key_value(alternative.as_str()) {
                            satisfied = true;
                            queue.push(known);
                        }
                        if let Some((known, _)) = providers.get_key_value(&alternative) {
                            satisfied = true;
                            queue.push(known);
                        }
                    }
                    if !satisfied {
                        unresolved.insert(format!("{}: {field} {text}", entry.package));
                    }
                }
            }
        }
    }
    closure.selected = selected.into_iter().collect();
    closure.unresolved = unresolved.into_iter().collect();
    Ok(closure)
}

/// The groups of a relationship field: for each comma-separated group,
/// its text and its alternatives' names, without version constraint,
/// architecture qualifier or restriction.
pub(crate) fn relation<'a>(
    entry: &PackageEntry,
    field: &'static str,
    value: &'a str,
) -> Result<Vec<(&'a str, Vec<String>)>, Error> {
    let malformed = || Error::Relation {
        package: entry.package.clone(),
        field,
        value: value.to_string(),
    };
    let mut groups = Vec::new();
    if value.trim().is_empty() {
        return Ok(groups);
    }
    for group in value.split(',') {
        let mut names = Vec::new();
        for alternative in group.split('|') {
            let alternative = alternative.trim();
            let end = alternative
                .find(|c: char| c.is_whitespace() || matches!(c, '(' | '[' | '<' | ':'))
                .unwrap_or(alternative.len());
            let name = &alternative[..end];
            let valid = name.len() >= 2
                && name.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'_')
                });
            if !valid {
                return Err(malformed());
            }
            names.push(name.to_string());
        }
        groups.push((group.trim(), names));
    }
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Relations;

    fn package(name: &str, version: &str, arch: &str, relations: Relations) -> PackageEntry {
        PackageEntry {
            package: name.to_string(),
            version: version.to_string(),
            architecture: arch.to_string(),
            filename: format!("pool/main/{name}_{version}_{arch}.deb"),
            sha256: "0".repeat(64),
            size: 1,
            relations,
            source: String::new(),
            built_using: String::new(),
        }
    }

    fn depends(depends: &str) -> Relations {
        Relations {
            depends: depends.to_string(),
            ..Relations::default()
        }
    }

    fn names(suites: &[Vec<PackageEntry>], closure: &Closure) -> Vec<String> {
        closure
            .selected
            .iter()
            .map(|&(suite, index)| {
                let entry = &suites[suite][index];
                format!(
                    "{suite}:{}={}:{}",
                    entry.package, entry.version, entry.architecture
                )
            })
            .collect()
    }

    #[test]
    fn the_closure_follows_every_alternative_and_provider() {
        let release = vec![
            package(
                "curl",
                "8.14-1",
                "amd64",
                Relations {
                    pre_depends: "libc6 (>= 2.34)".to_string(),
                    depends: "libcurl4t64 (= 8.14-1), zlib1g:any | zlib-ng".to_string(),
                    recommends: "ca-certificates, mail-transport-agent".to_string(),
                    ..Relations::default()
                },
            ),
            package("libc6", "2.41-12", "amd64", Relations::default()),
            package(
                "libcurl4t64",
                "8.14-1",
                "amd64",
                depends("libssl3t64, libgone"),
            ),
            package("libssl3t64", "3.5-1", "amd64", Relations::default()),
            package("zlib1g", "1.3-1", "amd64", Relations::default()),
            package("ca-certificates", "2025", "all", depends("openssl")),
            package("openssl", "3.5-1", "amd64", Relations::default()),
            package(
                "postfix",
                "3.9-1",
                "amd64",
                Relations {
                    provides: "mail-transport-agent".to_string(),
                    ..Relations::default()
                },
            ),
            package(
                "exim4",
                "4.98-1",
                "amd64",
                Relations {
                    provides: "mail-transport-agent".to_string(),
                    ..Relations::default()
                },
            ),
            package("unrelated", "1", "amd64", Relations::default()),
            package(
                "base-files",
                "13",
                "amd64",
                Relations {
                    essential: true,
                    ..Relations::default()
                },
            ),
        ];
        let security = vec![
            package("libc6", "2.41-12+deb13u1", "amd64", Relations::default()),
            package("libc6", "2.41-12", "amd64", Relations::default()),
        ];
        let suites = vec![release, security];
        let closure = closure(&suites, &["curl".to_string(), "nothing".to_string()]).unwrap();
        assert_eq!(
            names(&suites, &closure),
            [
                "0:curl=8.14-1:amd64",
                "0:libc6=2.41-12:amd64",
                "0:libcurl4t64=8.14-1:amd64",
                "0:libssl3t64=3.5-1:amd64",
                "0:zlib1g=1.3-1:amd64",
                "0:ca-certificates=2025:all",
                "0:openssl=3.5-1:amd64",
                "0:postfix=3.9-1:amd64",
                "0:exim4=4.98-1:amd64",
                "0:base-files=13:amd64",
                "1:libc6=2.41-12+deb13u1:amd64",
            ]
        );
        assert_eq!(closure.unresolved, ["libcurl4t64: Depends libgone"]);
        assert_eq!(closure.missing_pins, ["nothing"]);
    }

    /// B29: a build dependency group is a root like a pin, every
    /// alternative and provider taken, its closure followed; one nothing
    /// satisfies is reported by its label.
    #[test]
    fn root_groups_close_like_pins_and_report_by_label() {
        let suites = vec![vec![
            package("debhelper", "13", "all", depends("dh-strip")),
            package("dh-strip", "1", "all", Relations::default()),
            package(
                "mawk",
                "1",
                "amd64",
                Relations {
                    provides: "awk".to_string(),
                    ..Relations::default()
                },
            ),
            package("unrelated", "1", "amd64", Relations::default()),
        ]];
        let groups = vec![
            ("curl: debhelper".to_string(), vec!["debhelper".to_string()]),
            (
                "curl: awk | gawk".to_string(),
                vec!["awk".to_string(), "gawk".to_string()],
            ),
            (
                "curl: missing-dev".to_string(),
                vec!["missing-dev".to_string()],
            ),
        ];
        let closure = closure_from(&suites, &[], &groups).unwrap();
        assert_eq!(
            names(&suites, &closure),
            ["0:debhelper=13:all", "0:dh-strip=1:all", "0:mawk=1:amd64"]
        );
        assert_eq!(closure.unresolved, ["curl: missing-dev"]);
        assert_eq!(closure.missing_pins, Vec::<String>::new());
    }

    #[test]
    fn a_malformed_relationship_is_an_error() {
        let suites = vec![vec![package(
            "curl",
            "1",
            "amd64",
            depends("libc6, (>= 2)"),
        )]];
        let error = closure(&suites, &["curl".to_string()]).unwrap_err();
        assert!(error.to_string().contains("Depends"), "{error}");
    }
}
