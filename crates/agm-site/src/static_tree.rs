//! `agm static`: what `agm serve` answers, as plain files (proposal §5, A12).
//!
//! ```text
//! DIR/
//!   current -> g000042        switched last, atomically; current.txt too
//!   pool/<hh>/<hex>           each blob once; the generations link to it
//!   g000042/
//!     .agm/generation.json    static-tree/1: the generation, and the live
//!                             root and overlay of each repository
//!     .agm/hosts.txt          the host names served
//!     .agm/http-hosts.txt     those an apt repository serves, which a
//!                             web server answers on plain HTTP too
//!     .agm/holes.txt          <host>/<path> of each hole: answered 410
//!     .agm/types.txt          <host>/<path> <content-type>, where a tree
//!                             node attribute sets it
//!     .agm/blobs.txt          the hashes the generation links, for pool GC
//!     <host>/<path>           the files
//!     <host>/<dir>/.agm-index the `.` entry of a directory URL
//! ```
//!
//! The tree is built from the same state `agm serve` reads: each
//! repository's live root, its missing set and its overlay, in repository
//! order, the first repository to answer a path winning, as in
//! [`agm_serve::SiteView`]. Filtered paths hold the overlay's files only,
//! and `.agm-` names of a snapshot are never written. Then, for a kind with
//! a grace period (apt), the `pool/` files of its other kept roots that no
//! live snapshot answers, newest root first (protocol §12): extra files a
//! client reaches only from older lists.
//!
//! A new generation is written beside the old ones, then `current` is
//! switched to it with a rename, so a web server reading through
//! `current` sees one generation or the other. The `keep` newest
//! generations stay; older ones and the pool files no kept generation
//! links are removed.
//!
//! Files are hard links into `pool/` by default, so a generation shares
//! the unchanged files of the one before it and the tree must be read-only
//! for the web server. With [`Link::Copy`] each file is a copy, made with
//! `std::fs::copy`, which clones the blocks where the file system can
//! (`copy_file_range`, on btrfs or XFS).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::cjson;
use agm_core::root::{Kind, Root};
use agm_core::store::{Hash, Store};
use agm_core::tree::{Attr, EntryKind, Node};
use agm_import::ImportStore;
use agm_serve::is_filtered_names;

/// The format tag of `.agm/generation.json`.
pub const FORMAT: &str = "static-tree/1";

/// The name a directory URL's `.` entry is written under.
pub const INDEX_NAME: &str = ".agm-index";

/// How a generation's files refer to the pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    /// A hard link: no second copy; pool and tree on one file system.
    Hardlink,
    /// A copy, cloned where the file system can.
    Copy,
}

/// What one run wrote.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Written {
    /// The generation number.
    pub generation: u64,
    /// Files in the generation.
    pub files: u64,
    /// Holes listed.
    pub holes: u64,
    /// Blobs added to the pool.
    pub pooled: u64,
    /// Generations removed.
    pub removed: u64,
}

impl Written {
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "static: generation {}, {} files, {} holes, {} new blobs in the pool, {} old generations removed",
            self.generation, self.files, self.holes, self.pooled, self.removed
        )
    }
}

/// One served file: the blob and the content type its node sets.
struct Served {
    hash: Hash,
    content_type: Option<String>,
}

/// Every answer of one site, by `<host>/<path>`: a file, or a hole.
#[derive(Default)]
struct Answers {
    files: BTreeMap<String, Served>,
    holes: BTreeSet<String>,
    /// Directories, which a web server redirects to their URL with a `/`
    /// as `agm serve` does, even when no file below them is written (all
    /// holes, for instance).
    dirs: BTreeSet<String>,
    /// The hosts an apt repository serves: answered on plain HTTP too
    /// (decision 33).
    http_hosts: BTreeSet<String>,
}

impl Answers {
    /// Whether an earlier repository already answers `path`.
    fn claimed(&self, path: &str) -> bool {
        self.files.contains_key(path) || self.holes.contains(path)
    }
}

/// Write the next generation of the static tree of the site at
/// `store_dir` into `to`, switch `current` to it, and keep the `keep`
/// newest generations.
///
/// # Errors
/// Returns [`Error::StaticTree`](crate::Error::StaticTree) when the site cannot be read, no
/// repository is live, or a file cannot be written.
pub fn write(
    store_dir: &Path,
    to: &Path,
    link: Link,
    keep: usize,
) -> Result<Written, crate::Error> {
    write_text(store_dir, to, link, keep).map_err(crate::Error::StaticTree)
}

/// [`write`], its errors as text.
fn write_text(store_dir: &Path, to: &Path, link: Link, keep: usize) -> Result<Written, String> {
    let site = ImportStore::open(store_dir).map_err(|error| error.to_string())?;
    let store = site.store();
    let mut answers = Answers::default();
    let mut live = BTreeMap::new();
    let mut grace = Vec::new();
    for repository in site.repositories().map_err(|error| error.to_string())? {
        let Some(state) = site.state(&repository).map_err(|error| error.to_string())? else {
            continue;
        };
        let Some(root) = state.live else {
            continue;
        };
        let missing: BTreeSet<Hash> = state.missing.iter().copied().collect();
        collect(
            store,
            &repository,
            root,
            state.overlay,
            &missing,
            &mut answers,
        )?;
        let kept: Vec<Hash> = state
            .keep
            .iter()
            .copied()
            .filter(|kept| *kept != root)
            .collect();
        grace.push((repository.clone(), kept, missing));
        live.insert(repository, (root, state.overlay));
    }
    for (repository, kept, missing) in &grace {
        collect_grace(store, repository, kept, missing, &mut answers)?;
    }
    if live.is_empty() {
        return Err("no repository has a live snapshot; import a volume first".to_string());
    }

    fs::create_dir_all(to.join("pool")).map_err(|error| io(to, &error))?;
    let generation = generations(to)?.last().map_or(1, |last| last + 1);
    let name = generation_name(generation);
    let dir = to.join(&name);
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|error| io(&dir, &error))?;
    }
    let mut written = Written {
        generation,
        ..Written::default()
    };
    let mut blobs = BTreeSet::new();
    for (path, served) in &answers.files {
        let pooled = pool_path(to, &served.hash);
        if !pooled.exists() {
            add_to_pool(store, &served.hash, &pooled)?;
            written.pooled += 1;
        }
        let target = dir.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| io(parent, &error))?;
        }
        match link {
            Link::Hardlink => {
                fs::hard_link(&pooled, &target).map_err(|error| io(&target, &error))?;
            }
            Link::Copy => {
                fs::copy(&pooled, &target).map_err(|error| io(&target, &error))?;
            }
        }
        blobs.insert(served.hash);
        written.files += 1;
    }
    for path in &answers.dirs {
        let target = dir.join(path);
        fs::create_dir_all(&target).map_err(|error| io(&target, &error))?;
    }
    written.holes = answers.holes.len() as u64;
    write_lists(&dir, generation, &live, &answers, &blobs)?;

    // The switch: a symlink renamed over `current`, then `current.txt` for
    // targets without symlinks.
    let next = to.join("current.next");
    let _ = fs::remove_file(&next);
    std::os::unix::fs::symlink(&name, &next).map_err(|error| io(&next, &error))?;
    fs::rename(&next, to.join("current")).map_err(|error| io(to, &error))?;
    write_atomic(&to.join("current.txt"), format!("{name}\n").as_bytes())?;

    written.removed = prune(to, keep.max(1))?;
    Ok(written)
}

/// Add every answer of one repository that no earlier repository gives:
/// the files of its snapshot, apart from `.agm-` names and filtered paths,
/// and the files of its overlay; leaves in `missing` are holes.
fn collect(
    store: &Store,
    repository: &str,
    root: Hash,
    overlay: Option<Hash>,
    missing: &BTreeSet<Hash>,
    answers: &mut Answers,
) -> Result<(), String> {
    let document = read_root(store, repository, root)?;
    let mut leaves = Vec::new();
    let mut dirs = Vec::new();
    walk(store, document.tree, &mut leaves, &mut dirs)?;
    if document.kind == Kind::Apt {
        answers.http_hosts.extend(
            leaves
                .iter()
                .filter_map(|(path, _, _)| path.split_once('/').map(|(host, _)| host.to_string())),
        );
    }
    answers.dirs.extend(
        dirs.into_iter()
            .filter(|path| is_served_path(document.kind, path, false)),
    );
    if let Some(overlay) = overlay {
        // The overlay answers its filtered paths first (protocol §7.3).
        let mut derived = Vec::new();
        let mut dirs = Vec::new();
        walk(store, overlay, &mut derived, &mut dirs)?;
        answers.dirs.extend(
            dirs.into_iter()
                .filter(|path| is_served_path(document.kind, path, true)),
        );
        for (path, hash, content_type) in derived {
            if is_served_path(document.kind, &path, true) && !answers.claimed(&path) {
                answers.files.insert(path, Served { hash, content_type });
            }
        }
    }
    for (path, hash, content_type) in leaves {
        if !is_served_path(document.kind, &path, false) || answers.claimed(&path) {
            continue;
        }
        if missing.contains(&hash) {
            answers.holes.insert(path);
        } else if store.contains(&hash).map_err(|error| error.to_string())? {
            answers.files.insert(path, Served { hash, content_type });
        } else {
            return Err(format!(
                "{repository}: {path} is neither in the store nor a hole; run `agm verify`"
            ));
        }
    }
    Ok(())
}

/// Add the grace answers of `repository` (protocol §12): the leaves of its
/// kept roots `kept`, newest first, at grace paths no earlier answer
/// claims, for a kind with a grace period; leaves in `missing` are holes.
fn collect_grace(
    store: &Store,
    repository: &str,
    kept: &[Hash],
    missing: &BTreeSet<Hash>,
    answers: &mut Answers,
) -> Result<(), String> {
    let mut roots = Vec::with_capacity(kept.len());
    for root in kept {
        let document = read_root(store, repository, *root)?;
        if document.kind.has_grace() {
            roots.push(document);
        }
    }
    roots.sort_by_key(|document| std::cmp::Reverse(document.seq));
    for document in roots {
        let mut leaves = Vec::new();
        walk(store, document.tree, &mut leaves, &mut Vec::new())?;
        for (path, hash, content_type) in leaves {
            let Some((host, rest)) = path.split_once('/') else {
                continue;
            };
            let names: Vec<&str> = rest.split('/').collect();
            if !document.kind.is_grace_path(host, &names) || answers.claimed(&path) {
                continue;
            }
            if missing.contains(&hash) {
                answers.holes.insert(path);
            } else if store.contains(&hash).map_err(|error| error.to_string())? {
                answers.files.insert(path, Served { hash, content_type });
            } else {
                return Err(format!(
                    "{repository}: {path} of a kept root is neither in the store nor a hole; run `agm verify`"
                ));
            }
        }
    }
    Ok(())
}

/// The root document `root` of `repository`.
fn read_root(store: &Store, repository: &str, root: Hash) -> Result<Root, String> {
    let bytes = store
        .get(&root)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{repository}: the root {root} is not in the store"))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| format!("{repository}: the root is not UTF-8"))?;
    Root::from_cjson(text).map_err(|error| format!("{repository}: {error}"))
}

/// Whether `path` (`<host>/<segments>`, a directory URL's `.` entry
/// already renamed) is served from a snapshot, or from an overlay when
/// `from_overlay`: `.agm-` names never are, and a filtered path only from
/// an overlay.
fn is_served_path(kind: Kind, path: &str, from_overlay: bool) -> bool {
    let Some((host, rest)) = path.split_once('/') else {
        return false;
    };
    let mut names: Vec<String> = rest.split('/').map(str::to_string).collect();
    if names.last().map(String::as_str) == Some(INDEX_NAME) {
        names.pop();
    }
    if agm_core::served::is_hidden(host)
        || names.iter().any(|name| agm_core::served::is_hidden(name))
    {
        return false;
    }
    is_filtered_names(kind, host, &names) == from_overlay
}

/// Every leaf below the tree `tree`, as `(path, hash, content type)`, with
/// a directory URL's `.` entry written as [`INDEX_NAME`], and every
/// directory below a host in `dirs`.
pub(crate) fn walk(
    store: &Store,
    tree: Hash,
    out: &mut Vec<(String, Hash, Option<String>)>,
    dirs: &mut Vec<String>,
) -> Result<(), String> {
    let mut stack = vec![(tree, String::new())];
    while let Some((hash, prefix)) = stack.pop() {
        let bytes = store
            .get(&hash)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("the tree node {hash} is not in the store; run `agm verify`"))?;
        match Node::decode(&bytes).map_err(|error| format!("the tree node {hash}: {error}"))? {
            Node::Directory(entries) => {
                for entry in entries {
                    let name = if entry.name == "." {
                        INDEX_NAME
                    } else {
                        entry.name.as_str()
                    };
                    let path = if prefix.is_empty() {
                        name.to_string()
                    } else {
                        format!("{prefix}/{name}")
                    };
                    match entry.kind {
                        EntryKind::Tree => {
                            if !prefix.is_empty() {
                                dirs.push(path.clone());
                            }
                            stack.push((entry.hash, path));
                        }
                        EntryKind::File => {
                            let content_type = entry.attrs.iter().find_map(|attr| match attr {
                                Attr::ContentType(value) => Some(value.clone()),
                                Attr::LastModified(_) => None,
                            });
                            out.push((path, entry.hash, content_type));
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
    Ok(())
}

/// `.agm/generation.json`: the generation, and the live root and overlay
/// of each repository.
fn generation_json(
    generation: u64,
    live: &BTreeMap<String, (Hash, Option<Hash>)>,
) -> Result<String, String> {
    /// One repository of `generation.json`: `root`, then `overlay`.
    #[derive(serde::Serialize)]
    struct Live {
        root: Hash,
        overlay: Option<Hash>,
    }
    /// `static-tree/1` in its declared order (DESIGN §3.3).
    #[derive(serde::Serialize)]
    struct Document {
        agm: &'static str,
        generation: u64,
        repositories: BTreeMap<String, Live>,
    }
    let document = Document {
        agm: FORMAT,
        generation,
        repositories: live
            .iter()
            .map(|(repository, (root, overlay))| {
                (
                    repository.clone(),
                    Live {
                        root: *root,
                        overlay: *overlay,
                    },
                )
            })
            .collect(),
    };
    cjson::to_string(&document).map_err(|error| error.to_string())
}

/// Write the `.agm/` lists of a generation.
fn write_lists(
    dir: &Path,
    generation: u64,
    live: &BTreeMap<String, (Hash, Option<Hash>)>,
    answers: &Answers,
    blobs: &BTreeSet<Hash>,
) -> Result<(), String> {
    let meta = dir.join(".agm");
    fs::create_dir_all(&meta).map_err(|error| io(&meta, &error))?;
    let text = generation_json(generation, live)?;
    write_atomic(&meta.join("generation.json"), text.as_bytes())?;

    let hosts: BTreeSet<&str> = answers
        .files
        .keys()
        .chain(answers.holes.iter())
        .filter_map(|path| path.split_once('/').map(|(host, _)| host))
        .collect();
    write_lines(
        &meta.join("hosts.txt"),
        hosts.iter().map(|host| (*host).to_string()),
    )?;
    write_lines(
        &meta.join("http-hosts.txt"),
        answers.http_hosts.iter().cloned(),
    )?;
    write_lines(&meta.join("holes.txt"), answers.holes.iter().cloned())?;
    write_lines(
        &meta.join("types.txt"),
        answers.files.iter().filter_map(|(path, served)| {
            served
                .content_type
                .as_ref()
                .map(|value| format!("{path} {value}"))
        }),
    )?;
    write_lines(&meta.join("blobs.txt"), blobs.iter().map(Hash::to_hex))
}

/// Remove all but the `keep` newest generations, then the pool files that
/// no kept generation links; the number of generations removed.
fn prune(to: &Path, keep: usize) -> Result<u64, String> {
    let all = generations(to)?;
    let cut = all.len().saturating_sub(keep);
    for generation in &all[..cut] {
        let dir = to.join(generation_name(*generation));
        fs::remove_dir_all(&dir).map_err(|error| io(&dir, &error))?;
    }
    let mut kept = BTreeSet::new();
    for generation in &all[cut..] {
        let list = to.join(generation_name(*generation)).join(".agm/blobs.txt");
        let text = fs::read_to_string(&list).map_err(|error| io(&list, &error))?;
        kept.extend(text.lines().map(str::to_string));
    }
    let pool = to.join("pool");
    for shard in fs::read_dir(&pool).map_err(|error| io(&pool, &error))? {
        let shard = shard.map_err(|error| io(&pool, &error))?.path();
        for file in fs::read_dir(&shard).map_err(|error| io(&shard, &error))? {
            let file = file.map_err(|error| io(&shard, &error))?.path();
            let name = file
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if !kept.contains(name) {
                fs::remove_file(&file).map_err(|error| io(&file, &error))?;
            }
        }
    }
    Ok(cut as u64)
}

/// The generation numbers present in `to`, ascending.
fn generations(to: &Path) -> Result<Vec<u64>, String> {
    let mut found = Vec::new();
    let entries = match fs::read_dir(to) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(error) => return Err(io(to, &error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| io(to, &error))?;
        let name = entry.file_name();
        if let Some(number) = name
            .to_str()
            .and_then(|name| name.strip_prefix('g'))
            .filter(|digits| digits.len() == 6)
            .and_then(|digits| digits.parse::<u64>().ok())
        {
            found.push(number);
        }
    }
    found.sort_unstable();
    Ok(found)
}

fn generation_name(generation: u64) -> String {
    format!("g{generation:06}")
}

/// `pool/<hh>/<hex>`.
#[must_use]
pub fn pool_path(to: &Path, hash: &Hash) -> PathBuf {
    let hex = hash.to_hex();
    to.join("pool").join(&hex[..2]).join(hex)
}

/// Copy the blob `hash` from the store to `path`, streamed, through a
/// temporary file renamed into place.
fn add_to_pool(store: &Store, hash: &Hash, path: &Path) -> Result<(), String> {
    let parent = path.parent().expect("a pool path has a shard");
    fs::create_dir_all(parent).map_err(|error| io(parent, &error))?;
    let mut reader = store
        .open_blob(hash)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the blob {hash} is not in the store"))?;
    let partial = path.with_extension("part");
    let mut file = fs::File::create(&partial).map_err(|error| io(&partial, &error))?;
    std::io::copy(&mut reader, &mut file).map_err(|error| io(&partial, &error))?;
    file.sync_all().map_err(|error| io(&partial, &error))?;
    fs::rename(&partial, path).map_err(|error| io(path, &error))
}

fn write_lines(path: &Path, lines: impl Iterator<Item = String>) -> Result<(), String> {
    let mut text = String::new();
    for line in lines {
        text.push_str(&line);
        text.push('\n');
    }
    write_atomic(path, text.as_bytes())
}

/// Write `bytes` to `path` atomically (`agm_core::fsio`).
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    agm_core::fsio::write_atomic(path, bytes).map_err(|error| io(path, &error))
}

fn io(path: &Path, error: &std::io::Error) -> String {
    format!("{}: {error}", path.display())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use agm_core::build::{SnapshotFile, build_tree};
    use agm_core::root::{Kind, Root};
    use agm_core::store::{Hash, Store};
    use agm_serve::{Response, TreeView};

    use super::is_served_path;

    const ALL: [Kind; 8] = [
        Kind::Apt,
        Kind::Cargo,
        Kind::Pypi,
        Kind::Rustup,
        Kind::Uv,
        Kind::Git,
        Kind::GithubRelease,
        Kind::Http,
    ];

    /// R57: for every kind, on one tree with every kind's paths, the rules
    /// of `agm_core::served` as serving, the static tree, export and the
    /// import overlay apply them: a raw path is served by both servers
    /// unless it is filtered or `agm`'s own; a filtered one only from the
    /// overlay; the files the overlay derives from travel structural; and
    /// cargo's overlay serves its index file filtered.
    /// `static-tree/1`, in its declared order (DESIGN §3.3): a map of the
    /// repositories by id, each `root` then `overlay`.
    #[test]
    fn a_generation_document_is_written_in_its_declared_order() {
        let live = std::collections::BTreeMap::from([
            (
                "crates-io".to_string(),
                (Hash::from_bytes([1; 32]), Some(Hash::from_bytes([2; 32]))),
            ),
            ("apt".to_string(), (Hash::from_bytes([3; 32]), None)),
        ]);
        let (one, two, three) = ("01".repeat(32), "02".repeat(32), "03".repeat(32));
        assert_eq!(
            super::generation_json(7, &live).unwrap(),
            format!(
                concat!(
                    r#"{{"agm":"static-tree/1","generation":7,"repositories":{{"#,
                    r#""apt":{{"root":"{three}","overlay":null}},"#,
                    r#""crates-io":{{"root":"{one}","overlay":"{two}"}}}}}}"#
                ),
                one = one,
                two = two,
                three = three
            )
        );
    }

    #[test]
    fn serving_the_static_tree_export_and_the_overlay_agree_for_every_kind() {
        let dir = agm_testutil::TestDir::new("served-rules");
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let crate_bytes = b"serde 1.0.0".to_vec();
        let line = format!(
            "{{\"name\":\"serde\",\"vers\":\"1.0.0\",\"deps\":[],\"cksum\":\"{}\",\
             \"features\":{{}},\"yanked\":false}}\n",
            Hash::of(&crate_bytes)
        );
        let mut paths: Vec<(String, Vec<u8>)> = [
            "index.crates.io/config.json",
            "index.crates.io/.agm-names",
            "pypi.org/simple/numpy/index.html",
            "pypi.org/pypi/numpy/json",
            "pypi.org/api/x",
            "files.pythonhosted.org/packages/aa/a.tar.gz",
            "deb.debian.org/debian/dists/trixie/InRelease",
            "deb.debian.org/debian/pool/main/c/curl/c.deb",
            "static.rust-lang.org/dist/channel-rust-stable.toml",
            "github.com/o/r/releases/download/v1/a",
        ]
        .iter()
        .map(|path| ((*path).to_string(), path.as_bytes().to_vec()))
        .collect();
        paths.push(("index.crates.io/se/rd/serde".to_string(), line.into_bytes()));
        paths.push((
            "static.crates.io/crates/serde/1.0.0/download".to_string(),
            crate_bytes,
        ));
        let mut files = Vec::new();
        for (path, bytes) in &paths {
            let hash = store.insert(&Hash::of(bytes), bytes).unwrap();
            files.push(SnapshotFile {
                path: path.clone(),
                hash,
                size: bytes.len() as u64,
            });
        }
        let tree = build_tree(&store, &files).unwrap();
        for kind in ALL {
            let text = Root {
                repository: "r".to_string(),
                kind,
                seq: 1,
                created: "2026-12-15T00:00:00Z".to_string(),
                upstream_point: "test".to_string(),
                parent: None,
                tree,
                files: 0,
                bytes: 0,
                view: None,
            }
            .to_cjson()
            .unwrap();
            let root = store
                .insert(&Hash::of(text.as_bytes()), text.as_bytes())
                .unwrap();
            let raw = TreeView::open(Arc::clone(&store), root).unwrap();
            let structural = agm_export::declared_structural(&*store, root).unwrap();
            let overlay = agm_import::overlay::build(&store, &root, &BTreeSet::new()).unwrap();
            assert_eq!(overlay.is_some(), kind == Kind::Cargo, "{kind:?}");
            let filtered_view = overlay.map(|tree| {
                TreeView::open(Arc::clone(&store), root)
                    .unwrap()
                    .with_overlay(tree)
            });
            for (path, bytes) in &paths {
                let (host, rest) = path.split_once('/').unwrap();
                let names: Vec<&str> = rest.split('/').collect();
                let hidden = names.iter().any(|name| agm_core::served::is_hidden(name));
                let filtered = kind.is_filtered(host, &names);
                let at = format!("{kind:?} {path}");
                // Raw: both servers answer, or neither.
                let served = matches!(raw.lookup(host, rest).unwrap(), Response::File { .. });
                assert_eq!(served, !filtered && !hidden, "{at}");
                assert_eq!(is_served_path(kind, path, false), served, "{at}");
                assert_eq!(
                    is_served_path(kind, path, true),
                    filtered && !hidden,
                    "{at}"
                );
                // What the overlay derives from travels structural.
                let hash = Hash::of(bytes);
                if kind.is_overlay_input(host, &names) || hidden {
                    assert!(structural.contains(&hash), "{at}");
                }
                assert_eq!(
                    structural.contains(&hash),
                    kind.is_structural(host, &names),
                    "{at}"
                );
                // Through the overlay, a filtered path is the overlay's.
                if let Some(view) = &filtered_view {
                    let answer = view.lookup(host, rest).unwrap();
                    if filtered && !hidden {
                        assert!(matches!(answer, Response::File { .. }), "{at}: {answer:?}");
                    }
                }
            }
        }
    }
}
