//! Check C5 (DESIGN §11.3, "Before phase 2"): the store at scale.
//!
//! An ignored test, run on purpose and in release mode:
//!
//! ```text
//! cargo test --release --bin agm scale -- --ignored --nocapture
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
//! `AGM_SCALE_ONE_WAY=1` the online store is dropped after the export and
//! the site imports from the volume alone, as a deployment flows, so the
//! data is never held three times at once; the second release and the
//! online GC are skipped (R31a). A small file has 1 to `AGM_SCALE_VERSIONS` lines of
//! about 130 bytes (default 300, log-uniform, as in a registry index; 2
//! gives the tiny files of the first C5 run).
//!
//! For the caches (R36): `AGM_SCALE_DB_CACHE_MIB` sets the database page
//! cache of every store the run opens (default 64, `agm --db-cache`), and
//! `AGM_SCALE_NODE_CACHE_MIB`, a comma-separated list (default 64), runs
//! the lookup passes once per node-cache budget. The run reports the
//! served tree's node count and encoded size, which those budgets hold.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use agm_core::store::{Hash, Store};
use agm_import::ImportStore;
use agm_serve::{NodeCache, Response, TreeView};
use agm_src_http::IndexEntry;

use crate::online::{CONFIG_FILE, Online};
use crate::online_cmds::{ExportKind, export, plan};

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
        clippy::cast_precision_loss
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

fn large(n: usize, mib: usize) -> Vec<u8> {
    let seed = Hash::of(&n.to_le_bytes());
    let block = seed.to_hex().into_bytes();
    block
        .iter()
        .copied()
        .cycle()
        .take(mib * 1024 * 1024)
        .collect()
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

/// Times each step, with its own memory peak and what stays after it.
struct Clock(Instant);

impl Clock {
    fn lap(&mut self, step: &str, detail: &str) {
        println!(
            "{step:<34} {:>8.1} s   peak {:>6} MiB   after {:>6} MiB   {detail}",
            self.0.elapsed().as_secs_f64(),
            status_mib("VmHWM:"),
            status_mib("VmRSS:")
        );
        reset_peak();
        self.0 = Instant::now();
    }
}

/// Insert `items` into the online store in batches, and record them in the
/// fetch index.
fn ingest(online: &Online, items: impl Iterator<Item = (String, Vec<u8>)>) {
    let mut index = online.fetch_index("big").unwrap();
    let mut txn = online.store.begin_write().unwrap();
    let mut in_txn = 0;
    for (url, bytes) in items {
        let hash = Hash::of(&bytes);
        txn.insert(&hash, &bytes).unwrap();
        index.insert(IndexEntry {
            url,
            etag: None,
            last_modified: None,
            sha256: hash,
            size: bytes.len() as u64,
        });
        in_txn += 1;
        if in_txn == BATCH {
            txn.commit().unwrap();
            txn = online.store.begin_write().unwrap();
            in_txn = 0;
        }
    }
    txn.commit().unwrap();
    online.save_fetch_index("big", &index).unwrap();
}

fn release(online: &Online, dir: &Path, n: u32, time: &str) -> std::path::PathBuf {
    let built = export(
        online,
        &ExportKind::Channel("weekly".to_string()),
        &dir.join(format!("media-{n}")),
        time,
        0,
    )
    .unwrap();
    assert_eq!(built.len(), 1);
    crate::test_signing::sign(&built[0].path);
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
            .map(|n| (urls[n].clone(), small(n, 0, versions)))
            .chain((0..large_count).map(|n| (urls[files + n].clone(), large(n, large_mib)))),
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

    let first = release(online.as_ref().unwrap(), &dir, 1, "2026-12-07T00:00:00Z");
    clock.lap(
        "export release #1 (full)",
        &format!("{} MiB volume", size_mib(&first)),
    );

    // One-way, as a deployment flows: the site imports after the online
    // store is gone, so the data is never held in three places at once
    // (R31a).
    if one_way {
        drop(online.take());
        fs::remove_dir_all(&online_dir).unwrap();
        clock.lap("drop the online store (one-way)", "");
    }

    let site = dir.join("site");
    crate::site::init(&site, "scale").unwrap();
    crate::test_signing::trust(&site);
    let report = crate::import::run(&first, &site, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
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

    if let Some(online) = &online {
        let step = (1000 / changed.max(1)).max(1);
        ingest(
            online,
            (0..files)
                .step_by(step)
                .map(|n| (urls[n].clone(), small(n, 1, versions))),
        );
        clock.lap("ingest the changed files", &format!("every {step}th file"));
        plan(online, "2026-12-14T00:00:00Z").unwrap();
        clock.lap("plan #2", "");
        let second = release(online, &dir, 2, "2026-12-14T00:00:00Z");
        clock.lap(
            "export release #2 (incremental)",
            &format!("{} MiB volume", size_mib(&second)),
        );
        let report = crate::import::run(&second, &site, true).unwrap();
        assert!(report.ok(), "{:?}", report.notes);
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
    drop(served);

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
    drop(store);

    if let Some(online) = &online {
        let report = crate::online_gc::gc(online, "2026-12-15T00:00:00Z".parse().unwrap()).unwrap();
        clock.lap(
            "online gc",
            &format!("{report:?}").chars().take(60).collect::<String>(),
        );
    }
}
