//! Overlay trees (protocol §2, §7.3; A8).
//!
//! A repository whose source declares filtered paths (protocol §3.3) is
//! served through an overlay: derived files, stored as blobs, under a tree
//! in the snapshot node format. [`build`] makes the overlay of a root for
//! the site's missing set, before that root goes live, so a filtered path
//! is never live without it.
//!
//! For `cargo`, the overlay holds the filtered sparse index: each raw
//! index file of the snapshot, cut to the versions the site can install
//! ([`agm_src_cargo::IndexFilter`], the streaming form of
//! [`agm_src_cargo::filter_index`]), at the same path. `config.json` is
//! not filtered and stays the snapshot's.
//!
//! For `pypi` ([`pypi`], H7), the overlay holds the pages a site serves:
//! each project's simple page cut to the files the site holds, as HTML at
//! `pypi.org/simple/<p>/.` and as PEP 691 JSON at its hidden sibling
//! [`agm_core::served::PYPI_JSON_ENTRY`], which `agm serve` answers by
//! `Accept`; the root `pypi.org/simple/` listing the projects served, in
//! both forms; and the JSON API page of each version served, its `urls`
//! cut the same way. After a hole, a file whose required dependency no
//! file left meets goes too ([`agm_src_pypi::drop_unmet`], I17). A project
//! with no file left is not served. Other source types have no overlay
//! yet.
//!
//! The walk keeps only each index file's path and hash; the filter reads
//! one file at a time and holds compact line metadata (E13), and a second
//! pass re-reads each file to write its kept lines, so neither the raw
//! index bytes nor the filtered ones are held all at once.

use std::collections::BTreeSet;

use agm_core::build::{SnapshotFile, build_tree};
use agm_core::root::{Kind, Root};
use agm_core::store::{Hash, Store};
use agm_core::tree::{EntryKind, Node};
use agm_src_cargo::IndexFilter;

use crate::error::Error;

/// One raw index file of the snapshot: its path and the hash of its
/// bytes in the store.
struct RawIndex {
    path: String,
    hash: Hash,
}

/// Build the overlay of `root` for the missing set `missing`, store its
/// blobs and nodes, and return its tree; `None` when the root's source
/// type has no filtered path, or when the root is not in the store yet.
/// Whether such a root may be live is the importer's check (protocol §7.1);
/// the overlay is built again once it arrives.
///
/// # Errors
/// Returns [`Error::Overlay`] when the root does not parse, or a tree
/// node is not in the store or does not parse, and a store error if a
/// blob cannot be written. An index file that is not in the store is a
/// hole: its crate is left out of the overlay.
pub fn build(store: &Store, root: &Hash, missing: &BTreeSet<Hash>) -> Result<Option<Hash>, Error> {
    let fail = |message: String| Error::Overlay {
        root: *root,
        message,
    };
    let Some(bytes) = store.get(root)? else {
        return Ok(None);
    };
    let text =
        std::str::from_utf8(&bytes).map_err(|_| fail("the root is not UTF-8".to_string()))?;
    let document = Root::from_cjson(text).map_err(|error| fail(error.to_string()))?;
    match document.kind {
        Kind::Cargo => {}
        Kind::Pypi => return pypi::build(store, root, document.tree, missing).map(Some),
        _ => return Ok(None),
    }
    let mut raw_files = Vec::new();
    let mut present = BTreeSet::new();
    let mut stack = vec![(document.tree, String::new())];
    while let Some((hash, prefix)) = stack.pop() {
        let bytes = store
            .get(&hash)?
            .ok_or_else(|| fail(format!("the tree node {hash} is not in the store")))?;
        let node = Node::decode(&bytes).map_err(|error| fail(format!("{hash}: {error}")))?;
        match node {
            Node::Directory(entries) => {
                for entry in entries {
                    let path = if prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{prefix}/{}", entry.name)
                    };
                    match entry.kind {
                        EntryKind::Tree => stack.push((entry.hash, path)),
                        EntryKind::File => {
                            if is_overlay_input(document.kind, &path) {
                                // An index file that is a hole lists
                                // nothing: the crate is not served.
                                if store.contains(&entry.hash)? {
                                    raw_files.push(RawIndex {
                                        path,
                                        hash: entry.hash,
                                    });
                                }
                            } else if !missing.contains(&entry.hash)
                                && store.contains(&entry.hash)?
                            {
                                present.insert(entry.hash);
                            }
                        }
                    }
                }
            }
            Node::Bucket { children, .. } => {
                stack.extend(
                    children
                        .into_iter()
                        .map(|child| (child.hash, prefix.clone())),
                );
            }
        }
    }
    // Sorted by path, so the input of the filter does not depend on the
    // walk order.
    raw_files.sort_by(|left, right| left.path.cmp(&right.path));
    // First pass: parse each index file once, keeping only compact line
    // metadata, then drop its bytes (E13).
    let mut filter = IndexFilter::new();
    let mut index_files = Vec::new();
    for file in raw_files {
        if let Some(bytes) = store.get(&file.hash)? {
            filter.add_file(&bytes);
            index_files.push(file);
        }
    }
    filter.settle(&present);
    // Second pass: read each file again, write its kept lines and store
    // them; one file's bytes are held at a time.
    let mut files = Vec::new();
    for (index, file) in index_files.into_iter().enumerate() {
        let RawIndex { path, hash } = file;
        let Some(raw) = store.get(&hash)? else {
            // A hole now lists nothing, as at the walk.
            continue;
        };
        let mut bytes = Vec::new();
        if filter.kept_lines(index, &raw, &mut bytes) {
            let hash = store.insert(&Hash::of(&bytes), &bytes)?;
            files.push(SnapshotFile {
                path,
                hash,
                size: bytes.len() as u64,
            });
        }
    }
    let tree = build_tree(store, &files).map_err(|error| fail(error.to_string()))?;
    Ok(Some(tree))
}

mod pypi {
    //! The overlay of a `pypi` root (H7).

    use std::collections::{BTreeMap, BTreeSet};

    use agm_core::build::{SnapshotFile, build_tree};
    use agm_core::served::{PYPI_HOST, PYPI_JSON_ENTRY};
    use agm_core::store::{Hash, Store};
    use agm_core::tree::{EntryKind, Node};
    use agm_src_pypi::{
        Requirement, SimplePage, Version, drop_unmet, filter_page, filter_release_json, page_html,
        page_json, parse_core_metadata, parse_simple_json, root_html, root_json,
    };

    use crate::error::Error;

    /// The overlay of the snapshot tree `tree` of the root `root`.
    pub(super) fn build(
        store: &Store,
        root: &Hash,
        tree: Hash,
        missing: &BTreeSet<Hash>,
    ) -> Result<Hash, Error> {
        let fail = |message: String| Error::Overlay {
            root: *root,
            message,
        };
        let leaves = leaves(store, tree).map_err(&fail)?;
        // The leaves a client can fetch: neither holes nor missing blobs.
        let mut present = BTreeSet::new();
        for (path, hash) in &leaves {
            if !missing.contains(hash) && store.contains(hash)? {
                present.insert(path.as_str());
            }
        }
        let pages = format!("{PYPI_HOST}/simple/");
        let mut cuts: BTreeMap<String, SimplePage> = BTreeMap::new();
        for (path, hash) in &leaves {
            let Some(project) = path
                .strip_prefix(&pages)
                .and_then(|rest| rest.strip_suffix("/."))
                .filter(|project| !project.contains('/'))
            else {
                continue;
            };
            let Some(text) = text(store, hash).map_err(&fail)? else {
                // A page is structural: one the store lacks serves nothing.
                continue;
            };
            let page =
                parse_simple_json(&text).map_err(|error| fail(format!("{path}: {error}")))?;
            let cut = filter_page(&page, project, |file| {
                let path = agm_core::url::served_path(&file.url).ok()?;
                present
                    .contains(path)
                    .then(|| present.contains(format!("{path}.metadata").as_str()))
            });
            cuts.insert(project.to_string(), cut);
        }
        // A hole: what needs it goes too, so a client resolves around it
        // (I17). A complete snapshot is served as its closure chose.
        if present.len() < leaves.len() {
            let requires = requirements(store, &cuts, &present, &leaves).map_err(&fail)?;
            drop_unmet(&mut cuts, &requires);
        }
        let mut files = Vec::new();
        let mut projects = Vec::new();
        let mut served = BTreeMap::new();
        for (project, cut) in &cuts {
            if cut.files.is_empty() {
                continue;
            }
            files.push(derived(
                store,
                format!("{pages}{project}/."),
                &page_html(cut, project),
            )?);
            files.push(derived(
                store,
                format!("{pages}{project}/{PYPI_JSON_ENTRY}"),
                &page_json(cut, project),
            )?);
            let versions: BTreeSet<Version> = cut
                .versions
                .iter()
                .filter_map(|version| version.parse().ok())
                .collect();
            let urls: BTreeSet<String> = cut.files.iter().map(|file| file.url.clone()).collect();
            served.insert(project.clone(), (versions, urls));
            projects.push(project.clone());
        }
        files.push(derived(store, format!("{pages}."), &root_html(&projects))?);
        files.push(derived(
            store,
            format!("{pages}{PYPI_JSON_ENTRY}"),
            &root_json(&projects),
        )?);
        let releases = format!("{PYPI_HOST}/pypi/");
        for (path, hash) in &leaves {
            let Some([project, version, "json"]) = path
                .strip_prefix(&releases)
                .map(|rest| rest.split('/').collect::<Vec<_>>())
                .as_deref()
                .and_then(|names| <[&str; 3]>::try_from(names).ok())
            else {
                continue;
            };
            let Some((versions, urls)) = served.get(project) else {
                continue;
            };
            if !version
                .parse()
                .is_ok_and(|version: Version| versions.contains(&version))
            {
                continue;
            }
            let Some(text) = text(store, hash).map_err(&fail)? else {
                continue;
            };
            let cut = filter_release_json(&text, |url| urls.contains(url))
                .map_err(|error| fail(format!("{path}: {error}")))?;
            files.push(derived(store, path.clone(), &cut)?);
        }
        files.sort_by(|left, right| left.path.cmp(&right.path));
        build_tree(store, &files).map_err(|error| fail(error.to_string()))
    }

    /// The requirements of each file of `cuts` by its URL, from its
    /// `.metadata` file when the site holds it: a file without one has
    /// none known. A requirement that does not parse is not counted.
    fn requirements(
        store: &Store,
        cuts: &BTreeMap<String, SimplePage>,
        present: &BTreeSet<&str>,
        leaves: &BTreeMap<String, Hash>,
    ) -> Result<BTreeMap<String, Vec<Requirement>>, String> {
        let mut requires = BTreeMap::new();
        for file in cuts.values().flat_map(|cut| &cut.files) {
            let Ok(path) = agm_core::url::served_path(&file.url) else {
                continue;
            };
            let metadata = format!("{path}.metadata");
            if !present.contains(metadata.as_str()) {
                continue;
            }
            let Some(text) = text(store, &leaves[&metadata])? else {
                continue;
            };
            let Ok(core) = parse_core_metadata(&text) else {
                continue;
            };
            let list = core
                .requires_dist
                .iter()
                .filter_map(|line| line.parse().ok())
                .collect();
            requires.insert(file.url.clone(), list);
        }
        Ok(requires)
    }

    /// Store `bytes`, the derived file at `path`.
    fn derived(store: &Store, path: String, bytes: &[u8]) -> Result<SnapshotFile, Error> {
        let hash = store.insert(&Hash::of(bytes), bytes)?;
        Ok(SnapshotFile {
            path,
            hash,
            size: bytes.len() as u64,
        })
    }

    /// The text of the blob `hash`, `None` when the store lacks it.
    fn text(store: &Store, hash: &Hash) -> Result<Option<String>, String> {
        let Some(bytes) = store.get(hash).map_err(|error| error.to_string())? else {
            return Ok(None);
        };
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| format!("{hash}: not UTF-8"))
    }

    /// Every leaf of `tree` by its path, `host/names…`.
    fn leaves(store: &Store, tree: Hash) -> Result<BTreeMap<String, Hash>, String> {
        let mut leaves = BTreeMap::new();
        let mut stack = vec![(tree, String::new())];
        while let Some((hash, prefix)) = stack.pop() {
            let bytes = store
                .get(&hash)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("the tree node {hash} is not in the store"))?;
            match Node::decode(&bytes).map_err(|error| format!("{hash}: {error}"))? {
                Node::Directory(entries) => {
                    for entry in entries {
                        let path = if prefix.is_empty() {
                            entry.name.clone()
                        } else {
                            format!("{prefix}/{}", entry.name)
                        };
                        match entry.kind {
                            EntryKind::Tree => stack.push((entry.hash, path)),
                            EntryKind::File => {
                                leaves.insert(path, entry.hash);
                            }
                        }
                    }
                }
                Node::Bucket { children, .. } => {
                    stack.extend(
                        children
                            .into_iter()
                            .map(|child| (child.hash, prefix.clone())),
                    );
                }
            }
        }
        Ok(leaves)
    }
}

/// Whether the leaf at `path` (`host/names…`) is a raw file the overlay
/// of `kind` derives from (`Kind::is_overlay_input`): for cargo, an index
/// file, neither `config.json` nor an `.agm-` leaf.
fn is_overlay_input(kind: Kind, path: &str) -> bool {
    let mut names = path.split('/');
    let host = names.next().unwrap_or_default();
    let names: Vec<&str> = names.collect();
    kind.is_overlay_input(host, &names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::ImportStore;
    use agm_core::build::{SnapshotFile as BuildFile, SnapshotSpec, build_snapshot, build_tree};
    use agm_src_cargo::{IndexFile, filter_index};

    fn line(name: &str, version: &str, cksum: Hash, deps: &[(&str, &str)]) -> String {
        let deps: Vec<String> = deps
            .iter()
            .map(|(dep, req)| {
                format!(
                    r#"{{"name":"{dep}","req":"{req}","features":[],"optional":false,"default_features":true,"target":null,"kind":"normal"}}"#
                )
            })
            .collect();
        format!(
            r#"{{"name":"{name}","vers":"{version}","deps":[{}],"cksum":"{}","features":{{}},"yanked":false}}"#,
            deps.join(","),
            cksum.to_hex()
        ) + "\n"
    }

    /// The streaming overlay of a cargo snapshot keeps the same filtered
    /// index files, and builds the same tree, as `filter_index` over the
    /// same raw index files (E13): a missing `.crate` blob and a missing
    /// set entry are holes, and the versions whose dependencies those
    /// holes cut go with them.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one snapshot, its overlay and its expected tree"
    )]
    fn the_streaming_overlay_builds_the_same_tree_as_filter_index() {
        let root = agm_testutil::TestDir::new("overlay-stream");
        let site = ImportStore::open(&root).expect("open");
        let store = site.store();
        let crate_bytes = |name: &str, version: &str| format!("{name}-{version}").into_bytes();
        let crate_hash = |name: &str, version: &str| Hash::of(&crate_bytes(name, version));
        let a = [
            line("a", "1.0.0", crate_hash("a", "1.0.0"), &[("b", "^1")]),
            line("a", "1.1.0", crate_hash("a", "1.1.0"), &[("b", "^2")]),
        ];
        let b = [
            line("b", "1.0.0", crate_hash("b", "1.0.0"), &[]),
            line("b", "2.0.0", crate_hash("b", "2.0.0"), &[]),
        ];
        let c = [line("c", "1.0.0", crate_hash("c", "1.0.0"), &[])];
        let index_files = [
            IndexFile {
                path: "index.crates.io/1/a".to_string(),
                bytes: a.concat().into_bytes(),
            },
            IndexFile {
                path: "index.crates.io/1/b".to_string(),
                bytes: b.concat().into_bytes(),
            },
            IndexFile {
                path: "index.crates.io/1/c".to_string(),
                bytes: c.concat().into_bytes(),
            },
            IndexFile {
                path: "index.crates.io/1/d".to_string(),
                bytes: Vec::new(),
            },
        ];
        let mut files = Vec::new();
        for index in &index_files {
            let hash = Hash::of(&index.bytes);
            store.insert(&hash, &index.bytes).expect("index blob");
            files.push(BuildFile {
                path: index.path.clone(),
                hash,
                size: index.bytes.len() as u64,
            });
        }
        // a 1.0.0, a 1.1.0, b 1.0.0 and c 1.0.0 are on the site; b 2.0.0
        // is a hole (its blob is never inserted), and c is in the missing
        // set although its blob is present.
        let mut present = BTreeSet::new();
        let mut missing = BTreeSet::new();
        for (name, version) in [
            ("a", "1.0.0"),
            ("a", "1.1.0"),
            ("b", "1.0.0"),
            ("b", "2.0.0"),
            ("c", "1.0.0"),
        ] {
            let bytes = crate_bytes(name, version);
            let hash = Hash::of(&bytes);
            if name == "c" {
                store.insert(&hash, &bytes).expect("crate blob");
                missing.insert(hash);
            } else if name != "b" || version != "2.0.0" {
                store.insert(&hash, &bytes).expect("crate blob");
                present.insert(hash);
            }
            files.push(BuildFile {
                path: format!("static.crates.io/crates/{name}/{version}/download"),
                hash,
                size: bytes.len() as u64,
            });
        }
        let snapshot = build_snapshot(
            store,
            &SnapshotSpec {
                repository: "crates".to_string(),
                kind: Kind::Cargo,
                seq: 1,
                created: "2026-12-18T00:00:00Z".to_string(),
                upstream_point: "test".to_string(),
                parent: None,
                files,
                view: None,
            },
        )
        .expect("snapshot");
        let overlay = build(store, &snapshot, &missing)
            .expect("overlay")
            .expect("a cargo overlay");
        let expected = filter_index(&index_files, &present);
        assert_eq!(
            expected
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            ["index.crates.io/1/a", "index.crates.io/1/b"]
        );
        let mut expected_files = Vec::new();
        for file in &expected {
            let hash = Hash::of(&file.bytes);
            store.insert(&hash, &file.bytes).expect("filtered blob");
            expected_files.push(BuildFile {
                path: file.path.clone(),
                hash,
                size: file.bytes.len() as u64,
            });
        }
        let expected_tree = build_tree(store, &expected_files).expect("expected tree");
        assert_eq!(overlay, expected_tree);
    }
}
