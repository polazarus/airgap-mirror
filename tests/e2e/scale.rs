//! Check C5 (DESIGN §11.3, "Before phase 2"): the store at scale.
//!
//! An ignored test, run on purpose and in release mode:
//!
//! ```text
//! cargo test --release --test e2e scale -- --ignored --nocapture
//! ```
//!
//! It runs the real pipeline over one `http` repository of `AGM_SCALE_FILES`
//! small files (default 1,000,000, laid out like the cargo sparse index) and
//! `AGM_SCALE_LARGE` large ones of `AGM_SCALE_LARGE_MIB` each (default 64
//! of 8 MiB), and times each step: ingest, plan, a full release, its import,
//! a release changing `AGM_SCALE_CHANGED_PERMILLE` of the small files
//! (default 10, i.e. 1%), its import, lookups, site GC and verify, online
//! GC. Downloads are skipped: blobs go into the online store and the fetch
//! index directly, as `agm sync` would leave them. Peak memory is the
//! process's `VmHWM`, reset before each step; "after" is `VmRSS`. With
//! `AGM_SCALE_ONE_WAY=1` records online GC and then drops the online store
//! after the export, so the site imports after that copy is gone, as a
//! deployment flows; the volume, staging and main store can still coexist.
//! The second release is skipped (R31a). A small file has 1 to `AGM_SCALE_VERSIONS` lines of
//! about 130 bytes (default 300, log-uniform, as in a registry index; 2
//! gives the tiny files of the first C5 run).
//!
//! Large inputs are generated and hashed in 64 KiB chunks, inserted with
//! `WriteTxn::insert_reader`, and removed after insertion. `AGM_SCALE_MEDIA`,
//! for example `iso:bd100`, exports and checks a real transfer volume;
//! `AGM_SCALE_FILES=0` runs the large half without small-file lookups.
//!
//! For the caches (R36): `AGM_SCALE_DB_CACHE_MIB` sets the database page
//! cache of every store the run opens (default 64, `agm --db-cache`), and
//! `AGM_SCALE_NODE_CACHE_MIB`, a comma-separated list (default 64), runs
//! the lookup passes once per node-cache budget. The run reports the
//! served tree's node count and encoded size, which those budgets hold.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use agm_core::store::{Hash, Store};
use agm_export::media::Media;
use agm_import::ImportStore;
use agm_serve::{NodeCache, Response, TreeView};
use agm_src_http::IndexEntry;

use agm_online::config::CONFIG_FILE;
use agm_online::dir::Online;
use agm_online::release::{ExportKind, export, export_to, plan};

const HOST: &str = "index.example";
const BATCH: usize = 20_000;

/// The node count, encoded bytes and largest node of the snapshot `root`'s
/// tree: what a node cache holding all of it needs.
fn tree_size(store: &Store, root: Hash) -> (usize, usize, usize) {
    use agm_core::tree::{EntryKind, Node};
    let text = String::from_utf8(store.get(&root).unwrap().unwrap()).unwrap();
    let tree = agm_core::root::Root::from_cjson(&text).unwrap().tree;
    let (mut nodes, mut bytes, mut largest) = (0, 0, 0);
    let mut stack = vec![tree];
    while let Some(hash) = stack.pop() {
        let blob = store.get(&hash).unwrap().unwrap();
        nodes += 1;
        bytes += blob.len();
        largest = largest.max(blob.len());
        match Node::decode(&blob).unwrap() {
            Node::Directory(entries) => stack.extend(
                entries
                    .into_iter()
                    .filter(|entry| entry.kind == EntryKind::Tree)
                    .map(|entry| entry.hash),
            ),
            Node::Bucket { children, .. } => {
                stack.extend(children.into_iter().map(|child| child.hash));
            }
        }
    }
    (nodes, bytes, largest)
}

fn setting(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// The small file `n` at generation `generation`, about 300 bytes.
/// An index file of one line per version: 1 to about `versions` lines of
/// 130 bytes, log-uniform. With 300, sizes run from 130 bytes to 40 KB and
/// about half are above the store's inline limit, as in a registry index.
fn small(n: usize, generation: u32, versions: usize) -> Vec<u8> {
    let seed = Hash::of(&n.to_le_bytes());
    let fraction = f64::from(u16::from_le_bytes([seed.as_bytes()[0], seed.as_bytes()[1]]))
        / f64::from(u16::MAX);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a test sample's size from a fraction: a few thousand versions, positive"
    )]
    let versions = (versions as f64).powf(fraction) as usize;
    let mut text = String::new();
    for version in 0..versions.max(1) {
        let _ = writeln!(
            text,
            "{{\"name\":\"crate{n:07}\",\"vers\":\"1.{generation}.{version}\",\"deps\":[],\"cksum\":\"{seed}\"}}"
        );
    }
    text.into_bytes()
}

fn small_path(n: usize) -> String {
    let name = format!("crate{n:07}");
    format!("{}/{}/{name}", &name[5..7], &name[7..9])
}

/// A small blob in memory, or a large one streamed from a temporary file.
enum Input {
    Small(Vec<u8>),
    Large {
        path: PathBuf,
        hash: Hash,
        size: u64,
    },
}

/// Make the same repeating bytes as the old in-memory large input, without
/// holding the blob in memory. The file is removed by [`ingest`] after it is
/// inserted into the store.
fn large(dir: &Path, n: usize, mib: usize) -> std::io::Result<Input> {
    let seed = Hash::of(&n.to_le_bytes());
    let block = seed.to_hex().into_bytes();
    let size = mib.checked_mul(1024 * 1024).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "AGM_SCALE_LARGE_MIB is too large",
        )
    })?;
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("large-{n}.bin"));
    let mut file = fs::File::create(&path)?;
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut offset = 0_usize;
    while offset < size {
        let len = (size - offset).min(buffer.len());
        for (index, byte) in buffer[..len].iter_mut().enumerate() {
            *byte = block[(offset + index) % block.len()];
        }
        file.write_all(&buffer[..len])?;
        offset += len;
    }
    drop(file);
    let (hash, size) = Hash::of_reader(fs::File::open(&path)?)?;
    Ok(Input::Large { path, hash, size })
}

/// A field of `/proc/self/status` in MiB: `VmHWM` (the peak) or `VmRSS`.
fn status_mib(field: &str) -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with(field))
                .and_then(|line| line.split_whitespace().nth(1)?.parse::<u64>().ok())
        })
        .map_or(0, |kib| kib / 1024)
}

/// Reset `VmHWM` to the current size, so the next step's peak is its own.
fn reset_peak() {
    let _ = fs::write("/proc/self/clear_refs", "5");
}

fn size_mib(path: &Path) -> u64 {
    fn walk(path: &Path) -> u64 {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return 0;
        };
        if meta.is_dir() {
            fs::read_dir(path).map_or(0, |entries| {
                entries.flatten().map(|entry| walk(&entry.path())).sum()
            })
        } else {
            meta.len()
        }
    }
    walk(path) / (1024 * 1024)
}

/// Times each step, with its own memory peak and what stays after it; for
/// a step that runs in a process of its own (E11), the peak above what the
/// process held when the step began too.
struct Clock(Instant);

impl Clock {
    fn lap(&mut self, step: &str, detail: &str) {
        println!(
            "{step:<34} {:>10.6} s   peak {:>6} MiB   after {:>6} MiB   {detail}",
            self.0.elapsed().as_secs_f64(),
            status_mib("VmHWM:"),
            status_mib("VmRSS:")
        );
        reset_peak();
        self.0 = Instant::now();
    }

    /// [`Self::lap`], with the peak above `start` MiB.
    fn lap_above(&mut self, step: &str, start: u64, detail: &str) {
        let peak = status_mib("VmHWM:");
        self.lap(
            step,
            &format!(
                "{} MiB above its start; {detail}",
                peak.saturating_sub(start)
            ),
        );
    }
}

/// Insert `items` into the online store in batches, and record them in the
/// fetch index.
fn ingest(online: &Online, items: impl Iterator<Item = (String, Input)>) {
    let mut index = online.fetch_index("big");
    let mut txn = online.store.begin_write().unwrap();
    let mut in_txn = 0;
    for (url, input) in items {
        let (hash, size) = match input {
            Input::Small(bytes) => {
                let hash = Hash::of(&bytes);
                txn.insert(&hash, &bytes).unwrap();
                (hash, bytes.len() as u64)
            }
            Input::Large { path, hash, size } => {
                let file = fs::File::open(&path).unwrap_or_else(|error| {
                    panic!("opening large input {}: {error}", path.display())
                });
                txn.insert_reader(&hash, size, file).unwrap();
                fs::remove_file(&path).unwrap_or_else(|error| {
                    panic!("removing large input {}: {error}", path.display())
                });
                (hash, size)
            }
        };
        index.insert(IndexEntry {
            url,
            etag: None,
            last_modified: None,
            sha256: hash,
            size,
        });
        in_txn += 1;
        if in_txn == BATCH {
            txn.commit().unwrap();
            txn = online.store.begin_write().unwrap();
            in_txn = 0;
        }
    }
    txn.commit().unwrap();
    online.save_fetch_index(&mut index).unwrap();
}

fn release(
    online: &Online,
    dir: &Path,
    n: u32,
    time: &str,
    media: Option<Media>,
) -> std::path::PathBuf {
    let built = export_to(
        online,
        &ExportKind::Channel("weekly".to_string()),
        &dir.join(format!("media-{n}")),
        time,
        0,
        media,
    )
    .unwrap();
    if let Some(media) = media {
        for volume in &built {
            agm_export::media::check_written(&volume.path, media).unwrap();
        }
    }
    // This scale run signs and imports one volume. A smaller medium is
    // refused rather than silently importing only the first of several.
    assert_eq!(
        built.len(),
        1,
        "AGM_SCALE_MEDIA must fit the whole release in one volume"
    );
    agm_site::testing::sign(&built[0].path);
    built[0].path.clone()
}

#[test]
#[ignore = "a scale check: run it with --release --ignored --nocapture"]
#[allow(clippy::too_many_lines, reason = "one pipeline, timed step by step")]
fn scale_check() {
    let files = setting("AGM_SCALE_FILES", 1_000_000);
    let large_count = setting("AGM_SCALE_LARGE", 64);
    let large_mib = setting("AGM_SCALE_LARGE_MIB", 8);
    let changed = setting("AGM_SCALE_CHANGED_PERMILLE", 10);
    let versions = setting("AGM_SCALE_VERSIONS", 300);
    let one_way = setting("AGM_SCALE_ONE_WAY", 0) == 1;
    let db_cache = setting("AGM_SCALE_DB_CACHE_MIB", 64);
    let media = std::env::var("AGM_SCALE_MEDIA").ok().map(|text| {
        Media::parse(&text, |size| {
            agm_online::config::parse_size(size).map_err(|error| error.to_string())
        })
        .unwrap_or_else(|error| panic!("AGM_SCALE_MEDIA: {error}"))
    });
    agm_core::store::set_default_cache_bytes(db_cache * 1024 * 1024);
    let node_budgets: Vec<usize> = std::env::var("AGM_SCALE_NODE_CACHE_MIB")
        .unwrap_or_else(|_| "64".to_string())
        .split(',')
        .map(|mib| {
            mib.trim()
                .parse()
                .expect("AGM_SCALE_NODE_CACHE_MIB: MiB, comma-separated")
        })
        .collect();
    let dir = agm_testutil::TestDir::new("scale");
    println!(
        "C5: {files} small files, {large_count} x {large_mib} MiB large, {changed}\u{2030} changed, \
         {db_cache} MiB database cache, node caches {node_budgets:?} MiB"
    );

    reset_peak();
    let mut clock = Clock(Instant::now());
    let urls: Vec<String> = (0..files)
        .map(|n| format!("https://{HOST}/{}", small_path(n)))
        .chain((0..large_count).map(|n| format!("https://static.example/large-{n}.bin")))
        .collect();
    let online_dir = dir.join("online");
    let input_dir = dir.join("large-inputs");
    fs::create_dir_all(&online_dir).unwrap();
    let mut config = String::from("[repository.big]\nkind = \"http\"\nurls = [\n");
    for url in &urls {
        writeln!(config, "\"{url}\",").unwrap();
    }
    config.push_str(
        "]\n\n[channel.weekly]\ncadence = \"weekly\"\noverlap = 1\nseed = \"quarterly\"\n",
    );
    fs::write(online_dir.join(CONFIG_FILE), config).unwrap();
    let mut online = Some(Online::open(&online_dir).unwrap());
    clock.lap("config with every URL, parsed", "");

    ingest(
        online.as_ref().unwrap(),
        (0..files)
            .map(|n| (urls[n].clone(), Input::Small(small(n, 0, versions))))
            .chain((0..large_count).map(|n| {
                let input = large(&input_dir, n, large_mib)
                    .unwrap_or_else(|error| panic!("generating large input {n}: {error}"));
                (urls[files + n].clone(), input)
            })),
    );
    clock.lap(
        "ingest into the online store",
        &format!("{} MiB online", size_mib(&online_dir)),
    );

    let lines = plan(online.as_ref().unwrap(), "2026-12-07T00:00:00Z").unwrap();
    clock.lap(
        "plan #1",
        &lines.join("; ")[..24.min(lines.join("; ").len())],
    );

    let first = release(
        online.as_ref().unwrap(),
        &dir,
        1,
        "2026-12-07T00:00:00Z",
        media,
    );
    clock.lap(
        "export release #1 (full)",
        &format!("{} MiB volume", size_mib(&first)),
    );

    // One-way, as a deployment flows: the site imports after the online
    // store is gone. The volume, staging and main-store copies can still
    // coexist, but the online store is not a third copy (R31a, R40).
    if one_way {
        if let Some(online) = &online {
            let report =
                agm_online::gc::gc(online, "2026-12-15T00:00:00Z".parse().unwrap()).unwrap();
            clock.lap(
                "online gc (before one-way import)",
                &format!("{report:?}").chars().take(60).collect::<String>(),
            );
        }
        drop(online.take());
        fs::remove_dir_all(&online_dir).unwrap();
        clock.lap("drop the online store (one-way)", "");
    }

    let site = dir.join("site");
    agm_site::site::init(&site, "scale").unwrap();
    agm_site::testing::trust(&site);
    let report = agm_site::import::run(&first, &site, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    end_import(&site);
    assert_complete(&site);
    if let Some(online) = &online {
        println!("  online store: {:?}", online.store.space().unwrap());
    }
    println!(
        "  site store:   {:?}",
        ImportStore::open(&site).unwrap().store().space().unwrap()
    );
    let parts: Vec<String> = fs::read_dir(&site)
        .unwrap()
        .flatten()
        .map(|entry| {
            format!(
                "{} {}",
                entry.file_name().to_string_lossy(),
                size_mib(&entry.path())
            )
        })
        .collect();
    clock.lap(
        "import release #1",
        &format!("{} MiB site ({})", size_mib(&site), parts.join(", ")),
    );
    fs::remove_dir_all(&first).unwrap();

    if files > 0
        && let Some(online) = &online
    {
        let step = (1000 / changed.max(1)).max(1);
        ingest(
            online,
            (0..files)
                .step_by(step)
                .map(|n| (urls[n].clone(), Input::Small(small(n, 1, versions)))),
        );
        clock.lap("ingest the changed files", &format!("every {step}th file"));
        plan(online, "2026-12-14T00:00:00Z").unwrap();
        clock.lap("plan #2", "");
        let second = release(online, &dir, 2, "2026-12-14T00:00:00Z", media);
        clock.lap(
            "export release #2 (incremental)",
            &format!("{} MiB volume", size_mib(&second)),
        );
        let report = agm_site::import::run(&second, &site, true).unwrap();
        assert!(report.ok(), "{:?}", report.notes);
        end_import(&site);
        assert_complete(&site);
        clock.lap("import release #2", "");
    }

    let store = ImportStore::open(&site).unwrap();
    let live = store.state("big").unwrap().unwrap();
    let root = live.live.unwrap();
    drop(store);
    let served = Arc::new(Store::open(&site.join("store")).unwrap());
    let (nodes, bytes, largest) = tree_size(&served, root);
    clock.lap(
        "served tree",
        &format!(
            "{nodes} nodes, {} MiB encoded, largest {largest} bytes",
            bytes / (1024 * 1024)
        ),
    );
    let lookups = 100_000.min(files);
    if lookups > 0 {
        for budget in &node_budgets {
            let view = TreeView::open(Arc::clone(&served), root)
                .unwrap()
                .with_cache(Arc::new(NodeCache::new(budget * 1024 * 1024)));
            for pass in ["cold", "warm"] {
                let started = Instant::now();
                for i in 0..lookups {
                    let n = (i * 7919) % files;
                    assert!(matches!(
                        view.lookup(HOST, &small_path(n)).unwrap(),
                        Response::File { .. }
                    ));
                }
                #[allow(clippy::cast_precision_loss, reason = "a rate for a report")]
                let micros = started.elapsed().as_secs_f64() * 1e6 / lookups as f64;
                clock.lap(
                    &format!("{lookups} lookups, {pass}, {budget} MiB node cache"),
                    &format!("{micros:.1} µs each"),
                );
            }
        }
    }
    drop(served);

    let store = ImportStore::open(&site).unwrap();
    let gc = store.gc().unwrap();
    clock.lap(
        "site gc",
        &format!("{gc:?}").chars().take(60).collect::<String>(),
    );
    let verified = store.verify().unwrap();
    assert!(verified.ok(), "{verified:?}");
    clock.lap(
        "site verify",
        &format!("{verified:?}").chars().take(60).collect::<String>(),
    );
    drop(store);

    if let Some(online) = &online {
        let report = agm_online::gc::gc(online, "2026-12-15T00:00:00Z".parse().unwrap()).unwrap();
        clock.lap(
            "online gc",
            &format!("{report:?}").chars().take(60).collect::<String>(),
        );
    }
}

/// Assert that a full import arrived whole: payload holes are not an
/// acceptable result for these scale checks.
fn assert_complete(site: &Path) {
    let store = ImportStore::open(site).unwrap();
    let state = store.state("big").unwrap().unwrap();
    assert!(
        state.missing.is_empty(),
        "payload holes after import: {:?}",
        state.missing
    );
}

/// A fake upstream: a body per URL, `404` for the rest, and the URLs
/// asked for.
#[derive(Default)]
struct Files {
    files: std::collections::BTreeMap<String, Vec<u8>>,
    asked: std::sync::Mutex<Vec<String>>,
}

impl agm_src_http::Fetcher for Files {
    fn get(
        &self,
        spec: &agm_src_http::FetchSpec,
    ) -> impl Future<
        Output = Result<
            (agm_src_http::Headers, agm_src_http::BoxBody<'_>),
            agm_src_http::FetchError,
        >,
    > {
        self.asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(spec.url.clone());
        let body = self.files.get(&spec.url).cloned();
        let headers = agm_src_http::Headers {
            etag: None,
            last_modified: None,
            content_length: body.as_ref().map(|body| body.len() as u64),
            range_start: None,
            status: if body.is_some() { 200 } else { 404 },
            extra: BTreeMap::default(),
        };
        std::future::ready(Ok((
            headers,
            Box::pin(agm_src_http::ReadBody(std::io::Cursor::new(
                body.unwrap_or_default(),
            ))) as agm_src_http::BoxBody<'_>,
        )))
    }
}

/// B9: the shrunk Debian suites (`crate::shrunk`) sync as the real
/// ones do, at the real count: the same indexes, every package, each
/// `pool/` file a minimal `.deb` the view lacks; `InRelease` verifies
/// against the test key. A test build makes the 107,603 stanzas' `.deb`
/// files in minutes, a release build in seconds, so it runs as
/// `scale_check` does: `cargo test --release --test e2e
/// the_shrunk_suites -- --ignored`, with `AGM_APT_FIXTURES`.
#[test]
#[ignore = "a scale test: run it in release, with AGM_APT_FIXTURES"]
fn the_shrunk_suites_sync_at_the_real_count() {
    let Some(cache) = std::env::var_os("AGM_APT_FIXTURES") else {
        eprintln!("skipped: AGM_APT_FIXTURES names no cache (tests/fixtures/fetch.sh)");
        return;
    };
    let cache = std::path::PathBuf::from(cache);
    let dir = agm_testutil::TestDir::new("apt-shrunk");
    let key = agm_sign::SigningKey::generate("Shrunk archive <test@example.org>").unwrap();
    fs::write(dir.join("keyring.asc"), key.certificate_armored().unwrap()).unwrap();
    let sign = |text: &str| -> Result<(String, Vec<u8>), String> {
        Ok((
            key.sign_cleartext(text)
                .map_err(|error| error.to_string())?,
            key.sign_detached(text.as_bytes())
                .map_err(|error| error.to_string())?,
        ))
    };
    let mut archive = Files::default();
    let mut debs = 0;
    for (url, local, suite) in [
        ("https://deb.debian.org/debian", "debian", "trixie"),
        (
            "https://deb.debian.org/debian-security",
            "debian-security",
            "trixie-security",
        ),
    ] {
        let shrunk =
            crate::shrunk::shrink(&cache.join(local).join("dists").join(suite), suite, &sign)
                .unwrap();
        assert_eq!(
            shrunk.listed + 3 + shrunk.debs,
            shrunk.files.len(),
            "{suite}"
        );
        debs += shrunk.debs;
        eprintln!(
            "{suite}: {} stanzas, {} .deb files, {} bytes in all",
            shrunk.stanzas,
            shrunk.debs,
            shrunk.files.values().map(Vec::len).sum::<usize>()
        );
        for (path, bytes) in shrunk.files {
            archive.files.insert(format!("{url}/{path}"), bytes);
        }
    }
    fs::write(
        dir.join(CONFIG_FILE),
        "[repository.full]\nkind = \"apt\"\nmode = \"full\"\narchives = [\n\
         { url = \"https://deb.debian.org/debian\", suites = [\"trixie\"] },\n\
         { url = \"https://deb.debian.org/debian-security\", suites = [\"trixie-security\"] },\n\
         ]\ncomponents = [\"main\"]\narch = [\"amd64\"]\n\
         indexes = [\"icons\", \"installer\"]\nkeyring = \"keyring.asc\"\n",
    )
    .unwrap();
    let online = Online::open(&dir).unwrap();
    let full = online.config.repositories["full"].apt().unwrap().clone();
    let engine = agm_fetch::Engine::new(archive).unwrap();
    let pending = agm_online::apt::metadata(&online, "full", &[&full], &engine).unwrap();
    let report = pending.report();
    assert_eq!(report.failed, Vec::<String>::new());
    let view = &report.views[0];
    // The real suites give 71,531 packages, and 61 indexes without
    // `sources` (the real sync test, metadata pinned 2026-12-14): the
    // shrunk suite makes no source file.
    assert_eq!((view.suites, view.indexes), (2, 61), "{}", view.summary());
    assert_eq!(view.packages, 71_531, "{}", view.summary());
    // The installer's `.udeb` files are made too, and not counted.
    assert!(debs as u64 > view.packages, "{debs}");
    let (bytes, missing) = pending.missing(&online).unwrap();
    // Counted once per SHA-256: a version both suites list is one file.
    assert!(
        missing <= view.packages && missing * 100 > view.packages * 95,
        "{missing}"
    );
    assert!(bytes < 100 * view.packages * 10, "{bytes}");
    assert!(
        !engine
            .fetcher()
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|url| url.contains("/pool/"))
    );
    eprintln!(
        "shrunk: {}; the data phase would fetch {missing} files, {bytes} bytes",
        view.summary()
    );
}

/// B11: the shrunk Debian suite (B9) through the whole pipeline at the
/// real package count, timed step by step beside C5: sync, plan, export,
/// import, lookups, site GC and verify; the space each copy takes. Needs
/// `AGM_APT_FIXTURES`; run it as `scale_check`:
///
/// ```text
/// cargo test --release --test e2e shrunk_suite_pipeline -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a scale check: run it with --release --ignored --nocapture"]
#[allow(clippy::too_many_lines, reason = "one pipeline, timed step by step")]
fn shrunk_suite_pipeline() {
    let Some(cache) = std::env::var_os("AGM_APT_FIXTURES") else {
        eprintln!("skipped: AGM_APT_FIXTURES names no cache (tests/fixtures/fetch.sh)");
        return;
    };
    let cache = std::path::PathBuf::from(cache);
    let dir = agm_testutil::TestDir::new("scale-apt");
    let mut clock = Clock(Instant::now());
    reset_peak();

    let key = agm_sign::SigningKey::generate("Shrunk archive <test@example.org>").unwrap();
    fs::write(dir.join("keyring.asc"), key.certificate_armored().unwrap()).unwrap();
    let sign = |text: &str| -> Result<(String, Vec<u8>), String> {
        Ok((
            key.sign_cleartext(text)
                .map_err(|error| error.to_string())?,
            key.sign_detached(text.as_bytes())
                .map_err(|error| error.to_string())?,
        ))
    };
    let mut files = std::collections::BTreeMap::new();
    let mut debs = 0;
    for (url, local, suite) in [
        ("https://deb.debian.org/debian", "debian", "trixie"),
        (
            "https://deb.debian.org/debian-security",
            "debian-security",
            "trixie-security",
        ),
    ] {
        let shrunk =
            crate::shrunk::shrink(&cache.join(local).join("dists").join(suite), suite, &sign)
                .unwrap();
        debs += shrunk.debs;
        for (path, bytes) in shrunk.files {
            files.insert(format!("{url}/{path}"), bytes);
        }
    }
    let upstream: usize = files.values().map(Vec::len).sum();
    clock.lap(
        "shrink",
        &format!(
            "{} files, {debs} .deb, {} MiB",
            files.len(),
            upstream / (1024 * 1024)
        ),
    );

    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        format!(
            "[repository.debian]\nkind = \"apt\"\nmode = \"full\"\narchives = [\n\
             {{ url = \"https://deb.debian.org/debian\", suites = [\"trixie\"] }},\n\
             {{ url = \"https://deb.debian.org/debian-security\", suites = [\"trixie-security\"] }},\n\
             ]\ncomponents = [\"main\"]\narch = [\"amd64\"]\nindexes = [\"icons\", \"installer\"]\n\
             keyring = \"{}\"\n\n\
             [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n",
            dir.join("keyring.asc").display()
        ),
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let time = "2026-12-14T00:00:00Z";
    let report = agm_online::sync::sync(
        &online,
        time.parse().unwrap(),
        &agm_fetch::Engine::new(Files {
            files,
            asked: std::sync::Mutex::default(),
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(report.failed, Vec::<String>::new());
    clock.lap(
        "sync (metadata and data)",
        &format!("{} fetched", report.fetched),
    );
    let lines = plan(&online, time).unwrap();
    assert!(lines[0].starts_with("debian: #1 "), "{lines:?}");
    clock.lap("plan", &lines[0]);
    let online_mib = size_mib(&online_dir);
    let volume = release(&online, &dir, 1, time, None);
    clock.lap(
        "export, full release",
        &format!("volume {} MiB", size_mib(&volume)),
    );

    let site = dir.join("site");
    agm_site::site::init(&site, "site").unwrap();
    agm_site::testing::trust(&site);
    ImportStore::open(&site)
        .unwrap()
        .set_structural_missing("debian", &[])
        .unwrap();
    let imported = agm_site::import::run(&volume, &site, true).unwrap();
    assert!(imported.ok(), "{:?}", imported.notes);
    end_import(&site);
    clock.lap(
        "import, full release",
        &format!("site {} MiB", size_mib(&site)),
    );

    // Every `.deb` the security suite's `Packages` names, looked up as a
    // client asks for it.
    let (view, _, _) = agm_site::site::open_site(&site).unwrap();
    let packages = agm_src_apt::decompress(
        "Packages.xz",
        &fs::read(
            cache.join("debian-security/dists/trixie-security/main/binary-amd64/Packages.xz"),
        )
        .unwrap(),
        agm_src_apt::MAX_INDEX,
    )
    .unwrap();
    let entries = agm_src_apt::parse_packages(std::str::from_utf8(&packages).unwrap()).unwrap();
    let start = Instant::now();
    for entry in &entries {
        let answer = agm_serve::Lookup::lookup(
            &view,
            "deb.debian.org",
            &format!("/debian-security/{}", entry.filename),
        )
        .unwrap();
        assert!(
            matches!(answer, Response::File { .. }),
            "{}",
            entry.filename
        );
    }
    let per = start.elapsed() / u32::try_from(entries.len()).unwrap();
    drop(view);
    clock.lap("lookups", &format!("{} .deb, {per:?} each", entries.len()));

    let store = ImportStore::open(&site).unwrap();
    let gc = store.gc().unwrap();
    clock.lap(
        "site gc",
        &format!("{gc:?}").chars().take(60).collect::<String>(),
    );
    let verified = store.verify().unwrap();
    clock.lap(
        "site verify",
        &format!("{verified:?}").chars().take(60).collect::<String>(),
    );
    println!(
        "space: upstream {} MiB, online {online_mib} MiB, volume {} MiB, site {} MiB \
         (store {}, staging {})",
        upstream / (1024 * 1024),
        size_mib(&volume),
        size_mib(&site),
        size_mib(&site.join(agm_import::import::STORE_DIR)),
        size_mib(&site.join(agm_import::import::STAGING_DIR)),
    );
}

/// End the import run as `agm import` does, and check that staging holds
/// no blob afterwards: every volume applied (protocol §6.3 step 8, R64).
fn end_import(site: &Path) {
    agm_site::import::end_run(
        site,
        jiff::Timestamp::now(),
        jiff::SignedDuration::from_hours(90 * 24),
        true,
    )
    .unwrap();
    let store = ImportStore::open(site).unwrap();
    assert_eq!(store.staged_volumes().unwrap(), Vec::new());
    assert_eq!(store.staged_count().unwrap(), 0, "staging holds no blob");
}

/// A stand-in `.crate`: a gzipped tar of one `Cargo.toml` naming the
/// version, about 150 bytes (E8).
fn minimal_crate(name: &str, version: &str) -> Vec<u8> {
    let manifest = format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n");
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_size(manifest.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_data(
            &mut header,
            format!("{name}-{version}/Cargo.toml"),
            manifest.as_bytes(),
        )
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

/// A crates.io dump of `crates`, in the dump's layout, with the tables the
/// popularity list reads: each version's size, and its recent downloads
/// counted on the window's last day (E8).
fn sampled_dump(
    list: &agm_src_cargo::popularity::Popularity,
    crates: &[&agm_src_cargo::popularity::CratePopularity],
) -> Vec<u8> {
    let mut crates_csv = "id,name\n".to_string();
    let mut versions_csv = "crate_id,crate_size,id,num\n".to_string();
    let mut daily_csv = "date,downloads,version_id\n".to_string();
    let mut version_id = 0;
    for (at, krate) in crates.iter().enumerate() {
        let id = at + 1;
        writeln!(crates_csv, "{id},{}", krate.name).unwrap();
        for version in &krate.versions {
            version_id += 1;
            writeln!(
                versions_csv,
                "{id},{},{version_id},{}",
                version.size, version.num
            )
            .unwrap();
            if version.recent > 0 {
                writeln!(
                    daily_csv,
                    "{},{},{version_id}",
                    list.last_day, version.recent
                )
                .unwrap();
            }
        }
    }
    let metadata = format!("{{\"timestamp\": \"{}\"}}", list.dump);
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    for (name, text) in [
        ("metadata.json", metadata),
        ("data/crates.csv", crates_csv),
        ("data/versions.csv", versions_csv),
        ("data/version_downloads.csv", daily_csv),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("dump/{name}"), text.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// The sample of E8: one crate in `sample` of the popularity list `blob`,
/// each with its real index file from the clone `index_dir`, every
/// `.crate` a minimal one and every `cksum` rewritten to it, and a dump of
/// the sampled crates; the upstream's files, and a line saying what they
/// are.
fn cargo_sample(
    index_dir: &Path,
    blob: &Path,
    sample: usize,
) -> (std::collections::BTreeMap<String, Vec<u8>>, String) {
    let list = agm_src_cargo::popularity::Popularity::parse(&fs::read(blob).unwrap()).unwrap();
    let sampled: Vec<_> = list.crates.iter().step_by(sample).collect();
    let mut files = std::collections::BTreeMap::new();
    let (mut index_bytes, mut versions, mut absent, mut yanked, mut no_url) = (0, 0, 0, 0, 0);
    for krate in &sampled {
        let path = agm_src_cargo::index_path(&krate.name).unwrap();
        let Ok(text) = fs::read_to_string(index_dir.join(&path)) else {
            absent += 1;
            continue;
        };
        let entries = agm_src_cargo::parse_index_file(&text).unwrap();
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        assert_eq!(lines.len(), entries.len(), "{path}");
        let mut rewritten = String::with_capacity(text.len());
        for (line, entry) in lines.iter().zip(&entries) {
            let Ok(url) =
                agm_src_cargo::crate_url(&entry.name, &entry.version, "https://static.crates.io")
            else {
                // No `.crate` URL carries it: the sync leaves it out.
                no_url += 1;
                rewritten.push_str(line);
                rewritten.push('\n');
                continue;
            };
            let bytes = minimal_crate(&entry.name, &entry.version);
            let cksum = Hash::of(&bytes).to_hex();
            let old = format!("\"cksum\":\"{}\"", entry.checksum);
            assert_eq!(line.matches(&old).count(), 1, "{path}: {line}");
            rewritten.push_str(&line.replace(&old, &format!("\"cksum\":\"{cksum}\"")));
            rewritten.push('\n');
            yanked += usize::from(entry.yanked);
            files.insert(url, bytes);
        }
        versions += entries.len();
        index_bytes += rewritten.len();
        files.insert(
            format!("https://index.crates.io/{path}"),
            rewritten.into_bytes(),
        );
    }
    files.insert(
        "https://index.crates.io/config.json".to_string(),
        crate::cargo::cargo_fixture("config.json"),
    );
    files.insert(
        "https://static.crates.io/db-dump.tar.gz".to_string(),
        sampled_dump(&list, &sampled),
    );
    let upstream: usize = files.values().map(Vec::len).sum();
    let line = format!(
        "1 in {sample}: {} crates ({absent} without an index file), {versions} versions \
         ({yanked} yanked, {no_url} without a URL), index {} MiB, upstream {} MiB",
        sampled.len(),
        index_bytes / (1024 * 1024),
        upstream / (1024 * 1024)
    );
    (files, line)
}

/// The reference time of every step of [`cargo_full_pipeline`].
const CARGO_TIME: &str = "2026-12-17T04:00:00Z";

/// E8: a full cargo mirror (`mode = "full"`, decision 36) at scale, without
/// its data, as B11 did for apt (decision 28): one crate in
/// `AGM_CARGO_SAMPLE` (20 by default) of the popularity list
/// `AGM_POPULARITY` (a `cargo-popularity/1` blob of a real dump), each with
/// its real index file from the clone of the index `AGM_CRATES_INDEX`
/// ([`cargo_sample`]); synced, planned, exported and imported, each step
/// timed with its memory peak, and the space each copy takes.
///
/// Each step runs in a process of its own (E11), [`cargo_full_step`] run
/// again from this test binary, so its peak is its own and not what an
/// earlier step left: the sync refused for space, the sync, a second sync
/// of the same upstream (R72), the plan, the export and the import. The
/// syncs build the sample first, and give their peak above it.
///
/// ```text
/// AGM_CRATES_INDEX=<clone> AGM_POPULARITY=<blob> \
///   cargo test --release --test e2e cargo_full_pipeline -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a scale check: run it with --release --ignored --nocapture"]
fn cargo_full_pipeline() {
    if std::env::var_os("AGM_CRATES_INDEX").is_none()
        || std::env::var_os("AGM_POPULARITY").is_none()
    {
        eprintln!("skipped: AGM_CRATES_INDEX and AGM_POPULARITY name the index and the list");
        return;
    }
    let dir = agm_testutil::TestDir::new("scale-cargo");
    for step in ["refused", "sync", "again", "plan", "export", "import"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "scale::cargo_full_step",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("AGM_CARGO_STEP", step)
            .env("AGM_CARGO_DIR", dir.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "step {step}:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // The step's own lines, without the test harness's.
        for line in stdout.lines() {
            if !(line.is_empty() || line.starts_with("running ") || line.starts_with("test ")) {
                println!("{line}");
            }
        }
    }
    let online = Online::open(&dir.join("online")).unwrap();
    let root = online
        .store
        .snapshots("crates")
        .unwrap()
        .unwrap()
        .latest()
        .unwrap()
        .root;
    let (nodes, node_bytes, largest) = tree_size(&online.store, root);
    println!(
        "tree: {nodes} nodes, {} MiB, largest {largest} bytes",
        node_bytes / (1024 * 1024)
    );
    let volume = fs::read_to_string(dir.join("volume")).unwrap();
    println!(
        "space: online {} MiB, volume {} MiB, site {} MiB",
        size_mib(&dir.join("online")),
        size_mib(Path::new(&volume)),
        size_mib(&dir.join("site")),
    );
}

/// The sync steps of [`cargo_full_step`]: refused for space, the sync,
/// and the second sync.
fn cargo_sync_step(step: &str, online_dir: &Path, clock: &mut Clock) {
    let index_dir = std::path::PathBuf::from(std::env::var_os("AGM_CRATES_INDEX").unwrap());
    let blob = std::path::PathBuf::from(std::env::var_os("AGM_POPULARITY").unwrap());
    let sample = setting("AGM_CARGO_SAMPLE", 20).max(1);
    let (files, line) = cargo_sample(&index_dir, &blob, sample);
    clock.lap("sample", &line);
    let start = status_mib("VmRSS:");
    fs::create_dir_all(online_dir).unwrap();
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates]\nkind = \"cargo\"\nmode = \"full\"\n\n\
         [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n",
    )
    .unwrap();
    let online = Online::open(online_dir).unwrap();
    let engine = agm_fetch::Engine::new(Files {
        files,
        asked: std::sync::Mutex::default(),
    })
    .unwrap();
    let time = CARGO_TIME.parse().unwrap();
    if step == "refused" {
        // The space check counts the real `.crate` sizes from the
        // dump: refused on this machine before any `.crate` is
        // asked.
        let refused = agm_online::sync::sync_within(&online, time, &engine, |_| Ok(1 << 30))
            .expect_err("the sample's real sizes do not fit in 1 GiB");
        clock.lap_above("sync refused (1 GiB free)", start, &refused.to_string());
    } else {
        // Let through, as the stand-ins are small.
        let mut before = Vec::new();
        online
            .fetch_index("crates")
            .write_lines(&mut before)
            .unwrap();
        let report =
            agm_online::sync::sync_within(&online, time, &engine, |_| Ok(u64::MAX)).unwrap();
        assert_eq!(report.failed, Vec::<String>::new());
        if step == "again" {
            // The stand-ins send no validators, so the index files
            // are fetched again, the same bytes: nothing changes.
            let mut after = Vec::new();
            online
                .fetch_index("crates")
                .write_lines(&mut after)
                .unwrap();
            assert!(before == after, "the second sync changed the fetch index");
        }
        clock.lap_above(
            if step == "again" {
                "sync again"
            } else {
                "sync (metadata and data)"
            },
            start,
            &format!(
                "{} fetched, {} unchanged; {:?}",
                report.fetched, report.unchanged, report.notes
            ),
        );
    }
}

/// One step of [`cargo_full_pipeline`], named by `AGM_CARGO_STEP`, over
/// the directory `AGM_CARGO_DIR`; nothing without them.
#[test]
#[ignore = "one step of cargo_full_pipeline, which runs it"]
fn cargo_full_step() {
    let (Ok(step), Some(dir)) = (
        std::env::var("AGM_CARGO_STEP"),
        std::env::var_os("AGM_CARGO_DIR"),
    ) else {
        return;
    };
    // Ends the harness's `test … ` line, which the step's first line would
    // otherwise continue.
    println!();
    let dir = std::path::PathBuf::from(dir);
    let online_dir = dir.join("online");
    let mut clock = Clock(Instant::now());
    reset_peak();
    match step.as_str() {
        "refused" | "sync" | "again" => cargo_sync_step(&step, &online_dir, &mut clock),
        "plan" => {
            let online = Online::open(&online_dir).unwrap();
            let lines = plan(&online, CARGO_TIME).unwrap();
            assert!(lines[0].starts_with("crates: #1 "), "{lines:?}");
            clock.lap("plan", &lines[0]);
        }
        "export" => {
            let online = Online::open(&online_dir).unwrap();
            let built = export(
                &online,
                &ExportKind::Channel("weekly".to_string()),
                &dir.join("media-1"),
                CARGO_TIME,
                0,
            )
            .unwrap();
            assert_eq!(built.len(), 1);
            let volume = &built[0].path;
            fs::write(dir.join("volume"), volume.to_str().unwrap()).unwrap();
            clock.lap(
                "export, full release",
                &format!("volume {} MiB", size_mib(volume)),
            );
        }
        "import" => {
            let volume = std::path::PathBuf::from(fs::read_to_string(dir.join("volume")).unwrap());
            let site = dir.join("site");
            // Signed here: the test key is made once per process.
            agm_site::testing::sign(&volume);
            agm_site::site::init(&site, "site").unwrap();
            agm_site::testing::trust(&site);
            ImportStore::open(&site)
                .unwrap()
                .set_structural_missing("crates", &[])
                .unwrap();
            let imported = agm_site::import::run(&volume, &site, true).unwrap();
            assert!(imported.ok(), "{:?}", imported.notes);
            end_import(&site);
            clock.lap(
                "import, full release",
                &format!("site {} MiB", size_mib(&site)),
            );
        }
        other => panic!("no step {other}"),
    }
}
