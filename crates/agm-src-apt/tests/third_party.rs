//! B15: third-party apt repositories (`docs/refs/apt.md` §6) parse and
//! plan, from their real files kept in `tests/fixtures/third-party/`
//! (fetched 2026-12-16, its README): Docker, whose `Release` has no
//! `Codename` and whose `.deb` files are below `dists/`; Oracle's `VirtualBox`, with
//! no `Suite`; and a Launchpad PPA.

use std::path::{Path, PathBuf};

use agm_core::store::Hash;
use agm_src_apt::{
    Kind, MAX_INDEX, OptionalKinds, PlanFile, SyncedSuite, decompress, parse_packages,
    parse_release, plan_snapshot, select_indexes,
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/third-party")
        .join(name)
}

/// One repository: its fixture, base URL, suite and component, its
/// `Suite` and `Codename`, how many amd64 packages it lists, and where
/// its first `.deb` is served.
struct Repository {
    name: &'static str,
    url: &'static str,
    suite: &'static str,
    component: &'static str,
    fields: (Option<&'static str>, Option<&'static str>),
    packages: usize,
    first: &'static str,
}

const REPOSITORIES: [Repository; 3] = [
    Repository {
        name: "docker",
        url: "https://download.docker.com/linux/debian",
        suite: "trixie",
        component: "stable",
        fields: (Some("trixie"), None),
        packages: 328,
        first: "download.docker.com/linux/debian/dists/trixie/pool/stable/amd64/",
    },
    Repository {
        name: "virtualbox",
        url: "https://download.virtualbox.org/virtualbox/debian",
        suite: "trixie",
        component: "contrib",
        fields: (None, Some("trixie")),
        packages: 2,
        first: "download.virtualbox.org/virtualbox/debian/pool/contrib/v/",
    },
    Repository {
        name: "deadsnakes",
        url: "https://ppa.launchpadcontent.net/deadsnakes/ppa/ubuntu",
        suite: "noble",
        component: "main",
        fields: (Some("noble"), Some("noble")),
        packages: 184,
        first: "ppa.launchpadcontent.net/deadsnakes/ppa/ubuntu/pool/main/p/",
    },
];

/// Each `InRelease` verifies against the publisher's key and parses; the
/// `Packages` the selection takes is the fixture, with the hash its
/// `Release` lists, and parses; the snapshot serves every `.deb` at its
/// `Filename` below the archive's base, wherever that points.
#[test]
fn third_party_repositories_parse_and_plan() {
    for repository in &REPOSITORIES {
        let name = repository.name;
        let dir = fixture(name);
        let signed = std::fs::read(dir.join("InRelease")).unwrap();
        let key = std::fs::read(dir.join("key.asc")).unwrap();
        let (text, _) = agm_sign::upstream::verify_cleartext(&signed, &key)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let release = parse_release(&text).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(
            (release.suite.as_deref(), release.codename.as_deref()),
            repository.fields,
            "{name}"
        );

        let choices = select_indexes(
            &release,
            &[repository.component.to_string()],
            &["amd64".to_string()],
            OptionalKinds::default(),
        );
        let packages: Vec<_> = choices
            .iter()
            .filter(|choice| choice.kind == Kind::Packages)
            .collect();
        assert_eq!(packages.len(), 1, "{name}: {choices:?}");
        let variant = &packages[0].variants[0];
        let file_name = variant.path.rsplit('/').next().unwrap();
        let bytes = std::fs::read(dir.join(file_name))
            .unwrap_or_else(|error| panic!("{name}: {}: {error}", variant.path));
        assert_eq!(
            (bytes.len() as u64, Hash::of(&bytes).to_hex()),
            (variant.size, variant.sha256.clone()),
            "{name}: {}",
            variant.path
        );
        let text = decompress(&variant.path, &bytes, MAX_INDEX).unwrap();
        let entries = parse_packages(std::str::from_utf8(&text).unwrap())
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(
            entries.len() >= repository.packages,
            "{name}: {}",
            entries.len()
        );

        let inrelease = PlanFile {
            path: "InRelease".to_string(),
            sha256: Hash::of(&signed).to_hex(),
            size: signed.len() as u64,
        };
        let index = PlanFile {
            path: variant.path.clone(),
            sha256: variant.sha256.clone(),
            size: variant.size,
        };
        let pool: Vec<PlanFile> = entries
            .iter()
            .map(|entry| PlanFile {
                path: entry.filename.clone(),
                sha256: entry.sha256.clone(),
                size: entry.size,
            })
            .collect();
        let planned = plan_snapshot(
            &[SyncedSuite {
                archives: vec![repository.url.to_string()],
                suite: repository.suite.to_string(),
                files: vec![inrelease, index],
                pool: pool.clone(),
            }],
            None,
        )
        .unwrap_or_else(|error| panic!("{name}: {error}"));
        let base = repository.url.trim_start_matches("https://");
        for file in &pool {
            let path = format!("{base}/{}", file.path.trim_start_matches('/'));
            assert!(
                planned.iter().any(|planned| planned.path == path),
                "{name}: {path}"
            );
        }
        let first = format!("{base}/{}", pool[0].path);
        assert!(first.starts_with(repository.first), "{name}: {first}");
        assert!(
            planned
                .iter()
                .any(|file| file.path == format!("{base}/dists/{}/InRelease", repository.suite)),
            "{name}"
        );
        eprintln!(
            "{name}: {} packages, {} files planned",
            entries.len(),
            planned.len()
        );
    }
}
