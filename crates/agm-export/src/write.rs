//! Writing one volume: its directory, its archives and its manifest
//! (protocol §5.2, §5.3, §5.5).
//!
//! The volume directory is filled in the order an interrupted export
//! leaves it: the archives first, each under its final name only once it is
//! complete, then `volume.json`, then `README.txt`. A volume without a
//! manifest is a volume that was never finished, so the importer never sees
//! a partial one.
//!
//! A re-run skips every archive that already exists and holds the entries
//! it should, so an interrupted export resumes where it stopped
//! (protocol §5.5).

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::io::Read as _;
use std::ops::Range;
use std::path::{Path, PathBuf};

use agm_archive::options::{ArchiveFormat, Layout};
use agm_archive::resume::{self, Expected};
use agm_archive::writer::ArchiveWriter;
use agm_core::naming::{self, Category};
use agm_core::root::{Kind, Root, is_rfc3339_utc};
use agm_core::store::Hash;
use agm_core::tree::{EntryKind, Node};
use agm_core::volume::{
    self, File, FileKind, MetaArchive, Totals, Transition, Volume, is_bundle_id,
};

use crate::error::Error;
use crate::source::{BlobRead, BlobSource};
use crate::{BuiltVolume, VolumePlan, WriteOptions};

/// The manifest's file name inside a volume (protocol §5.2).
const VOLUME_JSON: &str = "volume.json";

/// The name a manifest is written under before it is renamed, chosen so
/// that a scan of an extracted volume ignores it.
const MANIFEST_TMP: &str = ".tmp-volume.json";

/// The human instructions beside the manifest (protocol §5.2).
const README_FILE: &str = "README.txt";

/// What `README.txt` says (protocol §5.2).
const README: &str = "\
This directory is one agm transfer volume. It carries snapshot transitions
for offline import, and `agm import` reads it as a whole.

Do not edit, rename, add or remove anything here. `volume.json` is signed and
every file is checked against it, so a change makes the volume unreadable. A
scanner or an operator may remove payload files under `payload/` or `files/`;
the importer records them as holes. The structural data under `meta/` must
stay complete.
";

/// The directory of the structural archives (protocol §5.2).
const META_DIR: &str = "meta";

/// The directory of the payload archives (protocol §5.2).
const PAYLOAD_DIR: &str = "payload";

/// The readable name of a snapshot root (protocol §5.2).
const ROOT_NAME: &str = "snapshot.json";

/// The readable name of a tree node (protocol §5.2).
const TREE_NAME: &str = "tree.bin";

/// One structural blob and the logical path it is written under.
struct Structural {
    path: String,
    /// Its hash: the bytes are read from the source again when written, so
    /// a volume's structural blobs are never all in memory (E12; a full
    /// cargo mirror's index files are gigabytes).
    hash: Hash,
    size: u64,
}

impl Structural {
    /// Its bytes, from `source`, checked against its hash.
    fn bytes(&self, source: &dyn BlobSource) -> Result<Vec<u8>, Error> {
        let bytes = source
            .blob(&self.hash)?
            .ok_or(Error::MissingBlob(self.hash))?;
        let actual = Hash::of(&bytes);
        if actual != self.hash {
            return Err(Error::HashMismatch {
                expected: self.hash,
                actual,
            });
        }
        Ok(bytes)
    }
}

/// One archive of a volume: its path relative to the volume directory and
/// the range of the sorted entry list it holds (protocol §5.2, §5.5).
struct ArchiveBatch {
    path: String,
    range: Range<usize>,
}

/// Sort the plan's transitions in place (DESIGN §11.3: the same export
/// must give byte-identical output whatever order the caller used).
fn sort_transitions(transitions: &mut [agm_core::volume::Transition]) {
    transitions.sort_by(|left, right| {
        left.repository
            .cmp(&right.repository)
            .then_with(|| left.result.seq.cmp(&right.result.seq))
    });
}

/// Write one volume into `dir` and return its directory and manifest.
///
/// The volume directory is `dir/agm-<bundle>-v<k>/`. Structural blobs are
/// derived by walking the trees of the transitions' kept roots: roots and
/// tree nodes are always structural, a leaf only when `VolumePlan::structural`
/// declares it (protocol §2, §5.2, §5.3).
///
/// The manifest is built and validated before the volume directory is
/// created, so an invalid plan never reaches the file system. An archive
/// that already exists and holds the entries it should is left alone, so an
/// interrupted export resumes (protocol §5.5).
///
/// This verifies nothing: the caller must run [`crate::read_back`] after a
/// write unless it deliberately skips verification, which is what the
/// `--no-verify` mode of `agm export` does (protocol §5.8). Without that
/// step a volume can leave the online side with bad payload bytes.
///
/// # Errors
/// Returns an error for a plan that cannot make a valid volume, for a
/// structural blob the plan declares that no kept root reaches, for two
/// files that want one logical path, for a blob the source does not hold,
/// for bytes that do not match the `sha256` or the size the plan lists,
/// and for a file or directory that cannot be written.
pub fn write_volume(
    plan: VolumePlan,
    source: &dyn BlobSource,
    dir: &Path,
    options: &WriteOptions,
) -> Result<BuiltVolume, Error> {
    check_plan(&plan)?;
    // The plan's transitions move into the manifest, and every later step
    // reads them from there: the file list is held once (check C5).
    let VolumePlan {
        bundle,
        volume,
        volumes,
        created,
        mut transitions,
        structural: declared,
        trust,
    } = plan;
    sort_transitions(&mut transitions);
    let mut manifest = Volume {
        bundle,
        volume,
        volumes,
        created,
        transitions,
        meta: Vec::new(),
        archives: Vec::new(),
        trust,
        totals: Totals { blobs: 0, bytes: 0 },
    };
    let payload = payload_entries(&manifest.transitions)?;
    let listed: BTreeSet<Hash> = payload.values().map(|file| file.sha256).collect();
    let structural = structural_entries(&manifest.transitions, &declared, source, &listed)?;
    check_size(&payload, &structural, options)?;

    let files: Vec<&File> = payload.values().copied().collect();
    let blobs: Vec<&Structural> = structural.values().collect();
    // Large payload files travel beside the archives (protocol §5.5).
    let (archived, loose): (Vec<&File>, Vec<&File>) = match options.layout {
        Layout::Archives => files
            .iter()
            .partition(|file| options.loose_above == 0 || file.size < options.loose_above),
        Layout::Tree => (Vec::new(), files),
    };
    let payload_batches = match options.layout {
        Layout::Archives => {
            archive_batches(PAYLOAD_DIR, archived.iter().map(|file| file.size), options)
        }
        Layout::Tree => Vec::new(),
    };
    let meta_batches = match options.layout {
        Layout::Archives => archive_batches(META_DIR, blobs.iter().map(|blob| blob.size), options),
        Layout::Tree => Vec::new(),
    };
    manifest.meta = match options.layout {
        Layout::Archives => meta_archives(&meta_batches, &blobs),
        // The plain structural files still need their read limits
        // (protocol §5.3): one entry for the `meta` directory.
        Layout::Tree => meta_archives(
            &[ArchiveBatch {
                path: META_DIR.to_string(),
                range: 0..blobs.len(),
            }],
            &blobs,
        ),
    };
    manifest.archives = payload_batches
        .iter()
        .map(|batch| batch.path.clone())
        .collect();
    manifest.totals = Totals {
        blobs: count(payload.len()),
        bytes: total(payload.values().map(|file| file.size)),
    };
    // The manifest is what the importer trusts, so it is complete and
    // valid before anything is created (protocol §5.3).
    manifest.validate().map_err(Error::Volume)?;
    if let Some(media) = options.media {
        crate::media::check(&manifest, options, media)?;
    }

    let path = dir.join(volume_dir_name(&manifest.bundle, manifest.volume));
    fs::create_dir_all(&path)?;
    match options.layout {
        // A volume whose archives are all complete only needs its manifest
        // and README written again, so no archive is touched (protocol §5.5).
        Layout::Archives => {
            write_loose(&path, &loose, source, options)?;
            if !all_archives_complete(&path, &archived, &payload_batches, &blobs, &meta_batches) {
                write_payload_archives(&path, &archived, &payload_batches, source, options)?;
                write_meta_archives(&path, &blobs, &meta_batches, source, options)?;
            }
        }
        Layout::Tree => {
            write_loose(&path, &loose, source, options)?;
            for blob in &blobs {
                write_plain(&path, &blob.path, &blob.bytes(source)?)?;
            }
        }
    }
    if let Some(media) = options.media {
        crate::media::check_written(&path, media)?;
    }
    write_manifest(&path, &manifest)?;
    write_readme(&path)?;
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
fn volume_dir_name(bundle: &str, volume: u32) -> String {
    format!("agm-{bundle}-v{volume}")
}

/// The payload files of every transition, keyed by logical path and sorted
/// (protocol §5.3).
///
/// A file shared by several transitions is written once. A path can hold
/// only one file, so a plan that puts two different blobs under one path is
/// refused rather than dropping one of them. Every payload path has to
/// start with `files/<hh>/<h12>` for its own `sha256`, so the importer can
/// match it by name (protocol §5.2).
fn payload_entries(transitions: &[Transition]) -> Result<BTreeMap<&str, &File>, Error> {
    let mut by_path: BTreeMap<&str, &File> = BTreeMap::new();
    for transition in transitions {
        for file in &transition.files {
            if file.path.is_empty() {
                return Err(Error::UnnamedFile(file.sha256));
            }
            match by_path.entry(file.path.as_str()) {
                Entry::Vacant(slot) => {
                    check_file_path(file)?;
                    slot.insert(file);
                }
                Entry::Occupied(slot) => {
                    if slot.get().sha256 != file.sha256 {
                        return Err(Error::DuplicatePath(file.path.clone()));
                    }
                }
            }
        }
    }
    Ok(by_path)
}

/// Check that a payload file's logical path carries its own `sha256`
/// (protocol §5.2).
fn check_file_path(file: &File) -> Result<(), Error> {
    if file.kind != FileKind::Blob {
        return Ok(());
    }
    let hex = file.sha256.to_hex();
    let prefix = format!("files/{}/{}", &hex[..2], &hex[2..14]);
    if !file.path.starts_with(&prefix) {
        return Err(Error::PathMismatch {
            path: file.path.clone(),
            sha256: file.sha256,
        });
    }
    Ok(())
}

/// The structural blobs of the volume (protocol §5.2, §5.3).
///
/// They are not listed in `volume.json`: each is authenticated by being
/// reachable from a root in `keep`, so the writer derives them by walking
/// those trees. A blob that every allowed base of the transition already
/// reaches is not carried, and a node every base reaches is not descended
/// into (protocol §5.1).
fn structural_entries(
    transitions: &[Transition],
    declared: &BTreeSet<Hash>,
    source: &dyn BlobSource,
    payload: &BTreeSet<Hash>,
) -> Result<BTreeMap<Hash, Structural>, Error> {
    let mut set = StructuralSet::new(source, payload, declared);
    for transition in transitions {
        let present = crate::carried::present_in_bases(source, &transition.bases)?;
        let mut roots = transition.keep.clone();
        roots.sort_unstable();
        for hash in roots {
            set.add_root(hash, &present)?;
        }
        set.present.extend(present);
    }
    set.finish()
}

/// The bytes of the structural blobs `transition` carries alone
/// (protocol §5.1), for sizing a volume before it is planned.
pub(crate) fn structural_bytes(
    source: &dyn BlobSource,
    transition: &Transition,
    declared: &BTreeSet<Hash>,
) -> Result<u64, Error> {
    let payload: BTreeSet<Hash> = transition.files.iter().map(|file| file.sha256).collect();
    let mut set = StructuralSet::new(source, &payload, declared);
    let present = crate::carried::present_in_bases(source, &transition.bases)?;
    let mut roots = transition.keep.clone();
    roots.sort_unstable();
    for hash in roots {
        set.add_root(hash, &present)?;
    }
    Ok(total(set.blobs.values().map(|blob| blob.size)))
}

/// The structural blobs of a volume while they are collected.
///
/// A blob reached from `keep` is structural when it is a root, a tree node,
/// or a leaf the plan declares structural; every other leaf is a payload
/// file that at least one allowed base may already supply, so it is not
/// carried in `meta/` (protocol §2, §5.3).
struct StructuralSet<'a> {
    /// Where the blobs are read from.
    source: &'a dyn BlobSource,
    /// The volume's listed payload files.
    payload: &'a BTreeSet<Hash>,
    /// The leaves the source declares structural.
    declared: &'a BTreeSet<Hash>,
    /// Every hash reached from `keep`, for the declared-blob check.
    reachable: BTreeSet<Hash>,
    /// Every hash some transition's bases all hold: declared there, but not
    /// carried.
    present: BTreeSet<Hash>,
    /// The structural blobs found so far.
    blobs: BTreeMap<Hash, Structural>,
}

impl<'a> StructuralSet<'a> {
    /// A set over `source`, with the volume's `payload` files and the
    /// blobs its source `declared` structural.
    fn new(
        source: &'a dyn BlobSource,
        payload: &'a BTreeSet<Hash>,
        declared: &'a BTreeSet<Hash>,
    ) -> Self {
        Self {
            source,
            payload,
            declared,
            reachable: BTreeSet::new(),
            present: BTreeSet::new(),
            blobs: BTreeMap::new(),
        }
    }

    /// Add one kept root and the tree below it, except what `present`
    /// holds (protocol §5.1, §5.2).
    fn add_root(&mut self, hash: Hash, present: &BTreeSet<Hash>) -> Result<(), Error> {
        if present.contains(&hash) {
            return Ok(());
        }
        let bytes = self.source.blob(&hash)?.ok_or(Error::MissingBlob(hash))?;
        let text = std::str::from_utf8(&bytes).map_err(|_| Error::RootNotUtf8(hash))?;
        let root = Root::from_cjson(text).map_err(|source| Error::Root { hash, source })?;
        self.reachable.insert(hash);
        insert_structural(&mut self.blobs, hash, root_path(&hash), &bytes);
        self.walk(root.tree, root.kind, present)
    }

    /// Walk the tree below `hash`, adding every node and every declared
    /// leaf; `kind` is the source type of the root the walk started from,
    /// which decides a leaf's default extension (protocol §5.2).
    fn walk(&mut self, hash: Hash, kind: Kind, present: &BTreeSet<Hash>) -> Result<(), Error> {
        let mut stack = vec![hash];
        while let Some(hash) = stack.pop() {
            if present.contains(&hash) || !self.reachable.insert(hash) {
                continue;
            }
            let bytes = self.source.blob(&hash)?.ok_or(Error::MissingBlob(hash))?;
            let node = Node::decode(&bytes).map_err(|source| Error::Tree { hash, source })?;
            insert_structural(&mut self.blobs, hash, tree_path(&hash), &bytes);
            match node {
                Node::Directory(entries) => {
                    for entry in entries {
                        match entry.kind {
                            EntryKind::Tree => stack.push(entry.hash),
                            EntryKind::File => {
                                self.add_leaf(entry.hash, &entry.name, kind, present)?;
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

    /// Add one leaf the tree reaches, when the source declares it
    /// structural and it is not already a listed payload file
    /// (protocol §2, §5.2).
    fn add_leaf(
        &mut self,
        hash: Hash,
        name: &str,
        kind: Kind,
        present: &BTreeSet<Hash>,
    ) -> Result<(), Error> {
        self.reachable.insert(hash);
        if present.contains(&hash) || self.payload.contains(&hash) || !self.declared.contains(&hash)
        {
            return Ok(());
        }
        let bytes = self.source.blob(&hash)?.ok_or(Error::MissingBlob(hash))?;
        let is_text = std::str::from_utf8(&bytes).is_ok();
        let path = naming::logical_path(
            Category::Structural,
            &hash,
            name,
            Some(kind.index_extension(name)),
            is_text,
        );
        insert_structural(&mut self.blobs, hash, path, &bytes);
        Ok(())
    }

    /// The collected blobs. A declared blob that no kept root reaches is
    /// an error: nothing would authenticate it (protocol §5.2). One that
    /// every base of a transition already holds is fine: it is simply not
    /// carried.
    fn finish(self) -> Result<BTreeMap<Hash, Structural>, Error> {
        for hash in self.declared {
            if !self.reachable.contains(hash) && !self.present.contains(hash) {
                return Err(Error::ExtraBlob(*hash));
            }
        }
        Ok(self.blobs)
    }
}

/// Add one tree node or root, keeping the smallest logical path if it is
/// reached under more than one name.
fn insert_structural(
    structural: &mut BTreeMap<Hash, Structural>,
    hash: Hash,
    path: String,
    bytes: &[u8],
) {
    if let Some(existing) = structural.get_mut(&hash) {
        if path < existing.path {
            existing.path = path;
        }
        return;
    }
    structural.insert(
        hash,
        Structural {
            path,
            hash,
            size: length(bytes),
        },
    );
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
    payload: &BTreeMap<&str, &File>,
    structural: &BTreeMap<Hash, Structural>,
    options: &WriteOptions,
) -> Result<(), Error> {
    if options.max_volume_bytes == 0 {
        return Ok(());
    }
    let bytes = total(payload.values().map(|file| file.size))
        .saturating_add(total(structural.values().map(|blob| blob.size)));
    if bytes > options.max_volume_bytes {
        return Err(Error::VolumeTooBig {
            bytes,
            limit: options.max_volume_bytes,
        });
    }
    Ok(())
}

/// The archives one volume will hold for entries of the given sizes, in
/// order (protocol §5.5).
fn archive_batches(
    directory: &str,
    sizes: impl IntoIterator<Item = u64>,
    options: &WriteOptions,
) -> Vec<ArchiveBatch> {
    let sizes: Vec<u64> = sizes.into_iter().collect();
    split(&sizes, options.max_archive_bytes)
        .into_iter()
        .enumerate()
        .map(|(index, range)| ArchiveBatch {
            path: archive_path(directory, index, options.archive),
            range,
        })
        .collect()
}

/// Describe the structural archives for the manifest (protocol §5.3).
fn meta_archives(batches: &[ArchiveBatch], blobs: &[&Structural]) -> Vec<MetaArchive> {
    batches
        .iter()
        .map(|batch| {
            let entries = &blobs[batch.range.clone()];
            let sizes = || entries.iter().map(|blob| blob.size);
            MetaArchive {
                file: batch.path.clone(),
                blobs: count(entries.len()),
                bytes: total(sizes()),
                max_blob: sizes().max().unwrap_or_default(),
            }
        })
        .collect()
}

/// Write the payload archives of one volume, leaving complete ones alone
/// (protocol §5.2, §5.5).
fn write_payload_archives(
    dir: &Path,
    files: &[&File],
    batches: &[ArchiveBatch],
    source: &dyn BlobSource,
    options: &WriteOptions,
) -> Result<(), Error> {
    for batch in batches {
        let entries = &files[batch.range.clone()];
        let expected = expected_files(entries);
        if archive_is_complete(dir, batch, &expected) {
            continue;
        }
        let mut writer =
            ArchiveWriter::create(dir.join(&batch.path), options.archive).map_err(Error::Io)?;
        for file in entries {
            let mut reader = open_payload(source, file)?;
            let written = writer
                .add_reader(&file.path, file.size, &mut reader)
                .map_err(Error::Io)?;
            check_hash(file, Hash::from_bytes(written))?;
        }
        writer.finish().map_err(Error::Io)?;
    }
    Ok(())
}

/// Write the structural archives of one volume, leaving complete ones
/// alone (protocol §5.2, §5.5).
fn write_meta_archives(
    dir: &Path,
    blobs: &[&Structural],
    batches: &[ArchiveBatch],
    source: &dyn BlobSource,
    options: &WriteOptions,
) -> Result<(), Error> {
    for batch in batches {
        let entries = &blobs[batch.range.clone()];
        let expected = expected_blobs(entries);
        if archive_is_complete(dir, batch, &expected) {
            continue;
        }
        let mut writer =
            ArchiveWriter::create(dir.join(&batch.path), options.archive).map_err(Error::Io)?;
        for blob in entries {
            writer
                .add(&blob.path, &blob.bytes(source)?)
                .map_err(Error::Io)?;
        }
        writer.finish().map_err(Error::Io)?;
    }
    Ok(())
}

/// Write payload files as plain files at their logical paths: every file
/// for `layout = "tree"`, the large ones beside the archives otherwise
/// (protocol §5.2, §5.5).
///
/// Each is streamed to `<path>.tmp`, checked against its hash, and renamed,
/// so a medium never holds a partial file under its final name. One that
/// is already there with its size and hash is left alone, so an
/// interrupted export resumes (protocol §5.5).
///
/// On ISO media a file of `part_from` bytes or more is cut into parts
/// instead (protocol §5.8), with the same resumption.
fn write_loose(
    dir: &Path,
    files: &[&File],
    source: &dyn BlobSource,
    options: &WriteOptions,
) -> Result<(), Error> {
    for file in files {
        let path = plain_path(dir, &file.path)?;
        if options.part_from > 0 && file.size >= options.part_from {
            write_parts(&path, file, source, options.part_size)?;
            continue;
        }
        if is_written(&path, file) {
            continue;
        }
        let mut temporary = path.clone().into_os_string();
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        let reader = open_payload(source, file)?;
        let (actual, _) = Hash::of_reader(Copy {
            reader: reader.take(file.size),
            sink: fs::File::create(&temporary)?,
        })?;
        if let Err(error) = check_hash(file, actual) {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        fs::File::open(&temporary)?.sync_all()?;
        fs::rename(&temporary, &path)?;
    }
    Ok(())
}

/// Write `file` as parts of `part_size` bytes beside `path`, unless they
/// are already there and join to it (protocol §5.8). A whole copy left by
/// an export for another medium is removed.
fn write_parts(
    path: &Path,
    file: &File,
    source: &dyn BlobSource,
    part_size: u64,
) -> Result<(), Error> {
    let _ = fs::remove_file(path);
    if let Some(found) = crate::parts::find(path)
        && found.len() as u64 == crate::parts::count(file.size, part_size)
        && found.iter().enumerate().all(|(index, part)| {
            let expected = if index + 1 == found.len() {
                file.size - part_size * index as u64
            } else {
                part_size
            };
            fs::metadata(part).is_ok_and(|meta| meta.len() == expected)
        })
        && Hash::of_reader(crate::parts::Joined::new(found))
            .is_ok_and(|(hash, _)| hash == file.sha256)
    {
        return Ok(());
    }
    let reader = open_payload(source, file)?;
    let cutter = crate::parts::Cutter::new(path, part_size);
    let mut copy = Copy {
        reader: reader.take(file.size),
        sink: cutter,
    };
    let actual = match Hash::of_reader(&mut copy) {
        Ok((actual, _)) => actual,
        Err(error) => {
            copy.sink.abandon();
            return Err(error.into());
        }
    };
    if let Err(error) = check_hash(file, actual) {
        copy.sink.abandon();
        return Err(error);
    }
    copy.sink.finish()?;
    Ok(())
}

/// Whether `path` already holds `file`: its size, then its hash.
fn is_written(path: &Path, file: &File) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() == file.size)
        && fs::File::open(path)
            .and_then(Hash::of_reader)
            .is_ok_and(|(hash, _)| hash == file.sha256)
}

/// Write `bytes` at `logical` below `dir`, creating the directories it
/// needs.
fn write_plain(dir: &Path, logical: &str, bytes: &[u8]) -> Result<(), Error> {
    fs::write(plain_path(dir, logical)?, bytes)?;
    Ok(())
}

/// The path of `logical` below `dir`, with its directories created.
fn plain_path(dir: &Path, logical: &str) -> Result<PathBuf, Error> {
    let path = dir.join(logical);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(path)
}

/// Open the blob of a payload file, checking that the source's size is
/// the one the plan lists.
fn open_payload<'a>(
    source: &'a dyn BlobSource,
    file: &File,
) -> Result<Box<dyn BlobRead + 'a>, Error> {
    let (reader, len) = source
        .open(&file.sha256)?
        .ok_or(Error::MissingBlob(file.sha256))?;
    if len != file.size {
        return Err(Error::SizeMismatch {
            hash: file.sha256,
            listed: file.size,
            actual: len,
        });
    }
    Ok(reader)
}

/// Fail unless the bytes written hash to the file's listed `sha256`.
fn check_hash(file: &File, actual: Hash) -> Result<(), Error> {
    if actual == file.sha256 {
        Ok(())
    } else {
        Err(Error::HashMismatch {
            expected: file.sha256,
            actual,
        })
    }
}

/// A reader that writes everything it yields to `sink`, so one pass
/// both hashes and copies.
struct Copy<R, W> {
    reader: R,
    sink: W,
}

impl<R: io::Read, W: io::Write> io::Read for Copy<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.reader.read(buf)?;
        self.sink.write_all(&buf[..n])?;
        Ok(n)
    }
}

/// The entries a payload archive should hold, for the resume check
/// (protocol §5.5).
fn expected_files(files: &[&File]) -> Vec<Expected> {
    files
        .iter()
        .map(|file| Expected {
            path: file.path.clone(),
            size: file.size,
            sha256: *file.sha256.as_bytes(),
        })
        .collect()
}

/// The entries a structural archive should hold, for the resume check
/// (protocol §5.5).
fn expected_blobs(blobs: &[&Structural]) -> Vec<Expected> {
    blobs
        .iter()
        .map(|blob| Expected {
            path: blob.path.clone(),
            size: blob.size,
            sha256: *blob.hash.as_bytes(),
        })
        .collect()
}

/// Whether every planned archive of the volume is already complete, so a
/// re-run writes none of them (protocol §5.5).
fn all_archives_complete(
    dir: &Path,
    files: &[&File],
    payload_batches: &[ArchiveBatch],
    blobs: &[&Structural],
    meta_batches: &[ArchiveBatch],
) -> bool {
    let payload = payload_batches
        .iter()
        .all(|batch| archive_is_complete(dir, batch, &expected_files(&files[batch.range.clone()])));
    payload
        && meta_batches.iter().all(|batch| {
            archive_is_complete(dir, batch, &expected_blobs(&blobs[batch.range.clone()]))
        })
}

/// Whether `batch` already exists under its final name and holds every
/// entry it should (protocol §5.5).
///
/// An archive that cannot be read is rewritten rather than trusted.
fn archive_is_complete(dir: &Path, batch: &ArchiveBatch, expected: &[Expected]) -> bool {
    let path = dir.join(&batch.path);
    if !path.is_file() {
        return false;
    }
    let limit = expected
        .iter()
        .map(|entry| entry.size)
        .max()
        .unwrap_or_default()
        .saturating_add(1);
    resume::check(&path, expected, limit).is_ok_and(|verdict| verdict.complete)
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
/// (protocol §5.5), a file at a time: its text is never built (R74).
fn write_manifest(dir: &Path, volume: &Volume) -> Result<(), Error> {
    volume.validate().map_err(Error::Volume)?;
    let temporary = dir.join(MANIFEST_TMP);
    let written = (|| -> Result<(), Error> {
        let mut file = io::BufWriter::with_capacity(1 << 16, fs::File::create(&temporary)?);
        volume.to_writer(&mut file).map_err(Error::Volume)?;
        let file = file
            .into_inner()
            .map_err(|error| Error::Io(error.into_error()))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, dir.join(VOLUME_JSON))?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Write `README.txt`, the human instructions beside `volume.json`
/// (protocol §5.2). It is written after the manifest, so a volume with a
/// manifest but no README is still a finished one.
fn write_readme(dir: &Path) -> Result<(), Error> {
    fs::write(dir.join(README_FILE), README)?;
    Ok(())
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
