//! `agm holes --affected` (B8, F4, protocol §7.1.1): what the holes of an
//! apt or rustup repository break on the site.
//!
//! Read from the live snapshot. For apt, its `Packages` indexes, as served,
//! and the leaf each entry's `Filename` names below its archive; a leaf in
//! the repository's missing set is a removed package. Then
//! [`agm_src_apt::affected`] adds every package that needs one. For rustup,
//! its channel manifests and installers, through
//! [`agm_src_rustup::affected`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use agm_core::root::{Kind, Root};
use agm_core::store::{Hash, Store};
use agm_import::ImportStore;
use agm_src_rustup::{Affected, INSTALLER_SCRIPT_HOST, Installer, Leaf};

/// The largest decompressed `Packages` read: as the sync's bound.
const MAX_INDEX: u64 = agm_src_apt::MAX_INDEX;

/// What the holes of `repository` remove, then what they break, one line
/// each, for the site at `store_dir`.
///
/// For apt: `removed <package> <version> <arch>` and `affected <package>
/// <version> <arch> (<field> <name>)`, each part sorted by name, version and
/// architecture.
///
/// For rustup: `removed <served path>`, then, by toolchain name and for each
/// mirrored host, `affected toolchain <toolchain> <host> (profile <profile>:
/// <components>)`, `affected component <toolchain> <component> <target>` and
/// `affected target <toolchain> <target> (rust-std)`; last, `affected
/// installer …` for a new installation, a self-update or the script.
///
/// # Errors
/// Returns [`Error::Import`](crate::Error::Import) when the repository has no state or no
/// live snapshot, is of another kind, or its snapshot cannot be read.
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
    let lines = match document.kind {
        Kind::Apt => apt_lines,
        Kind::Rustup => rustup_lines,
        other => {
            return Err(format!(
                "{repository} is a {} repository: --affected reads apt and rustup only",
                other.as_str()
            ));
        }
    };
    let mut leaves = Vec::new();
    crate::static_tree::walk(store, document.tree, &mut leaves, &mut Vec::new())?;
    let missing: BTreeSet<Hash> = state.missing.iter().copied().collect();
    lines(store, &leaves, &missing)
}

/// A leaf as [`crate::static_tree::walk`] gives it: path, hash, content type.
type Walked = (String, Hash, Option<String>);

/// The bytes of the index at `path`.
fn read(store: &Store, path: &str, hash: &Hash) -> Result<Vec<u8>, String> {
    store
        .get(hash)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{path} is not in the store; run `agm verify`"))
}

/// [`affected_lines`] of a rustup snapshot.
fn rustup_lines(
    store: &Store,
    leaves: &[Walked],
    missing: &BTreeSet<Hash>,
) -> Result<Vec<String>, String> {
    // The script's leaf is the directory URL `sh.rustup.rs/`.
    let script = format!("{INSTALLER_SCRIPT_HOST}/");
    let by_path: BTreeMap<&str, Hash> = leaves
        .iter()
        .map(|(path, hash, _)| {
            let is_script = path.starts_with(&script);
            (if is_script { &script } else { path.as_str() }, *hash)
        })
        .collect();
    let holes: Vec<&str> = by_path
        .iter()
        .filter(|(_, hash)| missing.contains(hash))
        .map(|(path, _)| *path)
        .collect();
    let mut lines: Vec<String> = holes.iter().map(|path| format!("removed {path}")).collect();

    // Aliases of one release are the same bytes: each manifest is read once.
    let mut manifests: BTreeMap<Hash, (&str, Vec<String>)> = BTreeMap::new();
    for (path, hash) in &by_path {
        if let Some(toolchain) = agm_src_rustup::manifest_toolchain(path)
            && !missing.contains(hash)
        {
            let names = &mut manifests.entry(*hash).or_insert((path, Vec::new())).1;
            names.push(toolchain);
        }
    }
    let mut toolchains: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (hash, (path, names)) in manifests {
        let text = String::from_utf8(read(store, path, &hash)?)
            .map_err(|error| format!("{path}: {error}"))?;
        let manifest =
            agm_src_rustup::parse_manifest(&text).map_err(|error| format!("{path}: {error}"))?;
        let affected = agm_src_rustup::affected(&manifest, |path| match by_path.get(path) {
            None => Leaf::Absent,
            Some(hash) if missing.contains(hash) => Leaf::Hole,
            Some(_) => Leaf::Present,
        })
        .map_err(|error| format!("{path}: {error}"))?;
        for name in names {
            let of_name = affected.iter().map(|what| match what {
                Affected::Profile {
                    host,
                    profile,
                    components,
                } => format!(
                    "affected toolchain {name} {host} (profile {profile}: {})",
                    components.join(", ")
                ),
                Affected::Component {
                    name: component,
                    target,
                } => format!("affected component {name} {component} {target}"),
                Affected::Target { target } => {
                    format!("affected target {name} {target} (rust-std)")
                }
            });
            toolchains.insert(name.clone(), of_name.collect());
        }
    }
    lines.extend(toolchains.into_values().flatten());

    for path in holes {
        if path == script {
            lines.push(format!("affected installer script (https://{script})"));
        }
        match agm_src_rustup::installer(path) {
            Some(Installer::Current { host }) => {
                lines.push(format!("affected installer {host} (new installation)"));
            }
            Some(Installer::Archive { version, host }) => {
                lines.push(format!(
                    "affected installer {host} (self-update to {version})"
                ));
            }
            None => {}
        }
    }
    Ok(lines)
}

/// [`affected_lines`] of an apt snapshot.
fn apt_lines(
    store: &Store,
    leaves: &[Walked],
    missing: &BTreeSet<Hash>,
) -> Result<Vec<String>, String> {
    let by_path: BTreeMap<&str, Hash> = leaves
        .iter()
        .map(|(path, hash, _)| (path.as_str(), *hash))
        .collect();

    // Each `Packages` once, whatever its compression and its archive name.
    let mut indexes: BTreeMap<Hash, (&str, &str)> = BTreeMap::new();
    for (path, hash, _) in leaves {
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
        let bytes = read(store, path, hash)?;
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
pub(crate) fn packages_archive(path: &str) -> Option<&str> {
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

    /// The rustup fixture as a live snapshot, the files at `holes` missing.
    fn rustup_affected(test: &str, holes: &[&str]) -> Vec<String> {
        let dir = agm_testutil::TestDir::new(&format!("holes-rustup-{test}"));
        let site = ImportStore::open(dir.path()).unwrap();
        let store = site.store();
        let fixture: Vec<(String, Vec<u8>)> = agm_src_rustup::testing::pipeline_fixture()
            .files
            .into_iter()
            .filter(|(path, _)| !path.ends_with("/manifests.txt"))
            .collect();
        for hole in holes {
            assert!(fixture.iter().any(|(path, _)| path == hole), "{hole}");
        }
        let missing: BTreeSet<Hash> = fixture
            .iter()
            .filter(|(path, _)| holes.contains(&path.as_str()))
            .map(|(_, bytes)| Hash::of(bytes))
            .collect();
        let files = fixture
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
                repository: "rust".to_string(),
                kind: Kind::Rustup,
                seq: 1,
                created: "2026-12-19T00:00:00Z".to_string(),
                upstream_point: "test".to_string(),
                parent: None,
                files,
                view: None,
            },
        )
        .unwrap();
        drop(site);
        let state = agm_import::RepoState {
            repository: "rust".to_string(),
            seq: 1,
            root: Some(root),
            keep: vec![root],
            live: Some(root),
            missing: missing.into_iter().collect(),
            overlay: None,
        };
        std::fs::write(
            dir.path().join(STATE_DIR).join("rust.json"),
            state.to_cjson().unwrap(),
        )
        .unwrap();
        affected_lines(dir.path(), "rust").unwrap()
    }

    #[test]
    fn a_rustup_component_and_target_break_every_name_of_their_toolchain() {
        let rustc = "static.rust-lang.org/dist/2026-02-03/rustc-1.1.0-x86_64-unknown-linux-gnu";
        let wasm = "static.rust-lang.org/dist/2026-02-03/rust-std-1.1.0-wasm32-unknown-unknown";
        let mut expected = vec![
            format!("removed {wasm}.tar.xz"),
            format!("removed {rustc}.tar.gz"),
            format!("removed {rustc}.tar.xz"),
        ];
        // The release's aliases, and not 1.0.0 or its dated name.
        for name in ["1.1.0", "stable", "stable-2026-02-03"] {
            for profile in ["complete", "default", "minimal"] {
                expected.push(format!(
                    "affected toolchain {name} x86_64-unknown-linux-gnu (profile {profile}: rustc)"
                ));
            }
            expected.push(format!(
                "affected component {name} rustc x86_64-unknown-linux-gnu"
            ));
            expected.push(format!(
                "affected target {name} wasm32-unknown-unknown (rust-std)"
            ));
        }
        assert_eq!(
            rustup_affected(
                "toolchain",
                &[
                    &format!("{rustc}.tar.xz"),
                    &format!("{rustc}.tar.gz"),
                    &format!("{wasm}.tar.xz"),
                ]
            ),
            expected
        );
        // rustup asks for the xz archive, so the gzip copy breaks nothing.
        assert_eq!(
            rustup_affected("gzip", &[&format!("{rustc}.tar.gz")]),
            [format!("removed {rustc}.tar.gz")]
        );
        assert_eq!(rustup_affected("none", &[]), Vec::<String>::new());
    }

    #[test]
    fn rustup_installers_are_affected_by_host_and_use() {
        let dist = "static.rust-lang.org/rustup/dist";
        let archive = "static.rust-lang.org/rustup/archive/1.29.4";
        let (linux, windows) = ("x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc");
        assert_eq!(
            rustup_affected(
                "installers",
                &[
                    &format!("{archive}/{linux}/rustup-init"),
                    &format!("{dist}/{linux}/rustup-init.sha256"),
                    &format!("{dist}/{windows}/rustup-init.exe"),
                    "sh.rustup.rs/",
                ]
            ),
            [
                "removed sh.rustup.rs/".to_string(),
                format!("removed {archive}/{linux}/rustup-init"),
                format!("removed {dist}/{windows}/rustup-init.exe"),
                format!("removed {dist}/{linux}/rustup-init.sha256"),
                "affected installer script (https://sh.rustup.rs/)".to_string(),
                format!("affected installer {linux} (self-update to 1.29.4)"),
                format!("affected installer {windows} (new installation)"),
            ]
        );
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
