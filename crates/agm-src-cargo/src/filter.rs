//! The filtered sparse index (A8; DESIGN §5.3, §7.2; protocol §7.1.1).
//!
//! Cargo picks the newest version that fits a requirement, so a served
//! index must list only what the site can install. [`filter_index`] keeps
//! the lines of a snapshot's raw index files whose `.crate` file is
//! present, then removes, until nothing changes, every version with a
//! dependency no kept version meets. The kept lines stay byte-identical
//! and in upstream order: only whole lines are dropped.
//!
//! The lines are held compactly ([`IndexFilter`], E13): crate names and
//! requirements are interned, dependencies are pairs of ids in one flat
//! list, and a raw file's bytes are needed only while it is parsed and
//! again when its kept lines are written. [`filter_index`] is the same
//! filter over files already in memory.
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

/// One dependency of a line, as ids into the interned names and
/// requirements.
#[derive(Clone, Copy)]
struct Dep {
    /// The lowercased crate name.
    name: u32,
    /// The parsed requirement.
    req: u32,
}

/// One line of an index file, as the filter and the closure check see it.
struct Line {
    /// The file it is in, an index into the input.
    file: u32,
    /// Its bytes in that file, the newline included.
    start: usize,
    end: usize,
    /// The version, when the line parsed.
    version: Option<<Cargo as Ecosystem>::Version>,
    /// The `.crate` file's hash, when the line parsed.
    checksum: Option<Hash>,
    /// The range of its dependencies in [`Parsed::deps`].
    deps_start: u32,
    deps_count: u32,
    /// Whether every part of the line parsed.
    readable: bool,
    /// Whether the line is (still) listed.
    kept: bool,
}

/// Interned lowercased crate names, and the indexes of their lines.
#[derive(Default)]
struct CrateNames {
    ids: BTreeMap<String, u32>,
    text: Vec<String>,
    lines: Vec<Vec<u32>>,
}

impl CrateNames {
    /// The id of `name` lowercased, interning it when new.
    fn intern(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.ids.get(name) {
            return id;
        }
        let lower = name.to_lowercase();
        if let Some(&id) = self.ids.get(&lower) {
            return id;
        }
        let id = u32_id(self.text.len());
        self.ids.insert(lower.clone(), id);
        self.text.push(lower);
        self.lines.push(Vec::new());
        id
    }
}

/// Interned requirements: each requirement's parsed form and its text as
/// the index spells it.
#[derive(Default)]
struct Reqs {
    ids: BTreeMap<String, u32>,
    values: Vec<<Cargo as Ecosystem>::Req>,
    text: Vec<String>,
}

impl Reqs {
    /// The id of `text`, parsed; `None` when it is not a requirement.
    fn intern(&mut self, text: &str) -> Option<u32> {
        if let Some(&id) = self.ids.get(text) {
            return Some(id);
        }
        let req = Cargo::parse_req(text)?;
        let id = u32_id(self.values.len());
        self.ids.insert(text.to_string(), id);
        self.values.push(req);
        self.text.push(text.to_string());
        Some(id)
    }
}

/// The lines of the input files, and the tables their ids point into.
#[derive(Default)]
struct Parsed {
    names: CrateNames,
    reqs: Reqs,
    lines: Vec<Line>,
    deps: Vec<Dep>,
    /// `name version` for reports, one per line, when asked for.
    labels: Vec<String>,
    /// For each file in input order, its range of lines in `lines`.
    file_lines: Vec<(usize, usize)>,
}

impl Parsed {
    /// Read the lines of `bytes`, as file `file`; blank lines are skipped.
    /// `labels` fills [`Self::labels`] with the report label of each line.
    fn add_bytes(&mut self, file: usize, bytes: &[u8], labels: bool) {
        let first = self.lines.len();
        let mut start = 0;
        for raw in bytes.split_inclusive(|byte| *byte == b'\n') {
            let end = start + raw.len();
            self.add_line(file, start, end, raw, labels);
            start = end;
        }
        let last = self.lines.len();
        self.file_lines.push((first, last));
    }

    /// Read one raw line into `self`, with its crate name; `false` for a
    /// blank line, which is not added. A line that does not parse is not
    /// `readable`.
    fn add_line(
        &mut self,
        file: usize,
        start: usize,
        end: usize,
        raw: &[u8],
        labels: bool,
    ) -> bool {
        let mut line = Line {
            file: u32_id(file),
            start,
            end,
            version: None,
            checksum: None,
            deps_start: u32_id(self.deps.len()),
            deps_count: 0,
            readable: false,
            kept: false,
        };
        let mut label = String::new();
        let mut name = String::new();
        if let Ok(text) = std::str::from_utf8(raw) {
            if text.trim().is_empty() {
                return false;
            }
            if let Ok(mut entries) = parse_index_file(text)
                && entries.len() == 1
            {
                let crate::CrateEntry {
                    name: entry_name,
                    version,
                    checksum,
                    deps,
                    yanked: _,
                } = entries.remove(0);
                if labels {
                    label = format!("{entry_name} {version}");
                }
                line.version = Cargo::parse_version(&version);
                line.checksum = Hash::from_hex(&checksum).ok();
                let mut readable = line.version.is_some() && line.checksum.is_some();
                for dep in &deps {
                    if dep.kind.as_deref() == Some("dev") || dep.optional {
                        continue;
                    }
                    let dep_name = dep.package.as_deref().unwrap_or(&dep.name);
                    let Some(req) = self.reqs.intern(&dep.req) else {
                        readable = false;
                        continue;
                    };
                    let name_id = self.names.intern(dep_name);
                    self.deps.push(Dep { name: name_id, req });
                    line.deps_count += 1;
                }
                line.readable = readable;
                name = entry_name;
            }
        }
        let name_id = self.names.intern(&name);
        let line_index = u32_id(self.lines.len());
        self.names.lines[name_id as usize].push(line_index);
        self.lines.push(line);
        if labels {
            self.labels.push(label);
        }
        true
    }

    /// Settle which lines are kept: those whose `.crate` file is in
    /// `present` and whose dependencies the kept versions meet, repeated
    /// until nothing changes (protocol §7.1.1).
    fn settle(&mut self, present: &BTreeSet<Hash>) {
        for line in &mut self.lines {
            line.kept = line.readable && line.checksum.is_some_and(|hash| present.contains(&hash));
        }
        // Remove what no kept version can satisfy, until nothing changes.
        loop {
            let mut changed = false;
            for index in 0..self.lines.len() {
                if self.lines[index].kept && !self.line_met(index) {
                    self.lines[index].kept = false;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// Whether every dependency of line `index` is met by a kept line.
    fn line_met(&self, index: usize) -> bool {
        let line = &self.lines[index];
        let start = line.deps_start as usize;
        let end = start + line.deps_count as usize;
        self.deps[start..end]
            .iter()
            .all(|dep| self.met(dep.name, dep.req))
    }

    /// Whether a kept line of crate `name` has a version `req` matches.
    fn met(&self, name: u32, req: u32) -> bool {
        self.names.lines[name as usize].iter().any(|&candidate| {
            let line = &self.lines[candidate as usize];
            line.kept
                && line.version.as_ref().is_some_and(|version| {
                    Cargo::req_matches(&self.reqs.values[req as usize], version)
                })
        })
    }
}

/// `len` as a compact id; the inputs of a sparse index never approach it.
fn u32_id(len: usize) -> u32 {
    u32::try_from(len).expect("fewer than 4 billion entries")
}

/// The compact state of [`filter_index`], for a caller that does not hold
/// every raw file in memory (E13): give each file's bytes once to
/// [`Self::add_file`], settle the kept lines with [`Self::settle`], then
/// give each file's bytes again to [`Self::kept_lines`] to write its kept
/// lines. Only the interned names and requirements and one [`Line`] per
/// input line stay in memory between the two passes.
#[derive(Default)]
pub struct IndexFilter {
    parsed: Parsed,
}

impl IndexFilter {
    /// An empty filter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one raw index file; files are numbered in call order.
    pub fn add_file(&mut self, bytes: &[u8]) {
        let file = self.parsed.file_lines.len();
        self.parsed.add_bytes(file, bytes, false);
    }

    /// Settle which lines are kept: those whose `.crate` file is in
    /// `present` and whose dependencies the kept versions meet, repeated
    /// until nothing changes (protocol §7.1.1).
    pub fn settle(&mut self, present: &BTreeSet<Hash>) {
        self.parsed.settle(present);
    }

    /// Append the kept lines of file `index` (in the order of
    /// [`Self::add_file`]) to `out`; `raw` must be that file's bytes.
    /// Returns whether any line was kept.
    ///
    /// # Panics
    /// When `index` is not a file added to this filter, or `raw` is
    /// shorter than a kept line's end offset.
    #[must_use]
    pub fn kept_lines(&self, index: usize, raw: &[u8], out: &mut Vec<u8>) -> bool {
        let (first, last) = self.parsed.file_lines[index];
        let mut kept = false;
        for line in &self.parsed.lines[first..last] {
            if line.kept {
                out.extend_from_slice(&raw[line.start..line.end]);
                kept = true;
            }
        }
        kept
    }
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
    let mut filter = IndexFilter::new();
    for file in files {
        filter.add_file(&file.bytes);
    }
    filter.settle(present);
    let mut kept = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let mut bytes = Vec::new();
        if filter.kept_lines(index, &file.bytes, &mut bytes) {
            kept.push(IndexFile {
                path: file.path.clone(),
                bytes,
            });
        }
    }
    kept
}

/// What breaks the closure rule in a served index (DESIGN §7.1, A10): a
/// line that does not parse, a listed version whose `.crate` file
/// `present` does not hold, and a dependency of a listed version that no
/// listed version meets, with the same rules as [`filter_index`]. Each
/// problem names the file, or the version and the dependency; the list is
/// empty for an index [`filter_index`] made.
#[must_use]
pub fn closure_problems(files: &[IndexFile], present: &dyn Fn(&Hash) -> bool) -> Vec<String> {
    let mut parsed = Parsed::default();
    for (file, index) in files.iter().enumerate() {
        parsed.add_bytes(file, &index.bytes, true);
    }
    for line in &mut parsed.lines {
        line.kept = line.readable;
    }
    let mut problems = Vec::new();
    for (index, line) in parsed.lines.iter().enumerate() {
        let label = &parsed.labels[index];
        if !line.readable {
            problems.push(format!(
                "{}: a line that does not parse (bytes {}..{})",
                files[line.file as usize].path, line.start, line.end
            ));
            continue;
        }
        if !line.checksum.is_some_and(|hash| present(&hash)) {
            problems.push(format!(
                "{label} is listed but its .crate file is not on the site"
            ));
        }
        let start = line.deps_start as usize;
        let end = start + line.deps_count as usize;
        for dep in &parsed.deps[start..end] {
            if !parsed.met(dep.name, dep.req) {
                let name = &parsed.names.text[dep.name as usize];
                let text = &parsed.reqs.text[dep.req as usize];
                problems.push(format!(
                    "{label} needs {name} {text}, which no listed version meets"
                ));
            }
        }
    }
    problems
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

    /// The streaming filter, fed one file at a time and given each file's
    /// bytes again to write its kept lines, gives what [`filter_index`]
    /// gives: the same files, in the same order, byte for byte.
    fn assert_streaming_matches(files: &[IndexFile], present: &BTreeSet<Hash>) -> Vec<IndexFile> {
        let expected = filter_index(files, present);
        let mut filter = IndexFilter::new();
        for file in files {
            filter.add_file(&file.bytes);
        }
        filter.settle(present);
        let mut got = Vec::new();
        for (index, file) in files.iter().enumerate() {
            let mut bytes = Vec::new();
            if filter.kept_lines(index, &file.bytes, &mut bytes) {
                got.push(IndexFile {
                    path: file.path.clone(),
                    bytes,
                });
            }
        }
        assert_eq!(got, expected);
        got
    }

    #[test]
    fn the_streaming_filter_matches_filter_index_with_holes_and_cut_dependencies() {
        // A closure of four crates with holes that cut versions, a dev and
        // an optional dependency, an unreadable line, blank lines, a file
        // whose every line is cut, and an empty file.
        let a = [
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
                &[("b", "^2", "normal"), ("c", "^1", "build")],
            ),
            line(
                "a",
                "1.2.0",
                crate_hash("a", "1.2.0"),
                &[("d", "^1", "dev")],
            ),
        ];
        let b = [
            line("b", "1.0.0", crate_hash("b", "1.0.0"), &[]),
            line("b", "2.0.0", crate_hash("b", "2.0.0"), &[]),
        ];
        let c = [line("c", "1.0.0", crate_hash("c", "1.0.0"), &[])];
        let d = [line("d", "1.0.0", crate_hash("d", "1.0.0"), &[])];
        let mut a_bytes = a.concat().into_bytes();
        a_bytes.extend_from_slice(b"\n");
        a_bytes.extend_from_slice(b"{not json\n");
        let files = [
            IndexFile {
                path: "index.crates.io/1/a".to_string(),
                bytes: a_bytes,
            },
            file("index.crates.io/1/b", &b),
            file("index.crates.io/1/c", &c),
            file("index.crates.io/1/d", &d),
            file("index.crates.io/1/e", &[]),
        ];
        let all: BTreeSet<Hash> = [
            crate_hash("a", "1.0.0"),
            crate_hash("a", "1.1.0"),
            crate_hash("a", "1.2.0"),
            crate_hash("b", "1.0.0"),
            crate_hash("b", "2.0.0"),
            crate_hash("c", "1.0.0"),
            crate_hash("d", "1.0.0"),
        ]
        .into();
        // The unreadable line is dropped and the empty file is left out.
        let filtered = assert_streaming_matches(&files, &all);
        let paths: Vec<&str> = filtered.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "index.crates.io/1/a",
                "index.crates.io/1/b",
                "index.crates.io/1/c",
                "index.crates.io/1/d",
            ]
        );
        let a_text = std::str::from_utf8(&filtered[0].bytes).unwrap();
        assert!(a_text.contains("\"vers\":\"1.0.0\""));
        assert!(a_text.contains("\"vers\":\"1.1.0\""));
        assert!(a_text.contains("\"vers\":\"1.2.0\""));
        assert!(!a_text.contains("not json"));
        // b 2.0.0 is a hole: a 1.1.0 (needs b ^2 and c) goes; c stays and
        // a 1.0.0 stays; a 1.2.0 stays (dev dependency does not count).
        let mut holed = all.clone();
        holed.remove(&crate_hash("b", "2.0.0"));
        let filtered = assert_streaming_matches(&files, &holed);
        let a_text = std::str::from_utf8(&filtered[0].bytes).unwrap();
        assert!(a_text.contains("\"vers\":\"1.0.0\""));
        assert!(!a_text.contains("\"vers\":\"1.1.0\""));
        assert!(a_text.contains("\"vers\":\"1.2.0\""));
        // c is a hole too: a 1.1.0 was already gone, so only c goes; a
        // 1.0.0 and a 1.2.0 remain.
        holed.remove(&crate_hash("c", "1.0.0"));
        let filtered = assert_streaming_matches(&files, &holed);
        let paths: Vec<&str> = filtered.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "index.crates.io/1/a",
                "index.crates.io/1/b",
                "index.crates.io/1/d",
            ]
        );
        // b 1.0.0 is a hole too: a 1.0.0 goes with it, and the empty file
        // e is never served.
        holed.remove(&crate_hash("b", "1.0.0"));
        let filtered = assert_streaming_matches(&files, &holed);
        let paths: Vec<&str> = filtered.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["index.crates.io/1/a", "index.crates.io/1/d"]);
    }

    /// Blank and unparsable lines are dropped, empty files are left out,
    /// and a crate's lines all stay in their crate's name map even when
    /// the name repeats in one file. Expected bytes are written out, not
    /// compared with another call of the same filter.
    #[test]
    fn the_streaming_filter_handles_blank_unreadable_empty_and_repeated_names() {
        let first = line("a", "1.0.0", crate_hash("a", "1.0.0"), &[]);
        let second = line("a", "2.0.0", crate_hash("a", "2.0.0"), &[]);
        let mut bytes = b"\n   \n".to_vec();
        bytes.extend_from_slice(first.as_bytes());
        bytes.extend_from_slice(b"\xff\xfe\n");
        bytes.extend_from_slice(second.as_bytes());
        let files = [
            IndexFile {
                path: "index.crates.io/1/a".to_string(),
                bytes,
            },
            IndexFile {
                path: "index.crates.io/1/empty".to_string(),
                bytes: Vec::new(),
            },
        ];
        let present: BTreeSet<Hash> = [crate_hash("a", "1.0.0"), crate_hash("a", "2.0.0")].into();
        let expected = vec![IndexFile {
            path: "index.crates.io/1/a".to_string(),
            bytes: format!("{first}{second}").into_bytes(),
        }];
        assert_eq!(filter_index(&files, &present), expected);
        let mut filter = IndexFilter::new();
        for file in &files {
            filter.add_file(&file.bytes);
        }
        filter.settle(&present);
        let mut got = Vec::new();
        for (index, file) in files.iter().enumerate() {
            let mut kept = Vec::new();
            if filter.kept_lines(index, &file.bytes, &mut kept) {
                got.push(IndexFile {
                    path: file.path.clone(),
                    bytes: kept,
                });
            }
        }
        assert_eq!(got, expected);
    }

    /// The streaming filter on the real upstream fixtures: every kept line
    /// is one upstream wrote, in upstream order.
    #[test]
    fn the_streaming_filter_matches_filter_index_on_the_real_fixtures() {
        let mut files = Vec::new();
        let mut present = BTreeSet::new();
        for (file, name) in [
            ("serde.json", "serde"),
            ("tokio.json", "tokio"),
            ("syn.json", "syn"),
            ("cc.json", "cc"),
            ("openssl.json", "openssl"),
        ] {
            let path = format!(
                "{}/../../tests/fixtures/cargo/{file}",
                env!("CARGO_MANIFEST_DIR")
            );
            let bytes = std::fs::read(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
            let entries = parse_index_file(std::str::from_utf8(&bytes).unwrap()).unwrap();
            for entry in entries {
                if !entry.yanked {
                    present.insert(Hash::from_hex(&entry.checksum).unwrap());
                }
            }
            files.push(IndexFile {
                path: format!("index.crates.io/{}", crate::index_path(name).unwrap()),
                bytes,
            });
        }
        let filtered = assert_streaming_matches(&files, &present);
        assert_ne!(filtered, Vec::new());
        // Without the crates the fixtures depend on, the closure cuts the
        // rest; the streaming filter still matches.
        present.clear();
        assert_eq!(assert_streaming_matches(&files, &present), Vec::new());
        assert!(files.iter().all(|file| !file.bytes.is_empty()));
        assert!(filtered.len() <= files.len());
    }
}
