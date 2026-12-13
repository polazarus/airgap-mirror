//! The filtered sparse index (A8; DESIGN §5.3, §7.2; protocol §7.1.1).
//!
//! Cargo picks the newest version that fits a requirement, so a served
//! index must list only what the site can install. [`filter_index`] keeps
//! the lines of a snapshot's raw index files whose `.crate` file is
//! present, then removes, until nothing changes, every version with a
//! dependency no kept version meets. The kept lines stay byte-identical
//! and in upstream order: only whole lines are dropped.
//!
//! The dependencies that count are those Cargo resolves for a registry
//! crate: normal and build ones, optional ones included (the enabled
//! features are unknown, as in DESIGN §7.3), on every target. Development
//! dependencies of a registry crate are never resolved, so they never
//! remove a version. A yanked version that is kept (a lockfile pinned it)
//! meets a requirement, as it does for a lockfile that names it.
//!
//! A line this module cannot read (not UTF-8, not one index entry, a
//! version or a requirement that does not parse) is dropped: what is not
//! understood cannot be shown to be installable.

use std::collections::{BTreeMap, BTreeSet};

use agm_core::store::Hash;
use agm_plan::{Cargo, Ecosystem};

use crate::parse_index_file;

/// One index file of a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexFile {
    /// Its path in the snapshot, e.g. `index.crates.io/3/s/syn`.
    pub path: String,
    /// Its content.
    pub bytes: Vec<u8>,
}

/// One line of an index file, as the filter sees it.
struct Line {
    /// The file it is in, an index into the input.
    file: usize,
    /// Its bytes in that file, the newline included.
    start: usize,
    end: usize,
    /// The version, when the line parsed.
    version: Option<<Cargo as Ecosystem>::Version>,
    /// The crates it depends on, lowercased, with their requirements.
    deps: Vec<(String, <Cargo as Ecosystem>::Req)>,
    /// Whether the line is still listed.
    kept: bool,
}

/// Filter `files` to the versions whose `.crate` file is in `present`
/// and whose dependencies the kept versions meet, repeated until nothing
/// changes (protocol §7.1.1).
///
/// `present` holds the hashes of the `.crate` files the site has: the
/// snapshot's leaves that are in the store and not in the missing set. A
/// version is matched to its file by the index's `cksum`, so the download
/// host does not matter.
///
/// The result holds, in input order, each file that keeps at least one
/// line, with its kept lines; a file that keeps none is left out, so
/// Cargo finds no such crate rather than a crate without versions.
#[must_use]
pub fn filter_index(files: &[IndexFile], present: &BTreeSet<Hash>) -> Vec<IndexFile> {
    let mut lines = Vec::new();
    let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (file, index) in files.iter().enumerate() {
        let mut start = 0;
        for raw in index.bytes.split_inclusive(|byte| *byte == b'\n') {
            let end = start + raw.len();
            if let Some((name, line)) = read_line(file, start, end, raw, present) {
                by_name
                    .entry(name.to_lowercase())
                    .or_default()
                    .push(lines.len());
                lines.push(line);
            }
            start = end;
        }
    }
    // Remove what no kept version can satisfy, until nothing changes.
    loop {
        let mut changed = false;
        for index in 0..lines.len() {
            if !lines[index].kept {
                continue;
            }
            let met = lines[index].deps.iter().all(|(name, req)| {
                by_name.get(name).is_some_and(|candidates| {
                    candidates.iter().any(|&candidate| {
                        let candidate = &lines[candidate];
                        candidate.kept
                            && candidate
                                .version
                                .as_ref()
                                .is_some_and(|version| Cargo::req_matches(req, version))
                    })
                })
            });
            if !met {
                lines[index].kept = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut kept: Vec<Vec<u8>> = vec![Vec::new(); files.len()];
    for line in lines.iter().filter(|line| line.kept) {
        kept[line.file].extend_from_slice(&files[line.file].bytes[line.start..line.end]);
    }
    files
        .iter()
        .zip(kept)
        .filter(|(_, bytes)| !bytes.is_empty())
        .map(|(file, bytes)| IndexFile {
            path: file.path.clone(),
            bytes,
        })
        .collect()
}

/// Read one raw line: its crate name and the [`Line`] the filter keeps,
/// or `None` for a blank line. A line that does not parse is returned
/// unkept, so it is dropped.
fn read_line(
    file: usize,
    start: usize,
    end: usize,
    raw: &[u8],
    present: &BTreeSet<Hash>,
) -> Option<(String, Line)> {
    let text = std::str::from_utf8(raw).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    let unread = Line {
        file,
        start,
        end,
        version: None,
        deps: Vec::new(),
        kept: false,
    };
    let Ok(mut entries) = parse_index_file(text) else {
        return Some((String::new(), unread));
    };
    if entries.len() != 1 {
        return Some((String::new(), unread));
    }
    let entry = entries.remove(0);
    let version = Cargo::parse_version(&entry.version);
    let mut deps = Vec::with_capacity(entry.deps.len());
    let mut readable = version.is_some();
    for dep in &entry.deps {
        if dep.kind.as_deref() == Some("dev") {
            continue;
        }
        let name = dep.package.as_deref().unwrap_or(&dep.name).to_lowercase();
        match Cargo::parse_req(&dep.req) {
            Some(req) => deps.push((name, req)),
            None => readable = false,
        }
    }
    let present = Hash::from_hex(&entry.checksum).is_ok_and(|hash| present.contains(&hash));
    Some((
        entry.name,
        Line {
            file,
            start,
            end,
            version,
            deps,
            kept: readable && present,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sparse-index line, with `deps` as `(name, req, kind)`.
    fn line(name: &str, version: &str, cksum: Hash, deps: &[(&str, &str, &str)]) -> String {
        let deps: Vec<String> = deps
            .iter()
            .map(|(dep, req, kind)| {
                format!(
                    r#"{{"name":"{dep}","req":"{req}","features":[],"optional":false,"default_features":true,"target":null,"kind":"{kind}"}}"#
                )
            })
            .collect();
        format!(
            r#"{{"name":"{name}","vers":"{version}","deps":[{}],"cksum":"{}","features":{{}},"yanked":false}}"#,
            deps.join(","),
            cksum.to_hex()
        ) + "\n"
    }

    fn file(path: &str, lines: &[String]) -> IndexFile {
        IndexFile {
            path: path.to_string(),
            bytes: lines.concat().into_bytes(),
        }
    }

    fn crate_hash(name: &str, version: &str) -> Hash {
        Hash::of(format!("{name}-{version}.crate").as_bytes())
    }

    #[test]
    fn a_missing_crate_drops_its_line_and_then_the_versions_that_need_it() {
        let lines_b = [
            line("b", "1.0.0", crate_hash("b", "1.0.0"), &[]),
            line("b", "2.0.0", crate_hash("b", "2.0.0"), &[]),
        ];
        let lines_a = [
            line(
                "a",
                "1.0.0",
                crate_hash("a", "1.0.0"),
                &[("b", "^1", "normal")],
            ),
            line(
                "a",
                "1.1.0",
                crate_hash("a", "1.1.0"),
                &[("b", "^2", "normal")],
            ),
        ];
        let files = [
            file("index.crates.io/1/a", &lines_a),
            file("index.crates.io/1/b", &lines_b),
        ];
        // Everything present: nothing changes, byte for byte.
        let all: BTreeSet<Hash> = [
            crate_hash("a", "1.0.0"),
            crate_hash("a", "1.1.0"),
            crate_hash("b", "1.0.0"),
            crate_hash("b", "2.0.0"),
        ]
        .into();
        assert_eq!(filter_index(&files, &all), files);
        // b 2.0.0 is a hole: its line goes, and so does a 1.1.0, which
        // needs it; a 1.0.0 stays, its line unchanged.
        let mut holed = all.clone();
        holed.remove(&crate_hash("b", "2.0.0"));
        let filtered = filter_index(&files, &holed);
        assert_eq!(
            filtered,
            vec![
                file("index.crates.io/1/a", &lines_a[..1]),
                file("index.crates.io/1/b", &lines_b[..1]),
            ]
        );
        // And when b 1.0.0 is a hole too, nothing of b is left, so a goes,
        // and no file is served at all.
        holed.remove(&crate_hash("b", "1.0.0"));
        assert_eq!(filter_index(&files, &holed), Vec::new());
    }

    #[test]
    fn dev_dependencies_and_renames_follow_cargo() {
        // c needs d only for its tests: a missing d does not remove it.
        // e depends on f under the alias g (`package = "f"`).
        let c = line(
            "c",
            "1.0.0",
            crate_hash("c", "1.0.0"),
            &[("d", "^1", "dev")],
        );
        let e = format!(
            r#"{{"name":"e","vers":"1.0.0","deps":[{{"name":"g","req":"^1","features":[],"optional":true,"default_features":true,"target":"cfg(windows)","kind":"normal","package":"f"}}],"cksum":"{}","features":{{}},"yanked":false}}"#,
            crate_hash("e", "1.0.0").to_hex()
        ) + "\n";
        let f = line("f", "1.0.0", crate_hash("f", "1.0.0"), &[]);
        let files = [
            file("index.crates.io/1/c", &[c]),
            file("index.crates.io/1/e", &[e]),
            file("index.crates.io/1/f", &[f]),
        ];
        let present: BTreeSet<Hash> = [
            crate_hash("c", "1.0.0"),
            crate_hash("e", "1.0.0"),
            crate_hash("f", "1.0.0"),
        ]
        .into();
        assert_eq!(filter_index(&files, &present), files);
        // Without f, e goes: an optional dependency on another target
        // still counts (DESIGN §7.3).
        let without_f: BTreeSet<Hash> = [crate_hash("c", "1.0.0"), crate_hash("e", "1.0.0")].into();
        let filtered = filter_index(&files, &without_f);
        assert_eq!(filtered, vec![files[0].clone()]);
    }

    #[test]
    fn an_unreadable_line_is_dropped_and_the_rest_kept() {
        let good = line("h", "1.0.0", crate_hash("h", "1.0.0"), &[]);
        let files = [file(
            "index.crates.io/1/h",
            &[good.clone(), "{not json\n".to_string()],
        )];
        let present: BTreeSet<Hash> = [crate_hash("h", "1.0.0")].into();
        assert_eq!(
            filter_index(&files, &present),
            vec![file("index.crates.io/1/h", &[good])]
        );
    }
}
