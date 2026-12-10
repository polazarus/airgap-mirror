//! Writing one volume: its directory, its archives and its manifest
//! (protocol §5.2, §5.3, §5.5).
//!
//! The volume directory is filled in the order an interrupted export
//! leaves it: the archives first, each under its final name only once it is
//! complete, and `volume.json` last. A volume without a manifest is a
//! volume that was never finished, so the importer never sees a partial
//! one.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write as _};
use std::ops::Range;
use std::path::Path;

use agm_archive::options::ArchiveFormat;
use agm_archive::writer::ArchiveWriter;
use agm_core::naming::{self, Category};
use agm_core::root::{Root, is_rfc3339_utc};
use agm_core::store::Hash;
use agm_core::tree::{EntryKind, Node};
use agm_core::volume::{self, File, MetaArchive, Totals, Volume, is_bundle_id};

use crate::error::Error;
use crate::source::BlobSource;
use crate::{BuiltVolume, VolumePlan, WriteOptions};

/// The manifest's file name inside a volume (protocol §5.2).
const VOLUME_JSON: &str = "volume.json";

/// The name a manifest is written under before it is renamed, chosen so
/// that a scan of an extracted volume ignores it.
const MANIFEST_TMP: &str = ".tmp-volume.json";

/// The directory of the structural archives (protocol §5.2).
const META_DIR: &str = "meta";

/// The directory of the payload archives (protocol §5.2).
const PAYLOAD_DIR: &str = "payload";

/// The readable name of a snapshot root (protocol §5.2).
const ROOT_NAME: &str = "snapshot.json";

/// The readable name of a tree node (protocol §5.2).
const TREE_NAME: &str = "tree.bin";

/// The source type's default extension for an upstream index file
/// (protocol §5.2).
const INDEX_EXTENSION: &str = "txt";

/// One structural blob and the logical path it is written under.
struct Structural {
    path: String,
    bytes: Vec<u8>,
}

/// Write one volume into `dir` and return its directory and manifest.
///
/// The volume directory is `dir/agm-<bundle>-v<k>/`. Structural blobs are
/// derived by walking the trees of the transitions' kept roots, so the
/// caller supplies only the payload files of each transition
/// (protocol §5.2, §5.3).
///
/// # Errors
/// Returns an error for a plan that cannot make a valid volume, for a blob
/// the source does not hold, for bytes that do not match the `sha256` the
/// plan lists, and for a file or directory that cannot be written.
pub fn write_volume(
    plan: &VolumePlan,
    source: &dyn BlobSource,
    dir: &Path,
    options: &WriteOptions,
) -> Result<BuiltVolume, Error> {
    check_plan(plan)?;
    let payload = payload_entries(plan)?;
    let listed: BTreeSet<Hash> = payload.values().map(|file| file.sha256).collect();
    let structural = structural_entries(plan, source, &listed)?;
    check_size(&payload, &structural, options)?;
    let path = dir.join(volume_dir_name(plan));
    fs::create_dir_all(&path)?;
    let archives = write_payload_archives(&path, &payload, source, options)?;
    let meta = write_meta_archives(&path, &structural, options)?;
    let manifest = Volume {
        bundle: plan.bundle.clone(),
        volume: plan.volume,
        volumes: plan.volumes,
        created: plan.created.clone(),
        transitions: plan.transitions.clone(),
        meta,
        archives,
        trust: Vec::new(),
        totals: Totals {
            blobs: count(payload.len()),
            bytes: total(payload.values().map(|file| file.size)),
        },
    };
    manifest.validate().map_err(Error::Volume)?;
    write_manifest(&path, &manifest)?;
    Ok(BuiltVolume { path, manifest })
}

/// Check the plan's bundle id, reference time and numbering before
/// anything is written (protocol §1, §5.1).
///
/// The bundle id also names the volume directory, so an invalid one is
/// refused before it can reach the file system.
fn check_plan(plan: &VolumePlan) -> Result<(), Error> {
    if !is_bundle_id(&plan.bundle) {
        return Err(Error::Volume(volume::Error::Value {
            path: "bundle".to_string(),
            value: plan.bundle.clone(),
        }));
    }
    if plan.volume == 0 || plan.volumes == 0 || plan.volume > plan.volumes {
        return Err(Error::BadVolumeNumber {
            volume: plan.volume,
            volumes: plan.volumes,
        });
    }
    if !is_rfc3339_utc(&plan.created) {
        return Err(Error::Volume(volume::Error::Value {
            path: "created".to_string(),
            value: plan.created.clone(),
        }));
    }
    Ok(())
}

/// The volume directory's name: `agm-<bundle>-v<k>` (protocol §5.2).
fn volume_dir_name(plan: &VolumePlan) -> String {
    format!("agm-{}-v{}", plan.bundle, plan.volume)
}

/// The payload files of every transition, keyed by logical path and sorted
/// (protocol §5.3).
///
/// A file shared by several transitions is written once. A path can hold
/// only one file, so if a plan lists two hashes under one path the smaller
/// hash wins, which keeps the volume the same on every run.
fn payload_entries(plan: &VolumePlan) -> Result<BTreeMap<String, File>, Error> {
    let mut by_path: BTreeMap<String, File> = BTreeMap::new();
    for transition in &plan.transitions {
        for file in &transition.files {
            if file.path.is_empty() {
                return Err(Error::UnnamedFile(file.sha256));
            }
            match by_path.entry(file.path.clone()) {
                Entry::Vacant(slot) => {
                    slot.insert(file.clone());
                }
                Entry::Occupied(mut slot) => {
                    if file.sha256 < slot.get().sha256 {
                        slot.insert(file.clone());
                    }
                }
            }
        }
    }
    Ok(by_path)
}

/// The structural blobs of the volume (protocol §5.2, §5.3).
///
/// They are not listed in `volume.json`: each is authenticated by being
/// reachable from a root in `keep`, so the writer derives them by walking
/// those trees.
fn structural_entries(
    plan: &VolumePlan,
    source: &dyn BlobSource,
    payload: &BTreeSet<Hash>,
) -> Result<BTreeMap<Hash, Structural>, Error> {
    let mut structural = BTreeMap::new();
    for transition in &plan.transitions {
        let mut roots = transition.keep.clone();
        roots.sort_unstable();
        for hash in roots {
            let bytes = source.blob(&hash)?.ok_or(Error::MissingBlob(hash))?;
            let text = std::str::from_utf8(&bytes).map_err(|_| Error::RootNotUtf8(hash))?;
            let root = Root::from_cjson(text).map_err(|source| Error::Root { hash, source })?;
            insert_structural(&mut structural, hash, root_path(&hash), bytes);
            walk_tree(root.tree, source, payload, &mut structural)?;
        }
    }
    Ok(structural)
}

/// Walk the tree below `hash`, adding every node and every leaf that is not
/// a payload file to `structural` (protocol §5.2).
fn walk_tree(
    hash: Hash,
    source: &dyn BlobSource,
    payload: &BTreeSet<Hash>,
    structural: &mut BTreeMap<Hash, Structural>,
) -> Result<(), Error> {
    let mut stack = vec![hash];
    let mut visited: BTreeSet<Hash> = BTreeSet::new();
    while let Some(hash) = stack.pop() {
        if !visited.insert(hash) {
            continue;
        }
        let bytes = source.blob(&hash)?.ok_or(Error::MissingBlob(hash))?;
        let node = Node::decode(&bytes).map_err(|source| Error::Tree { hash, source })?;
        insert_structural(structural, hash, tree_path(&hash), bytes);
        match node {
            Node::Directory(entries) => {
                for entry in entries {
                    match entry.kind {
                        EntryKind::Tree => stack.push(entry.hash),
                        EntryKind::File if payload.contains(&entry.hash) => {}
                        EntryKind::File => {
                            insert_leaf(structural, source, entry.hash, &entry.name)?;
                        }
                    }
                }
            }
            Node::Bucket { children, .. } => {
                stack.extend(children.into_iter().map(|child| child.hash));
            }
        }
    }
    Ok(())
}

/// Add one tree node or root, keeping the smallest logical path if it is
/// reached under more than one name.
fn insert_structural(
    structural: &mut BTreeMap<Hash, Structural>,
    hash: Hash,
    path: String,
    bytes: Vec<u8>,
) {
    if let Some(existing) = structural.get_mut(&hash) {
        if path < existing.path {
            existing.path = path;
        }
        return;
    }
    structural.insert(hash, Structural { path, bytes });
}

/// Add one structural leaf, an upstream index file, under the name the tree
/// gives it (protocol §5.2).
fn insert_leaf(
    structural: &mut BTreeMap<Hash, Structural>,
    source: &dyn BlobSource,
    hash: Hash,
    name: &str,
) -> Result<(), Error> {
    let path = naming::logical_path(
        Category::Structural,
        &hash,
        name,
        Some(INDEX_EXTENSION),
        true,
    );
    if let Some(existing) = structural.get_mut(&hash) {
        if path < existing.path {
            existing.path = path;
        }
        return Ok(());
    }
    let bytes = source.blob(&hash)?.ok_or(Error::MissingBlob(hash))?;
    structural.insert(hash, Structural { path, bytes });
    Ok(())
}

/// The logical path of a snapshot root (protocol §5.2).
fn root_path(hash: &Hash) -> String {
    naming::logical_path(Category::Structural, hash, ROOT_NAME, None, false)
}

/// The logical path of a tree node (protocol §5.2).
fn tree_path(hash: &Hash) -> String {
    naming::logical_path(Category::Structural, hash, TREE_NAME, None, false)
}

/// Reject a volume that would exceed `max_volume_bytes`, where 0 means no
/// limit (protocol §5.3).
fn check_size(
    payload: &BTreeMap<String, File>,
    structural: &BTreeMap<Hash, Structural>,
    options: &WriteOptions,
) -> Result<(), Error> {
    if options.max_volume_bytes == 0 {
        return Ok(());
    }
    let bytes = total(payload.values().map(|file| file.size))
        .saturating_add(total(structural.values().map(|blob| length(&blob.bytes))));
    if bytes > options.max_volume_bytes {
        return Err(Error::VolumeTooBig {
            bytes,
            limit: options.max_volume_bytes,
        });
    }
    Ok(())
}

/// Write the payload archives of one volume and return their paths,
/// relative to the volume directory (protocol §5.2, §5.5).
fn write_payload_archives(
    dir: &Path,
    payload: &BTreeMap<String, File>,
    source: &dyn BlobSource,
    options: &WriteOptions,
) -> Result<Vec<String>, Error> {
    let ordered: Vec<&File> = payload.values().collect();
    let sizes: Vec<u64> = ordered.iter().map(|file| file.size).collect();
    let mut archives = Vec::new();
    for (index, range) in split(&sizes, options.max_archive_bytes)
        .into_iter()
        .enumerate()
    {
        let path = archive_path(PAYLOAD_DIR, index, options.archive);
        let mut writer =
            ArchiveWriter::create(dir.join(&path), options.archive).map_err(Error::Io)?;
        for file in &ordered[range] {
            let bytes = source
                .blob(&file.sha256)?
                .ok_or(Error::MissingBlob(file.sha256))?;
            let actual = Hash::of(&bytes);
            if actual != file.sha256 {
                return Err(Error::HashMismatch {
                    expected: file.sha256,
                    actual,
                });
            }
            writer.add(&file.path, &bytes).map_err(Error::Io)?;
        }
        writer.finish().map_err(Error::Io)?;
        archives.push(path);
    }
    Ok(archives)
}

/// Write the structural archives of one volume and describe them for the
/// manifest (protocol §5.2, §5.3).
fn write_meta_archives(
    dir: &Path,
    structural: &BTreeMap<Hash, Structural>,
    options: &WriteOptions,
) -> Result<Vec<MetaArchive>, Error> {
    let ordered: Vec<&Structural> = structural.values().collect();
    let sizes: Vec<u64> = ordered.iter().map(|blob| length(&blob.bytes)).collect();
    let mut archives = Vec::new();
    for (index, range) in split(&sizes, options.max_archive_bytes)
        .into_iter()
        .enumerate()
    {
        let path = archive_path(META_DIR, index, options.archive);
        let mut writer =
            ArchiveWriter::create(dir.join(&path), options.archive).map_err(Error::Io)?;
        let blobs_in_archive = count(range.len());
        let mut bytes = 0u64;
        let mut max_blob = 0u64;
        for &blob in &ordered[range] {
            writer.add(&blob.path, &blob.bytes).map_err(Error::Io)?;
            let blob_size = length(&blob.bytes);
            bytes = bytes.saturating_add(blob_size);
            max_blob = max_blob.max(blob_size);
        }
        writer.finish().map_err(Error::Io)?;
        archives.push(MetaArchive {
            file: path,
            blobs: blobs_in_archive,
            bytes,
            max_blob,
        });
    }
    Ok(archives)
}

/// The path of one archive, relative to the volume directory:
/// `meta/<nnnn>.<ext>` or `payload/<nnnn>.<ext>` (protocol §5.2).
fn archive_path(directory: &str, index: usize, format: ArchiveFormat) -> String {
    let extension = match format {
        ArchiveFormat::Zip => "zip",
        ArchiveFormat::Tar => "tar",
    };
    format!("{directory}/{:04}.{extension}", index + 1)
}

/// Split entries of the given sizes into batches of at most `max_bytes`
/// each, in order; `0` means one batch, and a single entry may be larger
/// than the limit on its own (protocol §5.5).
fn split(sizes: &[u64], max_bytes: u64) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let mut used = 0u64;
    for (index, size) in sizes.iter().enumerate() {
        if index > start && max_bytes > 0 && used.saturating_add(*size) > max_bytes {
            ranges.push(start..index);
            start = index;
            used = 0;
        }
        used = used.saturating_add(*size);
    }
    if start < sizes.len() {
        ranges.push(start..sizes.len());
    }
    ranges
}

/// Write `volume.json` through a temporary file and a rename
/// (protocol §5.5).
fn write_manifest(dir: &Path, volume: &Volume) -> Result<(), Error> {
    let text = volume.to_cjson().map_err(Error::Volume)?;
    let temporary = dir.join(MANIFEST_TMP);
    let written = (|| -> io::Result<()> {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, dir.join(VOLUME_JSON))
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written.map_err(Error::Io)
}

/// A count as a `u64`.
fn count(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// A byte length as a `u64`.
fn length(bytes: &[u8]) -> u64 {
    count(bytes.len())
}

/// The sum of `sizes`, saturating at the `u64` maximum.
fn total(sizes: impl Iterator<Item = u64>) -> u64 {
    sizes.fold(0, u64::saturating_add)
}
