//! The filtered sparse index (A8; DESIGN §5.3, §7.2; protocol §7.1.1).
//!
//! Cargo picks the newest version that fits a requirement, so a served
//! index must list only what the site can install. [`filter_index`] keeps
//! the lines of a snapshot's raw index files whose `.crate` file is
//! present, then removes, until nothing changes, every version with a
//! dependency no kept version meets. The kept lines stay byte-identical
//! and in upstream order: only whole lines are dropped.
//!
//! The dependencies that count are those Cargo always resolves for a
//! registry crate: normal and build ones that are not optional, on every
//! target (DESIGN §7.1). An optional one counts only when a feature turns
//! it on, and the features are unknown here, so a missing one does not
//! remove a version: a lockfile carries only the optional dependencies its
//! project enables (DESIGN §7.3). Development dependencies of a registry
//! crate are never resolved, so they never remove a version either. A yanked version that is kept (a lockfile pinned it)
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

/// One line of an index file, as the filter and the closure check see it.
struct Line {
    /// The file it is in, an index into the input.
    file: usize,
    /// Its bytes in that file, the newline included.
    start: usize,
    end: usize,
    /// `name version`, for reports; empty when the line does not parse.
    label: String,
    /// The version, when the line parsed.
    version: Option<<Cargo as Ecosystem>::Version>,
    /// The `.crate` file's hash, when the line parsed.
    checksum: Option<Hash>,
    /// The crates it depends on, lowercased, with their requirements and
    /// the requirements as the index spells them.
    deps: Vec<(String, <Cargo as Ecosystem>::Req, String)>,
    /// Whether every part of the line parsed.
    readable: bool,
    /// Whether the line is (still) listed.
    kept: bool,
}

/// The lines of `files`, and for each lowercased crate name the indexes
/// of its lines. Blank lines are skipped.
fn read_lines(files: &[IndexFile]) -> (Vec<Line>, BTreeMap<String, Vec<usize>>) {
    let mut lines = Vec::new();
    let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (file, index) in files.iter().enumerate() {
        let mut start = 0;
        for raw in index.bytes.split_inclusive(|byte| *byte == b'\n') {
            let end = start + raw.len();
            if let Some((name, line)) = read_line(file, start, end, raw) {
                by_name
                    .entry(name.to_lowercase())
                    .or_default()
                    .push(lines.len());
                lines.push(line);
            }
            start = end;
        }
    }
    (lines, by_name)
}

/// Whether a kept line of `by_name[name]` has a version `req` matches.
fn met(
    lines: &[Line],
    by_name: &BTreeMap<String, Vec<usize>>,
    name: &str,
    req: &<Cargo as Ecosystem>::Req,
) -> bool {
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
    let (mut lines, by_name) = read_lines(files);
    for line in &mut lines {
        line.kept = line.readable && line.checksum.is_some_and(|hash| present.contains(&hash));
    }
    // Remove what no kept version can satisfy, until nothing changes.
    loop {
        let mut changed = false;
        for index in 0..lines.len() {
            if lines[index].kept
                && !lines[index]
                    .deps
                    .iter()
                    .all(|(name, req, _)| met(&lines, &by_name, name, req))
            {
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

/// What breaks the closure rule in a served index (DESIGN §7.1, A10): a
/// line that does not parse, a listed version whose `.crate` file
/// `present` does not hold, and a dependency of a listed version that no
/// listed version meets, with the same rules as [`filter_index`]. Each
/// problem names the file, or the version and the dependency; the list is
/// empty for an index [`filter_index`] made.
#[must_use]
pub fn closure_problems(files: &[IndexFile], present: &dyn Fn(&Hash) -> bool) -> Vec<String> {
    let (mut lines, by_name) = read_lines(files);
    for line in &mut lines {
        line.kept = line.readable;
    }
    let mut problems = Vec::new();
    for line in &lines {
        if !line.readable {
            problems.push(format!(
                "{}: a line that does not parse (bytes {}..{})",
                files[line.file].path, line.start, line.end
            ));
            continue;
        }
        if !line.checksum.is_some_and(|hash| present(&hash)) {
            problems.push(format!(
                "{} is listed but its .crate file is not on the site",
                line.label
            ));
        }
        for (name, req, text) in &line.deps {
            if !met(&lines, &by_name, name, req) {
                problems.push(format!(
                    "{} needs {name} {text}, which no listed version meets",
                    line.label
                ));
            }
        }
    }
    problems
}

/// Read one raw line into a [`Line`], with its crate name; `None` for a
/// blank line. A line that does not parse is not `readable`.
fn read_line(file: usize, start: usize, end: usize, raw: &[u8]) -> Option<(String, Line)> {
    let mut line = Line {
        file,
        start,
        end,
        label: String::new(),
        version: None,
        checksum: None,
        deps: Vec::new(),
        readable: false,
        kept: false,
    };
    let Ok(text) = std::str::from_utf8(raw) else {
        return Some((String::new(), line));
    };
    if text.trim().is_empty() {
        return None;
    }
    let entry = match parse_index_file(text) {
        Ok(mut entries) if entries.len() == 1 => entries.remove(0),
        _ => return Some((String::new(), line)),
    };
    line.label = format!("{} {}", entry.name, entry.version);
    line.version = Cargo::parse_version(&entry.version);
    line.checksum = Hash::from_hex(&entry.checksum).ok();
    let mut readable = line.version.is_some() && line.checksum.is_some();
    for dep in &entry.deps {
        if dep.kind.as_deref() == Some("dev") || dep.optional {
            continue;
        }
        let name = dep.package.as_deref().unwrap_or(&dep.name).to_lowercase();
        match Cargo::parse_req(&dep.req) {
            Some(req) => line.deps.push((name, req, dep.req.clone())),
            None => readable = false,
        }
    }
    line.readable = readable;
    Some((entry.name, line))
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
    fn dev_and_optional_dependencies_and_renames_follow_cargo() {
        // c needs d only for its tests, and h needs z only with a feature:
        // a missing d or z removes neither. e depends on f under the alias
        // g (`package = "f"`), for Windows only.
        let c = line(
            "c",
            "1.0.0",
            crate_hash("c", "1.0.0"),
            &[("d", "^1", "dev")],
        );
        let e = format!(
            r#"{{"name":"e","vers":"1.0.0","deps":[{{"name":"g","req":"^1","features":[],"optional":false,"default_features":true,"target":"cfg(windows)","kind":"normal","package":"f"}}],"cksum":"{}","features":{{}},"yanked":false}}"#,
            crate_hash("e", "1.0.0").to_hex()
        ) + "\n";
        let f = line("f", "1.0.0", crate_hash("f", "1.0.0"), &[]);
        let h = format!(
            r#"{{"name":"h","vers":"1.0.0","deps":[{{"name":"z","req":"^1","features":[],"optional":true,"default_features":true,"target":null,"kind":"normal"}}],"cksum":"{}","features":{{"z":["dep:z"]}},"yanked":false}}"#,
            crate_hash("h", "1.0.0").to_hex()
        ) + "\n";
        let files = [
            file("index.crates.io/1/c", &[c]),
            file("index.crates.io/1/e", &[e]),
            file("index.crates.io/1/f", &[f]),
            file("index.crates.io/1/h", &[h]),
        ];
        let present: BTreeSet<Hash> = [
            crate_hash("c", "1.0.0"),
            crate_hash("e", "1.0.0"),
            crate_hash("f", "1.0.0"),
            crate_hash("h", "1.0.0"),
        ]
        .into();
        assert_eq!(filter_index(&files, &present), files);
        assert_eq!(
            closure_problems(&files, &|hash: &Hash| present.contains(hash)),
            Vec::<String>::new()
        );
        // Without f, e goes: a dependency on another target still counts
        // (DESIGN §7.1).
        let without_f: BTreeSet<Hash> = [
            crate_hash("c", "1.0.0"),
            crate_hash("e", "1.0.0"),
            crate_hash("h", "1.0.0"),
        ]
        .into();
        let filtered = filter_index(&files, &without_f);
        assert_eq!(filtered, vec![files[0].clone(), files[3].clone()]);
    }

    #[test]
    fn the_closure_check_names_what_breaks_the_rule() {
        let b1 = line("b", "1.0.0", crate_hash("b", "1.0.0"), &[]);
        let a = line(
            "a",
            "1.1.0",
            crate_hash("a", "1.1.0"),
            &[("b", "^2", "normal")],
        );
        let bad = (b1.len(), b1.len() + "{not json\n".len());
        let files = [
            file("index.crates.io/1/a", &[a]),
            file("index.crates.io/1/b", &[b1, "{not json\n".to_string()]),
        ];
        let present = |hash: &Hash| *hash != crate_hash("b", "1.0.0");
        assert_eq!(
            closure_problems(&files, &present),
            [
                "a 1.1.0 needs b ^2, which no listed version meets",
                "b 1.0.0 is listed but its .crate file is not on the site",
                format!(
                    "index.crates.io/1/b: a line that does not parse (bytes {}..{})",
                    bad.0, bad.1
                )
                .as_str(),
            ]
        );
        // What the filter makes passes.
        let all: BTreeSet<Hash> = [crate_hash("a", "1.1.0"), crate_hash("b", "1.0.0")].into();
        let filtered = filter_index(&files, &all);
        assert_eq!(
            closure_problems(&filtered, &|hash: &Hash| all.contains(hash)),
            Vec::<String>::new()
        );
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
