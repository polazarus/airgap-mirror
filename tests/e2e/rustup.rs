//! F3's hermetic rustup pipeline: latest-N sync and plan, a signed seed,
//! import, direct and static serving, payload transport holes, and determinism.
//! The in-memory fetcher is the only upstream; installer and script bytes are
//! artificial fixture stand-ins, not real-client evidence.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use agm_import::ImportStore;
use agm_src_http::{BoxBody, FetchError, FetchSpec, Fetcher, Headers, ReadBody};

use super::serving::{overlay_files, served, snapshot_paths, static_tree_answers_as_serve};
use super::*;

const DIST: &str = agm_src_rustup::DIST_HOST;
const HOST: &str = "x86_64-unknown-linux-gnu";
const TARGET: &str = "wasm32-unknown-unknown";
const OLD_DATED: &str = "static.rust-lang.org/dist/2026-01-02/channel-rust-stable.toml";
const OLD_VERSIONED: &str = "static.rust-lang.org/dist/channel-rust-1.0.0.toml";
const NEW_DATED: &str = "static.rust-lang.org/dist/2026-02-03/channel-rust-stable.toml";
const NEW_VERSIONED: &str = "static.rust-lang.org/dist/channel-rust-1.1.0.toml";
const CANONICAL: &str = "static.rust-lang.org/dist/channel-rust-stable.toml";
const RELEASE_STABLE: &str = "static.rust-lang.org/rustup/release-stable.toml";
const SCRIPT: &str = "sh.rustup.rs/";
const COMPONENT: &str =
    "static.rust-lang.org/dist/2026-02-03/rustc-1.1.0-x86_64-unknown-linux-gnu.tar.xz";

/// The recorded upstream, keyed by exact HTTPS URL. No request leaves the
/// test process, and an unrecorded URL is a 404 rather than a live fetch.
struct Recorded(BTreeMap<String, Vec<u8>>);

impl Recorded {
    fn new(files: &[(String, Vec<u8>)]) -> Self {
        Self(
            files
                .iter()
                .map(|(path, bytes)| (format!("https://{path}"), bytes.clone()))
                .collect(),
        )
    }
}

impl Fetcher for Recorded {
    fn get(
        &self,
        spec: &FetchSpec,
    ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
        let body = self.0.get(&spec.url).cloned();
        let headers = Headers {
            etag: None,
            last_modified: None,
            content_length: body
                .as_ref()
                .and_then(|body| u64::try_from(body.len()).ok()),
            range_start: None,
            status: if body.is_some() { 200 } else { 404 },
            extra: BTreeMap::new(),
        };
        std::future::ready(Ok((
            headers,
            Box::pin(ReadBody(io::Cursor::new(body.unwrap_or_default()))) as BoxBody<'_>,
        )))
    }
}

/// An offline site subscribed to repository `r`, with no structural leaves
/// initially missing, just as the GitHub flow subscribes to `assets`.
pub(super) fn site(dir: &Path, name: &str) -> PathBuf {
    let site = dir.join(name);
    agm_site::site::init(&site, name).unwrap();
    agm_site::testing::trust(&site);
    ImportStore::open(&site)
        .unwrap()
        .set_structural_missing("r", &[])
        .unwrap();
    site
}

fn config() -> String {
    format!(
        "[repository.r]\nkind = \"rustup\"\n\
         toolchains = [{{ stable = \"latest-n\", n = 2 }}]\n\
         hosts = [\"{HOST}\"]\ntargets = [\"{TARGET}\"]\n\
         profile = \"minimal\"\nformats = [\"xz\"]\n"
    )
}

fn snapshot_root(online: &Online) -> Hash {
    online
        .store
        .snapshots("r")
        .unwrap()
        .unwrap()
        .latest()
        .unwrap()
        .root
}

fn root_document(store: &Store, root: Hash) -> Root {
    let bytes = store.get(&root).unwrap().unwrap();
    Root::from_cjson(std::str::from_utf8(&bytes).unwrap()).unwrap()
}

fn contents(store: &Store, root: Hash) -> BTreeMap<String, Vec<u8>> {
    overlay_files(store, root_document(store, root).tree)
}

/// Sync and plan one independent online directory, returning its authoritative
/// selection bytes and snapshot root for cross-directory comparisons.
pub(super) fn sync_plan(
    dir: &Path,
    name: &str,
    files: &[(String, Vec<u8>)],
) -> (Online, Vec<u8>, Hash) {
    let online_dir = dir.join(name);
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(online_dir.join(CONFIG_FILE), config()).unwrap();
    let online = Online::open(&online_dir).unwrap();
    let upstream = Engine::new(Recorded::new(files)).unwrap();
    let report = sync(&online, SYNC_TIME.parse().unwrap(), &upstream).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    let lines = plan(&online, SYNC_TIME).unwrap();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("r: #1 "), "{lines:?}");
    let selection = fs::read(online.selection_path("r")).unwrap();
    let root = snapshot_root(&online);
    (online, selection, root)
}

fn get_path(site: &Path, path: &str) -> Result<Vec<u8>, FetchError> {
    let (host, name) = path.split_once('/').expect("a served host and path");
    get_host(site, host, name)
}

fn assert_fixture_get(site: &Path, fixture: &BTreeMap<String, Vec<u8>>, path: &str) {
    assert_eq!(
        get_path(site, path).unwrap(),
        fixture[path].as_slice(),
        "{path}"
    );
}

fn assert_status(site: &Path, path: &str, status: u16) {
    assert_eq!(
        get_path(site, path),
        Err(FetchError::Status { status }),
        "{path}"
    );
}

fn assert_no_online_only_paths<'a>(paths: impl IntoIterator<Item = &'a String>) {
    for path in paths {
        assert!(!path.ends_with("manifests.txt"), "{path}");
        assert!(
            !path.split('/').any(|segment| segment == "artifacts"),
            "{path}"
        );
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one continuous sync/export/import/serve proof with transport-hole checks"
)]
fn pipeline_sync_export_import_serve_and_payload_transport_holes() {
    let dir = agm_testutil::TestDir::new("e2e-rustup-pipeline");
    let generated = agm_src_rustup::testing::pipeline_fixture();
    assert!(generated.total_bytes < 64 * 1024, "the fixture stays tiny");
    let fixture: BTreeMap<String, Vec<u8>> = generated.files.iter().cloned().collect();
    let (online, _, root) = sync_plan(dir.path(), "online", &generated.files);
    let document = root_document(&online.store, root);
    assert_eq!(document.kind, Kind::Rustup);
    let online_contents = contents(&online.store, root);

    // Decision 48: two dated and two versioned aliases, with only the new
    // release's canonical alias. Aliases share bytes within, not across,
    // releases; their sidecars remain distinct alias-named files.
    let mut aliases: Vec<String> = online_contents
        .keys()
        .filter(|path| {
            path.contains("channel-rust-")
                && std::path::Path::new(path)
                    .extension()
                    .is_some_and(|extension| extension == "toml")
        })
        .cloned()
        .collect();
    aliases.sort();
    assert_eq!(
        aliases,
        [
            OLD_DATED,
            NEW_DATED,
            OLD_VERSIONED,
            NEW_VERSIONED,
            CANONICAL
        ]
    );
    for path in &aliases {
        assert_eq!(online_contents[path], fixture[path], "{path}");
    }
    let old_hash = Hash::of(&online_contents[OLD_DATED]);
    let new_hash = Hash::of(&online_contents[NEW_DATED]);
    assert_eq!(Hash::of(&online_contents[OLD_VERSIONED]), old_hash);
    assert_eq!(Hash::of(&online_contents[NEW_VERSIONED]), new_hash);
    assert_eq!(Hash::of(&online_contents[CANONICAL]), new_hash);
    assert_ne!(old_hash, new_hash);

    let built = export(
        &online,
        &ExportKind::Seed,
        &dir.path().join("seed"),
        SYNC_TIME,
        0,
    )
    .unwrap();
    assert_eq!(built.len(), 1);
    let volume = &built[0].manifest;
    assert_eq!(volume.transitions.len(), 1);
    let transition = &volume.transitions[0];
    assert_eq!(transition.repository, "r");
    assert_eq!(transition.result.root, root);

    // Protocol §3.3 classification, checked for every leaf and then against
    // the actual seed payload list. Installer sidecars are payload too.
    let declared = agm_export::declared_structural(&online.store, root).unwrap();
    let expected_structural: BTreeSet<String> = aliases
        .iter()
        .flat_map(|path| {
            [
                path.clone(),
                format!("{path}.sha256"),
                format!("{path}.asc"),
            ]
        })
        .chain(std::iter::once(RELEASE_STABLE.to_string()))
        .collect();
    for (path, bytes) in &online_contents {
        assert_eq!(
            declared.contains(&Hash::of(bytes)),
            expected_structural.contains(path),
            "structural classification of {path}"
        );
    }
    let payload_hashes: BTreeSet<Hash> = online_contents
        .iter()
        .filter(|(path, _)| !expected_structural.contains(*path))
        .map(|(_, bytes)| Hash::of(bytes))
        .collect();
    let exported_hashes: BTreeSet<Hash> = transition.files.iter().map(|file| file.sha256).collect();
    assert_eq!(transition.files.len(), payload_hashes.len());
    assert_eq!(exported_hashes, payload_hashes);
    assert!(declared.is_disjoint(&payload_hashes));
    let manifest_hashes: BTreeSet<Hash> = aliases
        .iter()
        .map(|path| Hash::of(&online_contents[path]))
        .collect();
    assert!(
        transition
            .files
            .iter()
            .all(|file| !manifest_hashes.contains(&file.sha256)),
        "channel manifests are structural, never payload"
    );
    let script_hash = Hash::of(&fixture[SCRIPT]);
    let script: Vec<_> = transition
        .files
        .iter()
        .filter(|file| file.sha256 == script_hash)
        .collect();
    assert_eq!(script.len(), 1);
    assert!(
        script[0].path.ends_with("-rustup-init.sh"),
        "the export walk's leading-slash dot path: {}",
        script[0].path
    );

    agm_site::testing::sign(&built[0].path);
    let imported = site(dir.path(), "imported");
    import(&built[0].path, &imported);
    let imported_store = ImportStore::open(&imported).unwrap();
    let state = imported_store.state("r").unwrap().unwrap();
    assert_eq!(state.live, Some(root));
    assert!(state.missing.is_empty(), "{:?}", state.missing);
    assert_eq!(
        root_document(imported_store.store(), root).kind,
        Kind::Rustup
    );
    let imported_contents = contents(imported_store.store(), root);
    assert_eq!(imported_contents, online_contents);

    // The online-only list and source artifacts occur in no online snapshot,
    // imported snapshot, or served path, and direct requests cannot reach them.
    let online_paths = snapshot_paths(&online.store, root);
    let imported_paths = snapshot_paths(imported_store.store(), root);
    drop(imported_store);
    let served_paths = served(&imported, root);
    assert_no_online_only_paths(online_paths.iter());
    assert_no_online_only_paths(imported_paths.iter());
    assert_no_online_only_paths(served_paths.iter().map(|(path, _)| path));
    let artifact = "static.rust-lang.org/dist/2026-02-03/artifacts/rustc.tar.xz";
    assert_status(&imported, "static.rust-lang.org/manifests.txt", 404);
    assert_status(&imported, artifact, 404);

    // Exact fixture bytes survive both current and archived Linux installer
    // paths (including their payload sidecars), release metadata, the script's
    // directory URL, and a representative selected component.
    let current = format!("{DIST}/rustup/dist/{HOST}/rustup-init");
    let archive = format!("{DIST}/rustup/archive/1.29.4/{HOST}/rustup-init");
    for path in [
        current.clone(),
        format!("{current}.sha256"),
        archive.clone(),
        format!("{archive}.sha256"),
        RELEASE_STABLE.to_string(),
        SCRIPT.to_string(),
        COMPONENT.to_string(),
    ] {
        assert_fixture_get(&imported, &fixture, &path);
    }

    // The shared static-tree proof enumerates the script's `.` entry as the
    // directory URL; check its written `.agm-index` bytes explicitly as well.
    let static_dir = dir.path().join("static");
    static_tree_answers_as_serve(&imported, &static_dir);
    assert_eq!(
        fs::read(static_dir.join("current/sh.rustup.rs/.agm-index")).unwrap(),
        fixture[SCRIPT]
    );

    // Transport only: remove payload archives, not structural metadata. The
    // root still goes live, structural manifests answer 200, and payload is 410.
    let stripped = dir
        .path()
        .join("stripped")
        .join(built[0].path.file_name().unwrap());
    copy_dir(&built[0].path, &stripped);
    assert_eq!(volume.archives, vec!["payload/0001.zip".to_string()]);
    fs::remove_dir_all(stripped.join("payload")).unwrap();
    let holed = site(dir.path(), "holed");
    import(&stripped, &holed);
    let holed_store = ImportStore::open(&holed).unwrap();
    let state = holed_store.state("r").unwrap().unwrap();
    assert_eq!(state.live, Some(root));
    assert_eq!(state.missing.len(), payload_hashes.len());
    drop(holed_store);
    assert_fixture_get(&holed, &fixture, CANONICAL);
    assert_status(&holed, COMPONENT, 410);
    assert_status(&holed, SCRIPT, 410);
}

#[test]
fn independent_online_directories_are_byte_deterministic() {
    let dir = agm_testutil::TestDir::new("e2e-rustup-determinism");
    let generated = agm_src_rustup::testing::pipeline_fixture();
    let (first, first_selection, first_root) = sync_plan(dir.path(), "online-a", &generated.files);
    let (second, second_selection, second_root) =
        sync_plan(dir.path(), "online-b", &generated.files);
    assert_eq!(first_selection, second_selection);
    assert_eq!(first_root, second_root);
    assert_eq!(
        first.store.get(&first_root).unwrap(),
        second.store.get(&second_root).unwrap()
    );

    let before = first.store.snapshots("r").unwrap().unwrap();
    assert_eq!(
        plan(&first, SYNC_TIME).unwrap(),
        vec!["r: unchanged at #1 (29 leaves, 1 online inputs)".to_string()]
    );
    assert_eq!(first.store.snapshots("r").unwrap().unwrap(), before);
    assert_eq!(
        fs::read(first.selection_path("r")).unwrap(),
        first_selection,
        "a repeated plan does not rewrite the selection"
    );
}
