//! `agm holes --affected` (B8, protocol §7.1.1): what the holes of an apt
//! repository break on the site.
//!
//! Read from the live snapshot: its `Packages` indexes, as served, and
//! the leaf each entry's `Filename` names below its archive; a leaf in
//! the repository's missing set is a removed package. Then
//! [`agm_src_apt::affected`] adds every package that needs one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use agm_core::root::{Kind, Root};
use agm_core::store::Hash;
use agm_import::ImportStore;

/// The largest decompressed `Packages` read: as the sync's bound.
const MAX_INDEX: u64 = agm_src_apt::MAX_INDEX;

/// One line per removed package, then one per affected package, of the
/// apt repository `repository` of the site at `store_dir`:
/// `removed <package> <version> <arch>` and `affected <package> <version>
/// <arch> (<field> <name>)`, each part sorted by name, version and
/// architecture.
///
/// # Errors
/// Returns [`Error::Import`](crate::Error::Import) when the repository has no state or no
/// live snapshot, is not apt, or its snapshot cannot be read.
pub fn affected_lines(store_dir: &Path, repository: &str) -> Result<Vec<String>, crate::Error> {
    affected_lines_text(store_dir, repository).map_err(crate::Error::Import)
}

/// [`affected_lines`], its errors as text.
fn affected_lines_text(store_dir: &Path, repository: &str) -> Result<Vec<String>, String> {
    let site = ImportStore::open(store_dir).map_err(|error| error.to_string())?;
    let state = site
        .state(repository)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the store has no state for {repository:?}"))?;
    let root = state
        .live
        .ok_or_else(|| format!("{repository} has no live snapshot"))?;
    let store = site.store();
    let bytes = store
        .get(&root)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{repository}: the live root {root} is not in the store"))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| format!("{repository}: the root is not UTF-8"))?;
    let document = Root::from_cjson(text).map_err(|error| format!("{repository}: {error}"))?;
    if document.kind != Kind::Apt {
        return Err(format!(
            "{repository} is a {} repository: --affected lists apt packages only",
            document.kind.as_str()
        ));
    }
    let mut leaves = Vec::new();
    crate::static_tree::walk(store, document.tree, &mut leaves, &mut Vec::new())?;
    let by_path: BTreeMap<&str, Hash> = leaves
        .iter()
        .map(|(path, hash, _)| (path.as_str(), *hash))
        .collect();
    let missing: BTreeSet<Hash> = state.missing.iter().copied().collect();

    // Each `Packages` once, whatever its compression and its archive name.
    let mut indexes: BTreeMap<Hash, (&str, &str)> = BTreeMap::new();
    for (path, hash, _) in &leaves {
        if let Some(archive) = packages_archive(path) {
            indexes.entry(*hash).or_insert((path.as_str(), archive));
        }
    }
    // Entries by (package, version, architecture), each with whether its
    // `.deb` is a hole.
    let mut entries: BTreeMap<(String, String, String), (agm_src_apt::PackageEntry, bool)> =
        BTreeMap::new();
    for (hash, (path, archive)) in &indexes {
        if missing.contains(hash) {
            continue;
        }
        let bytes = store
            .get(hash)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("{path} is not in the store; run `agm verify`"))?;
        let text = agm_src_apt::decompress(path, &bytes, MAX_INDEX)
            .map_err(|error| format!("{path}: {error}"))?;
        let text = String::from_utf8(text).map_err(|error| format!("{path}: {error}"))?;
        for entry in
            agm_src_apt::parse_packages(&text).map_err(|error| format!("{path}: {error}"))?
        {
            let deb = format!("{archive}/{}", entry.filename.trim_start_matches('/'));
            let removed = by_path
                .get(deb.as_str())
                .is_some_and(|hash| missing.contains(hash));
            let key = (
                entry.package.clone(),
                entry.version.clone(),
                entry.architecture.clone(),
            );
            let slot = entries.entry(key).or_insert((entry, false));
            slot.1 |= removed;
        }
    }
    let (list, removed): (Vec<_>, Vec<_>) = entries.into_values().unzip();
    let result = agm_src_apt::affected(&list, &removed).map_err(|error| error.to_string())?;
    let name = |index: usize| {
        let entry = &list[index];
        format!("{} {} {}", entry.package, entry.version, entry.architecture)
    };
    let mut lines: Vec<String> = result
        .removed
        .iter()
        .map(|&index| format!("removed {}", name(index)))
        .collect();
    lines.extend(
        result
            .affected
            .iter()
            .map(|(index, why)| format!("affected {} ({why})", name(*index))),
    );
    Ok(lines)
}

/// The archive of a served `Packages` index at `path`, `<host>/<base>`:
/// the part before `/dists/`, for a path `…/dists/<suite>/…/binary-<arch>/
/// Packages`, compressed or not, and not a `by-hash` name.
fn packages_archive(path: &str) -> Option<&str> {
    let (archive, rest) = path.split_once("/dists/")?;
    let (dir, name) = rest.rsplit_once('/')?;
    let base = ["xz", "gz", "bz2"]
        .iter()
        .find_map(|extension| name.strip_suffix(&format!(".{extension}") as &str))
        .unwrap_or(name);
    let in_binary = dir
        .rsplit('/')
        .next()
        .is_some_and(|last| last.starts_with("binary-"));
    (base == "Packages" && in_binary && !rest.contains("/by-hash/")).then_some(archive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    use agm_core::build::{SnapshotFile, SnapshotSpec, build_snapshot};
    use agm_import::import::STATE_DIR;

    /// A `Packages` index, xz-compressed: `curl` needs `libcurl4`, whose
    /// `.deb` will be a hole, `wget` only through a second alternative.
    fn packages() -> Vec<u8> {
        let mut text = String::new();
        for (name, extra) in [
            ("curl", "Depends: libcurl4 (>= 8)\n"),
            ("libcurl4", ""),
            ("wget", "Depends: libc6 | libcurl4\n"),
            ("libc6", ""),
        ] {
            let body = format!("{name}.deb");
            let _ = write!(
                text,
                "Package: {name}\nVersion: 1.0-1\nArchitecture: amd64\n{extra}\
                 Filename: pool/main/{name}_1.0-1_amd64.deb\nSize: {}\nSHA256: {}\n\n",
                body.len(),
                Hash::of(body.as_bytes()).to_hex()
            );
        }
        let mut writer =
            lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::default()).unwrap();
        std::io::Write::write_all(&mut writer, text.as_bytes()).unwrap();
        writer.finish().unwrap()
    }

    #[test]
    fn affected_lists_the_removed_packages_and_what_needs_them() {
        let dir = agm_testutil::TestDir::new("holes-affected");
        let site = ImportStore::open(dir.path()).unwrap();
        let store = site.store();
        let packages = packages();
        let mut files = Vec::new();
        // The suite under two archive names, as `also` serves it.
        for host in ["deb.example.org", "mirror.example.org"] {
            let dists = format!("{host}/debian/dists/stable/main/binary-amd64");
            for (path, bytes) in [
                (format!("{dists}/Packages.xz"), packages.clone()),
                (
                    format!("{dists}/by-hash/SHA256/{}", Hash::of(&packages).to_hex()),
                    packages.clone(),
                ),
            ] {
                files.push((path, bytes));
            }
            for name in ["curl", "libcurl4", "wget", "libc6"] {
                files.push((
                    format!("{host}/debian/pool/main/{name}_1.0-1_amd64.deb"),
                    format!("{name}.deb").into_bytes(),
                ));
            }
        }
        let files = files
            .into_iter()
            .map(|(path, bytes)| SnapshotFile {
                path,
                hash: store.insert(&Hash::of(&bytes), &bytes).unwrap(),
                size: bytes.len() as u64,
            })
            .collect();
        let root = build_snapshot(
            store,
            &SnapshotSpec {
                repository: "deb".to_string(),
                kind: Kind::Apt,
                seq: 1,
                created: "2026-12-16T00:00:00Z".to_string(),
                upstream_point: "test".to_string(),
                parent: None,
                files,
                view: Some(agm_core::root::View {
                    upstream: "deb".to_string(),
                    suites: vec!["https://deb.example.org/debian/dists/stable".to_string()],
                    repositories: Vec::new(),
                }),
            },
        )
        .unwrap();
        drop(site);
        let state = agm_import::RepoState {
            repository: "deb".to_string(),
            seq: 1,
            root: Some(root),
            keep: vec![root],
            live: Some(root),
            missing: vec![Hash::of(b"libcurl4.deb")],
            overlay: None,
        };
        std::fs::write(
            dir.path().join(STATE_DIR).join("deb.json"),
            state.to_cjson().unwrap(),
        )
        .unwrap();
        assert_eq!(
            affected_lines(dir.path(), "deb").unwrap(),
            [
                "removed libcurl4 1.0-1 amd64",
                "affected curl 1.0-1 amd64 (Depends libcurl4)",
            ]
        );
        assert!(affected_lines(dir.path(), "other").is_err());
    }

    #[test]
    fn only_packages_indexes_name_an_archive() {
        let archive = |path| packages_archive(path);
        assert_eq!(
            archive("h/debian/dists/stable/main/binary-amd64/Packages.xz"),
            Some("h/debian")
        );
        assert_eq!(
            archive("h/debian/dists/stable/main/debian-installer/binary-amd64/Packages"),
            Some("h/debian")
        );
        assert_eq!(
            archive("h/debian/dists/stable/main/binary-amd64/by-hash/SHA256/00"),
            None
        );
        assert_eq!(
            archive("h/debian/dists/stable/main/source/Sources.xz"),
            None
        );
        assert_eq!(
            archive("h/debian/dists/stable/main/binary-amd64/Release"),
            None
        );
        assert_eq!(archive("h/debian/pool/main/binary-amd64/Packages"), None);
    }
}
