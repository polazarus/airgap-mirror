//! The `agm import` command: reading a volume directory and applying its
//! transitions (protocol §5.5, §6.1, §6.3 and §7).
//!
//! The archives are only transport; the signed `volume.json` is the
//! authority (protocol §5.5). [`run`] parses it, collects what the volume
//! holds — a payload entry by its listed logical path, a structural entry
//! by the `<hh><h12>` prefix of its path — stages the blobs a kept root
//! reaches, and then applies the transitions one at a time.
//!
//! Reading is the attack surface, so every entry is matched by name, read
//! no further than the manifest's sizes allow, and staged only after its
//! bytes hash to what it claims. An entry that matches nothing is counted
//! and dropped, and an archive that is gone leaves holes rather than
//! failing the volume (protocol §5.5).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use agm_archive::reader::{self, Limits};
use agm_core::fsio::{BoundedError, read_bounded};
use agm_core::root::Root;
use agm_core::store::Hash;
use agm_core::tree::{EntryKind, Node};
use agm_core::volume::{Transition, Volume};
#[cfg(test)]
use agm_import::import::STAGING_DIR;
use agm_import::{Error as ImportError, ImportStore};

use jiff::Timestamp;

use crate::{NEWEST_SIGNATURE_FILE, SIGNATURE_FILE, VOLUME_FILE};

/// What one import run did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// One line per transition: `<repository> <seq> <tid-or-dash> <status>`.
    pub lines: Vec<String>,
    /// Lines for stderr: a transition that failed, or a result that is
    /// recorded but not live yet.
    pub notes: Vec<String>,
    /// Whether a transition failed for a reason other than waiting for its
    /// base.
    pub failed: bool,
    /// How many transitions moved their repository forward.
    pub applied: u64,
    /// How many transitions the repository is not at a base of.
    pub waiting: u64,
    /// How many blobs the run staged.
    pub staged: u64,
    /// How many entries matched neither a payload file nor a structural
    /// blob, and were dropped.
    pub ignored: u64,
    /// The fingerprint of the trusted signer whose signature was accepted.
    pub signer: Option<String>,
}

impl Report {
    /// Whether no transition failed.
    #[must_use]
    pub fn ok(&self) -> bool {
        !self.failed
    }

    /// The summary line: `applied <n>, waiting <m>, staged <k> blobs`.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "applied {}, waiting {}, staged {} blobs",
            self.applied, self.waiting, self.staged
        )
    }
}

/// Check `volume.json.sig` beside the manifest against the trust store of
/// the site's groups and policy, and the age bound (protocol §9.2), and
/// return what was accepted.
///
/// The signature file is read no further than [`agm_sign::MAX_SIGNATURE`]
/// bytes, since it comes from the same media as the payload. An empty trust
/// store accepts nothing: a site trusts no volume before `agm trust add`.
///
/// `manifest` is the site's copy of `volume.json`, read as a stream once
/// for its trust statements and once per signature checked (R74).
fn check_signature(
    volume_dir: &Path,
    manifest: &Path,
    store_dir: &Path,
) -> Result<(agm_sign::Accepted, Option<String>), String> {
    let path = volume_dir.join(SIGNATURE_FILE);
    let signature =
        read_bounded(&path, agm_sign::MAX_SIGNATURE as u64).map_err(|error| match error {
            BoundedError::Missing => format!("bad-signature: {} is missing", path.display()),
            BoundedError::TooLarge { limit } => format!(
                "bad-signature: {} is larger than {limit} bytes",
                path.display(),
            ),
            BoundedError::Io(error) => format!("reading {}: {error}", path.display()),
        })?;
    // The volume's trust statements first, each under the policy of its
    // epoch; then the volume's own signatures under the result (protocol
    // §9.3).
    let (state, changed, note) = crate::trust_chain::apply(store_dir, manifest)?;
    if state.trust.fingerprints().is_empty() {
        return Err("untrusted-signer: the trust store is empty; run `agm trust add` first".into());
    }
    let accepted = newest_signature(store_dir)
        .and_then(|newest| {
            agm_sign::verify_volume_file(
                &signature,
                manifest,
                &state.trust,
                &state.groups,
                &state.policy,
                newest,
            )
        })
        .map_err(|error| format!("{}: {error}", signature_code(&error)))?;
    if changed {
        crate::trust_chain::save_state(store_dir, &state)?;
    }
    Ok((accepted, note))
}

/// The creation time of the newest signature the store accepted, if any.
fn newest_signature(store_dir: &Path) -> Result<Option<Timestamp>, agm_sign::Error> {
    let path = store_dir.join(NEWEST_SIGNATURE_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => text
            .trim()
            .parse::<Timestamp>()
            .map(Some)
            .map_err(|error| agm_sign::Error::Trust(format!("{}: {error}", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(agm_sign::Error::Trust(format!(
            "{}: {error}",
            path.display()
        ))),
    }
}

/// Advance the store's newest accepted signature time to `created`, if it
/// is newer.
fn record_newest_signature(store_dir: &Path, created: Timestamp) -> Result<(), String> {
    let newest = newest_signature(store_dir).map_err(|error| error.to_string())?;
    if newest.is_some_and(|newest| newest >= created) {
        return Ok(());
    }
    let path = store_dir.join(NEWEST_SIGNATURE_FILE);
    agm_core::fsio::write_atomic(&path, format!("{created}\n").as_bytes())
        .map_err(|error| format!("writing {}: {error}", path.display()))
}

/// The protocol §6.5 code of a rejected signature.
fn signature_code(error: &agm_sign::Error) -> &'static str {
    match error {
        agm_sign::Error::Untrusted
        | agm_sign::Error::NotSignedByCertificate
        | agm_sign::Error::Revoked { .. } => "untrusted-signer",
        agm_sign::Error::PolicyNotMet { .. } | agm_sign::Error::NotAccepted { .. } => {
            "policy-not-met"
        }
        agm_sign::Error::TooOld { .. } => "signature-too-old",
        _ => "bad-signature",
    }
}

/// What one run staged from the volume. Only hashes are kept: every
/// entry is streamed into staging as it is read (protocol §6.2).
#[derive(Debug, Default)]
struct Collected {
    /// Payload blobs: the entries whose bytes hash to a listed file.
    payload: BTreeSet<Hash>,
    /// Structural blobs: the entries whose bytes hash to the `<hh><h12>`
    /// prefix of their path.
    structural: BTreeSet<Hash>,
    /// The structural blobs this run placed in staging, as opposed to ones
    /// an earlier volume left there; only these are taken back when they
    /// turn out not to be reachable.
    placed: BTreeSet<Hash>,
    /// Entries that matched nothing and were not used.
    ignored: u64,
}

/// What `agm import` did: each volume, in the order given, with its report
/// or why it failed, then the end of the run.
pub struct RunAll {
    /// Each volume directory and what importing it did.
    pub volumes: Vec<(PathBuf, Result<Report, crate::Error>)>,
    /// The end of the run ([`end_run`]), or why it failed.
    pub ended: Result<Ended, crate::Error>,
}

/// `agm import`: import the volumes `paths` name (`crate::volume::dirs`),
/// each in turn, into the store in `store_dir`; one that fails does not
/// stop the others, which may not need it. With `expect_digest`, the one
/// volume must have that digest (modes.md §3.1). A `volume.json` larger
/// than `max_manifest` bytes is refused unread (protocol §6.1). Then end
/// the run at `now` ([`end_run`]).
///
/// # Errors
/// Returns [`Error::Volume`](crate::Error::Volume) when a path holds no
/// volume, or a digest is given for several volumes; nothing is imported
/// then.
pub fn run_all(
    paths: &[PathBuf],
    store_dir: &Path,
    verify: bool,
    retention: jiff::SignedDuration,
    expect_digest: Option<&str>,
    max_manifest: u64,
    now: Timestamp,
) -> Result<RunAll, crate::Error> {
    let dirs = crate::volume::dirs(paths)?;
    if dirs.len() > 1 && expect_digest.is_some() {
        return Err(crate::Error::Volume(
            "--expect-digest names one volume; import the others in their own run".to_string(),
        ));
    }
    let volumes: Vec<(PathBuf, Result<Report, crate::Error>)> = dirs
        .into_iter()
        .map(|dir| {
            let report = run_text(&dir, store_dir, verify, max_manifest, expect_digest)
                .map_err(crate::Error::Import);
            (dir, report)
        })
        .collect();
    let applied = volumes
        .iter()
        .any(|(_, report)| report.as_ref().is_ok_and(|report| report.applied > 0));
    Ok(RunAll {
        ended: end_run(store_dir, now, retention, applied),
        volumes,
    })
}

/// How an import run ended (protocol §6.3 step 8).
#[derive(Debug)]
pub struct Ended {
    /// The staged volumes dropped, older than the pending retention.
    pub pruned: agm_import::Pruned,
    /// The collection of the main store, when the run applied a
    /// transition (protocol §7.4); `damaged` when it removed nothing
    /// because a kept root could not be read.
    pub collected: Option<agm_import::gc::GcReport>,
}

/// End an import run over the store in `store_dir`, after its volumes: drop
/// the staged volumes older than `retention` at `now`, then every staged
/// blob no remaining staged volume lists (protocol §6.3 step 8, §6.4);
/// then, when the run `applied` a transition, remove every main-store blob
/// no kept root reaches, as `agm gc` does (§7.4). Staging goes first, so a
/// dropped volume's kept roots no longer hold blobs in the main store.
///
/// [`run`] forgets a volume once none of its transitions can apply any
/// more, so this is what drops the staging copies of what applied: after a
/// run, staging holds only the volumes still waiting, and their blobs. A
/// run that applied nothing changed no kept root, so it collects nothing.
///
/// # Errors
/// Returns [`Error::Import`](crate::Error::Import) when the store cannot be opened or
/// staging cannot be read or pruned.
pub fn end_run(
    store_dir: &Path,
    now: Timestamp,
    retention: jiff::SignedDuration,
    applied: bool,
) -> Result<Ended, crate::Error> {
    let store = ImportStore::open(store_dir)?;
    let pruned = store
        .prune_staging(now, retention)
        .map_err(|error| crate::Error::Import(error.to_string()))?;
    let collected = if applied { Some(store.gc()?) } else { None };
    Ok(Ended { pruned, collected })
}

/// Import the volume in `volume_dir` into the store in `store_dir`, and
/// report what each transition did.
///
/// `verify` re-reads what was staged before the main store is written, the
/// way `agm export` re-reads the medium it wrote (protocol §5.8); the
/// `--no-verify` flag turns that off.
///
/// Nothing is read from the archives, and nothing is staged, until the
/// signatures over the exact bytes of `volume.json` satisfy the site's
/// trust store (protocol §6.1 check 2, §9.2).
///
/// # Errors
/// Returns [`Error::Import`](crate::Error::Import) when the manifest cannot be read or
/// parsed, its signature is missing or not accepted (the message starts
/// with the protocol §6.5 code), an archive cannot be scanned, a blob
/// cannot be staged or committed, or a repository state cannot be read.
pub fn run(volume_dir: &Path, store_dir: &Path, verify: bool) -> Result<Report, crate::Error> {
    run_limited(volume_dir, store_dir, verify, crate::DEFAULT_MAX_MANIFEST)
}

/// [`run`], refusing a `volume.json` larger than `max_manifest` bytes
/// before anything else is read (protocol §6.1, R77).
///
/// # Errors
/// As [`run`]; a larger `volume.json` is a `parse-error`.
pub fn run_limited(
    volume_dir: &Path,
    store_dir: &Path,
    verify: bool,
    max_manifest: u64,
) -> Result<Report, crate::Error> {
    run_text(volume_dir, store_dir, verify, max_manifest, None).map_err(crate::Error::Import)
}

/// [`run_limited`], its errors as text.
fn run_text(
    volume_dir: &Path,
    store_dir: &Path,
    verify: bool,
    max_manifest: u64,
    expect_digest: Option<&str>,
) -> Result<Report, String> {
    // `volume.json` is copied off the medium once, under the bound, and
    // everything below reads the copy: the signatures are checked over the
    // bytes that are parsed and staged, whatever the medium does meanwhile,
    // and the text is never held (R74).
    let copy = Incoming::new(store_dir)?;
    crate::copy_manifest(volume_dir, &copy.path, max_manifest)?;
    #[cfg(test)]
    tests::AFTER_COPY.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    if let Some(expected) = expect_digest {
        crate::volume::check_digest_of(&copy.path, expected, max_manifest)?;
    }
    let (verification, trust_note) = check_signature(volume_dir, &copy.path, store_dir)?;
    let volume = crate::parse_manifest(&copy.path, max_manifest).map_err(|error| {
        // The message names the copy; the operator knows the medium's file.
        error.replacen(
            &copy.path.display().to_string(),
            &volume_dir.join(VOLUME_FILE).display().to_string(),
            1,
        )
    })?;
    let outcome = import_parsed(volume_dir, store_dir, verify, &volume, &verification, copy).map(
        |mut report| {
            report.notes.splice(0..0, trust_note);
            report
        },
    );
    // The outcome is kept for the next report (protocol §4.3 `imports`);
    // failing to keep it is said, and undoes nothing.
    let entry = crate::imports::Entry::of(&volume, &outcome);
    match (outcome, crate::imports::append(store_dir, &entry)) {
        (Ok(mut report), Err(note)) => {
            report.notes.push(note);
            Ok(report)
        }
        (Err(error), Err(note)) => Err(format!("{error}\n{note}")),
        (outcome, Ok(())) => outcome,
    }
}

/// [`run_text`] past the parsed manifest: stage, verify and apply.
fn import_parsed(
    volume_dir: &Path,
    store_dir: &Path,
    verify: bool,
    volume: &Volume,
    verification: &agm_sign::Accepted,
    copy: Incoming,
) -> Result<Report, String> {
    let store = ImportStore::open(store_dir).map_err(|error| error.to_string())?;

    let mut collected = Collected::default();
    let expected = payload_files(volume);
    scan_volume(volume_dir, volume, &store, &expected, &mut collected)?;

    // A structural blob is authenticated by being reachable from a root in
    // `keep`, not by being listed, so only the reachable ones are used
    // (protocol §5.2, §6.1); the others this run staged are taken back.
    let reachable = reachable(volume, &collected.structural, &store)?;
    let Collected {
        payload,
        structural,
        placed,
        ignored,
    } = collected;
    for hash in placed.difference(&reachable) {
        if !payload.contains(hash) {
            store
                .unstage(hash)
                .map_err(|error| format!("unstaging {hash}: {error}"))?;
        }
    }
    let structural_hashes: Vec<Hash> = structural.intersection(&reachable).copied().collect();
    let hashes: Vec<Hash> = payload
        .iter()
        .chain(&structural_hashes)
        .copied()
        .collect::<BTreeSet<Hash>>()
        .into_iter()
        .collect();
    let mut report = Report {
        staged: count(hashes.len()),
        ignored,
        signer: Some(
            verification
                .signers
                .iter()
                .map(|signer| signer.fingerprint.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        ),
        ..Report::default()
    };
    if verify {
        verify_staged(&store, &hashes)?;
    }
    // `apply` commits the transition's listed files; a structural blob is
    // not one of them, so moving the reachable ones into the main store is
    // this command's step (protocol §6.3 step 2).
    store
        .commit_staged_all(&structural_hashes)
        .map_err(|error| format!("committing the structural blobs: {error}"))?;
    store
        .stage_volume_copy(volume, &copy.take())
        .map_err(|error| format!("staging the manifest: {error}"))?;
    apply_staged(&store, volume, &mut report)?;
    record_newest_signature(store_dir, verification.created)?;
    Ok(report)
}

/// The site's copy of the manifest being imported, removed unless it is
/// staged.
struct Incoming {
    path: std::path::PathBuf,
    kept: bool,
}

impl Incoming {
    fn new(store_dir: &Path) -> Result<Self, String> {
        let path = ImportStore::incoming_manifest(store_dir)
            .map_err(|error| format!("staging the manifest: {error}"))?;
        Ok(Self { path, kept: false })
    }

    /// The path, for staging; the file is no longer removed.
    fn take(mut self) -> std::path::PathBuf {
        self.kept = true;
        std::mem::take(&mut self.path)
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if !self.kept {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The payload files of the volume by hash, with the size they must have
/// (protocol §5.3).
///
/// The hash is the key and the path is not kept: a candidate names its blob
/// by the `files/<hh>/<h12>` prefix of its path, which is the protocol's
/// fallback match (§6.1), so no path of the volume is held (check C5).
///
/// A git bundle is one of them: it is staged as a blob, and applying its
/// transition brings its objects in (protocol §6.3 step 1).
fn payload_files(volume: &Volume) -> BTreeMap<Hash, u64> {
    let mut files = BTreeMap::new();
    for transition in &volume.transitions {
        for file in &transition.files {
            files.insert(file.sha256, file.size);
        }
    }
    files
}

/// Collect the payload and structural blobs of the volume from every file
/// under its directory, streaming each into staging (protocol §6.1).
///
/// A file whose path ends with a listed payload path, or has the shape
/// `meta/<hh>/<h12>-<name>`, is a candidate as it is: payload files may
/// travel outside the archives, and a scanner may have extracted an
/// archive anywhere below the volume. Any other file that is a ZIP or tar
/// archive by its content is read entry by entry under the same rule,
/// whatever its name, so an archive repacked under another name still
/// counts. A listed archive that cannot be read fails the import, as
/// before; any other file that cannot be read is skipped.
///
/// Each candidate is read no further than its own limit: its listed size
/// plus one for a payload file, the largest `max_blob` of the `meta`
/// archives plus one for a structural blob. A payload file already
/// collected from another copy is not read again.
///
/// # Errors
/// Returns the message for stderr when the directory or a listed archive
/// cannot be read, or staging cannot be written.
fn scan_volume(
    volume_dir: &Path,
    volume: &Volume,
    store: &ImportStore,
    expected: &BTreeMap<Hash, u64>,
    collected: &mut Collected,
) -> Result<(), String> {
    let meta_limit = volume
        .meta
        .iter()
        .map(|meta| meta.max_blob)
        .max()
        .unwrap_or_default()
        .saturating_add(1);
    let payload_limit = expected
        .values()
        .copied()
        .max()
        .unwrap_or_default()
        .saturating_add(1);
    let limits = Limits {
        max_entry_bytes: meta_limit.max(payload_limit),
    };
    let listed: BTreeSet<&str> = volume
        .archives
        .iter()
        .map(String::as_str)
        .chain(volume.meta.iter().map(|meta| meta.file.as_str()))
        .collect();
    let mut candidate = Candidate {
        store,
        expected,
        meta_limit,
        collected,
    };
    // Parts of a file cut for ISO media, by the file's path (protocol
    // §5.8): joined once every file is seen.
    let mut cut: BTreeMap<String, Vec<(u32, PathBuf)>> = BTreeMap::new();
    for (relative, path) in volume_files(volume_dir)? {
        if let Some((whole, index)) = agm_export::parts::split_part(&relative)
            && candidate.wanted(whole)
        {
            // By logical path, so parts extracted or moved apart still
            // join (protocol §6.1).
            cut.entry(logical_suffix(whole).to_string())
                .or_default()
                .push((index, path));
            continue;
        }
        if candidate.wanted(&relative) {
            let mut file = fs::File::open(&path)
                .map_err(|error| format!("reading {}: {error}", path.display()))?;
            candidate
                .offer(&relative, &mut file)
                .map_err(|error| format!("reading {}: {error}", path.display()))?;
            continue;
        }
        if reader::Source::sniff(&path).is_none() {
            candidate.collected.ignored += 1;
            continue;
        }
        match reader::scan(&path, limits, |entry| {
            let entry_path = entry.path().to_string();
            candidate.offer(&entry_path, entry)
        }) {
            Ok(summary) => candidate.collected.ignored += count(summary.skipped.len()),
            Err(error) if listed.contains(relative.as_str()) => {
                return Err(format!("reading {}: {error}", path.display()));
            }
            Err(_) => candidate.collected.ignored += 1,
        }
    }
    // A file is joined from parts 1, 2, … without a gap; a missing or
    // damaged part fails its size or hash, and the file stays a hole.
    for (whole, mut found) in cut {
        found.sort();
        let run: Vec<PathBuf> = found
            .into_iter()
            .enumerate()
            .take_while(|(position, (index, _))| *index as usize == position + 1)
            .map(|(_, (_, path))| path)
            .collect();
        candidate
            .offer(&whole, &mut agm_export::parts::Joined::new(run))
            .map_err(|error| format!("joining the parts of {whole}: {error}"))?;
    }
    Ok(())
}

/// Every regular file below the volume directory, with its path relative
/// to it, sorted, leaving out the manifest, its signature, the README and
/// the temporary files of an unfinished write. Links are not followed.
///
/// # Errors
/// Returns the message for stderr when a directory cannot be read.
fn volume_files(volume_dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut files = Vec::new();
    let mut stack = vec![(volume_dir.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|error| format!("reading {}: {error}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("reading {}: {error}", dir.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let kind = entry
                .file_type()
                .map_err(|error| format!("reading {}: {error}", entry.path().display()))?;
            if kind.is_dir() {
                stack.push((entry.path(), relative));
            } else if kind.is_file() && !skipped(&prefix, &name) {
                files.push((relative, entry.path()));
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Whether a file named `name` in the directory `prefix` of the volume is
/// not a candidate: the manifest, its signature and the README at the top,
/// and anywhere the temporary files an unfinished write leaves (protocol
/// §5.5), `.tmp-*` and `*.tmp` whatever their case.
fn skipped(prefix: &str, name: &str) -> bool {
    let top = prefix.is_empty() && [VOLUME_FILE, SIGNATURE_FILE, "README.txt"].contains(&name);
    let temporary = name.starts_with(".tmp")
        || Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("tmp"));
    top || temporary
}

/// The logical path a candidate stands for: its last three segments,
/// `files/<hh>/<h12>-<name>` or `meta/<hh>/<h12>-<name>`, wherever it was
/// extracted (protocol §6.1).
fn logical_suffix(path: &str) -> &str {
    let mut cut = path.len();
    for _ in 0..3 {
        match path[..cut].rfind('/') {
            Some(slash) => cut = slash,
            None => return path,
        }
    }
    &path[cut + 1..]
}

/// The first 60 bits of the hash a payload logical path names, from its
/// `files/<hh>/<h12>` prefix, or `git/` for a bundle (protocol §5.2).
///
/// The hex digits must be lowercase, as [`Hash::from_hex`] requires.
fn payload_prefix(path: &str) -> Option<[u8; 7]> {
    let rest = path
        .strip_prefix("files/")
        .or_else(|| path.strip_prefix("git/"))?;
    let (hh, tail) = rest.split_once('/')?;
    if hh.len() != 2 || tail.len() < 12 {
        return None;
    }
    let mut hex = [0u8; 14];
    hex[..2].copy_from_slice(hh.as_bytes());
    hex[2..].copy_from_slice(&tail.as_bytes()[..12]);
    let mut out = [0u8; 7];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = (digit(hex[i * 2])? << 4) | digit(hex[i * 2 + 1])?;
    }
    Some(out)
}

/// One lowercase hex digit.
fn digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// What a candidate file or archive entry is checked against.
struct Candidate<'a> {
    store: &'a ImportStore,
    expected: &'a BTreeMap<Hash, u64>,
    meta_limit: u64,
    collected: &'a mut Collected,
}

impl Candidate<'_> {
    /// Whether a plain file at `path` is a candidate as it is.
    fn wanted(&self, path: &str) -> bool {
        let logical = logical_suffix(path);
        self.payload(logical).is_some() || structural_prefix(logical).is_some()
    }

    /// The listed blob a logical path names, with its size: the first 60
    /// bits of the path's `<hh><h12>` prefix are the first 60 bits of its
    /// hash, so they select a contiguous range of the expected files
    /// (protocol §5.2, §6.1).
    ///
    /// Two listed blobs that share a 60-bit prefix are not told apart here;
    /// the entry then fails its hash check and stays a hole, which is what
    /// a misnamed file gets anyway.
    fn payload(&self, logical: &str) -> Option<(Hash, u64)> {
        let prefix = payload_prefix(logical)?;
        let mut low = [0u8; 32];
        low[..7].copy_from_slice(&prefix);
        let mut high = [0xffu8; 32];
        high[..7].copy_from_slice(&prefix);
        self.expected
            .range(Hash::from_bytes(low)..=Hash::from_bytes(high))
            .next()
            .map(|(&hash, &size)| (hash, size))
    }

    /// Offer one candidate: stage it when its bytes are what its path
    /// says, and count it as ignored otherwise. Altered bytes are never
    /// stored: dropping the incoming copy removes them, and the file stays
    /// a hole (protocol §6.1).
    fn offer(&mut self, path: &str, reader: &mut dyn Read) -> std::io::Result<()> {
        let logical = logical_suffix(path);
        if let Some((hash, size)) = self.payload(logical) {
            if self.collected.payload.contains(&hash) {
                return Ok(());
            }
            let Some(incoming) =
                receive_entry(self.store, &mut reader.take(size.saturating_add(1)))?
            else {
                self.collected.ignored += 1;
                return Ok(());
            };
            if incoming.size() != size || incoming.hash() != hash {
                self.collected.ignored += 1;
                return Ok(());
            }
            self.store.keep(incoming).map_err(std::io::Error::other)?;
            self.collected.payload.insert(hash);
            return Ok(());
        }
        let Some(prefix) = structural_prefix(logical) else {
            self.collected.ignored += 1;
            return Ok(());
        };
        let Some(incoming) = receive_entry(self.store, &mut reader.take(self.meta_limit))? else {
            self.collected.ignored += 1;
            return Ok(());
        };
        let hash = incoming.hash();
        if incoming.size() >= self.meta_limit || !hash.to_hex().starts_with(&prefix) {
            self.collected.ignored += 1;
            return Ok(());
        }
        if self.store.keep(incoming).map_err(std::io::Error::other)? {
            self.collected.placed.insert(hash);
        }
        self.collected.structural.insert(hash);
        Ok(())
    }
}

/// Stream one archive entry into staging.
///
/// An entry that cannot be read to its end, such as one whose ZIP checksum
/// fails, was altered in transit: it is `None`, a hole, and the rest of
/// the archive is still read (protocol §5.5). Only a failure to write
/// staging is an error.
///
/// # Errors
/// Returns an error if staging cannot be written.
fn receive_entry(
    store: &ImportStore,
    entry: &mut dyn Read,
) -> std::io::Result<Option<agm_import::Incoming>> {
    let mut watched = Watched {
        inner: entry,
        failed: false,
    };
    match store.receive(&mut watched) {
        Ok(incoming) => Ok(Some(incoming)),
        Err(_) if watched.failed => Ok(None),
        Err(error) => Err(std::io::Error::other(error)),
    }
}

/// A reader that remembers whether its source failed, to tell a damaged
/// entry from a staging write error.
struct Watched<'a> {
    /// The entry being read.
    inner: &'a mut dyn Read,
    /// Whether a read from it failed.
    failed: bool,
}

impl Read for Watched<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf).inspect_err(|_| self.failed = true)
    }
}

/// Every root, tree node and leaf reachable from the transitions' kept
/// roots, taking the blobs the volume staged and those the store already
/// has (protocol §6.1, §6.3 step 4). Nodes are read one at a time.
///
/// # Errors
/// Returns the message for stderr when the main store cannot be read.
fn reachable(
    volume: &Volume,
    structural: &BTreeSet<Hash>,
    store: &ImportStore,
) -> Result<BTreeSet<Hash>, String> {
    let mut seen = BTreeSet::new();
    let mut stack: Vec<Hash> = volume
        .transitions
        .iter()
        .flat_map(|transition| transition.keep.iter().copied())
        .collect();
    while let Some(hash) = stack.pop() {
        if !seen.insert(hash) {
            continue;
        }
        let Some(bytes) = held(structural, store, &hash)? else {
            // A structural blob that is neither in the volume nor in the
            // store: its subtree is unknown until a later volume brings it.
            continue;
        };
        if let Ok(text) = std::str::from_utf8(&bytes)
            && let Ok(root) = Root::from_cjson(text)
        {
            stack.push(root.tree);
            continue;
        }
        let Ok(node) = Node::decode(&bytes) else {
            // A leaf, and nothing is below it.
            continue;
        };
        match node {
            Node::Directory(entries) => {
                for entry in entries {
                    if entry.kind == EntryKind::File {
                        seen.insert(entry.hash);
                    } else {
                        stack.push(entry.hash);
                    }
                }
            }
            Node::Bucket { children, .. } => {
                stack.extend(children.into_iter().map(|child| child.hash));
            }
        }
    }
    Ok(seen)
}

/// The bytes of the structural blob `hash`: from what the volume staged,
/// or else from the main store. A large payload leaf is never read: the
/// walk only asks for roots and nodes, and for leaves it knows only the
/// hash.
///
/// # Errors
/// Returns the message for stderr when staging or the main store cannot
/// be read.
fn held(
    structural: &BTreeSet<Hash>,
    store: &ImportStore,
    hash: &Hash,
) -> Result<Option<Vec<u8>>, String> {
    if structural.contains(hash) {
        return store.read_staged(hash).map_err(|error| error.to_string());
    }
    store.store().get(hash).map_err(|error| error.to_string())
}

/// The `<hh><h12>` of a structural logical path `meta/<hh>/<h12>-<name>`,
/// or `None` when the path does not have that shape (protocol §5.2, §6.1).
fn structural_prefix(path: &str) -> Option<String> {
    let mut segments = path.split('/');
    if segments.next()? != "meta" {
        return None;
    }
    let shard = segments.next()?;
    let name = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let prefix = name.split_once('-')?.0;
    if shard.len() != 2 || prefix.len() != 12 {
        return None;
    }
    let hex = format!("{shard}{prefix}");
    if !hex.bytes().all(is_lower_hex) {
        return None;
    }
    Some(hex)
}

/// Whether `byte` is a lowercase hex digit.
const fn is_lower_hex(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

/// Re-read every staged blob and check it against its hash, the way
/// `agm export` re-reads the medium it wrote (protocol §5.8, §6.2).
///
/// # Errors
/// Returns the message for stderr when a staged blob cannot be read or
/// does not hash to its name.
fn verify_staged(store: &ImportStore, hashes: &[Hash]) -> Result<(), String> {
    for hash in hashes {
        let blob = store
            .open_staged(hash)
            .map_err(|error| format!("reading the staged copy of {hash}: {error}"))?
            .ok_or_else(|| format!("the staged copy of {hash} is gone"))?;
        let (actual, _size) = Hash::of_reader(blob)
            .map_err(|error| format!("reading the staged copy of {hash}: {error}"))?;
        if actual != *hash {
            return Err(format!("the staged copy of {hash} hashes to {actual}"));
        }
    }
    Ok(())
}

/// What became of one staged transition in this run.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome {
    /// Not tried yet, or waiting for its base or for a carry volume.
    Waiting,
    /// It moved its repository forward; `false` when the result is
    /// recorded but not live (protocol §6.3 step 4).
    Applied(bool),
    /// A replay or an older snapshot, which changes nothing.
    Ignored,
    /// A seed of a repository the site has no state for, not started: it
    /// would serve what a subscribed view of its upstream serves (B20).
    Overlaps(String),
    /// A git bundle it needs is lost: it stays staged (protocol §6.3).
    Held(String),
    /// It failed, with the message.
    Failed(String),
}

/// Apply every staged transition that can apply, until none can, and
/// report those of `current` (protocol §6.3).
///
/// The candidates are the transitions of every staged volume, `current`
/// included, so a volume that arrived before its base, or before the
/// carries it `needs`, applies in the run that brings the missing piece.
/// They are tried highest `result.seq` first, and after each one that
/// applies the search starts over, since the state moved. A transition of
/// an earlier volume is tried only while it would move its repository
/// forward; one of `current` is always tried, so an exact replay still
/// fills holes. A transition that `needs` carries applies with their
/// files, and only once every volume it names is staged. Carries
/// themselves only bring files (protocol §5.3): a carry of `current` at
/// the snapshot its repository is at brings them as a late copy.
///
/// Volumes none of whose transitions can apply any more are forgotten.
///
/// # Errors
/// Returns the message for stderr when staging or a state document cannot
/// be read.
fn apply_staged(store: &ImportStore, current: &Volume, report: &mut Report) -> Result<(), String> {
    let staged = store.staged_volumes().map_err(|error| error.to_string())?;
    let is_current =
        |volume: &Volume| volume.bundle == current.bundle && volume.volume == current.volume;
    let mut candidates: Vec<(&Volume, &Transition)> = staged
        .iter()
        .flat_map(|volume| volume.transitions.iter().map(move |t| (volume, t)))
        .filter(|(_, transition)| !transition.is_carry())
        .collect();
    // Repositories with a state (subscribed) first, so that one the
    // operator subscribed wins over a view of the same upstream that a
    // seed would start (B20); then the highest result first.
    let mut subscribed = BTreeSet::new();
    for (_, transition) in &candidates {
        if state_seq(store, &transition.repository)?.is_some() {
            subscribed.insert(transition.repository.clone());
        }
    }
    candidates.sort_by_key(|(_, transition)| {
        (
            !subscribed.contains(&transition.repository),
            std::cmp::Reverse(transition.result.seq),
        )
    });
    let mut outcomes = vec![Outcome::Waiting; candidates.len()];
    'search: loop {
        for (index, (volume, transition)) in candidates.iter().enumerate() {
            if outcomes[index] != Outcome::Waiting {
                continue;
            }
            let before = state_seq(store, &transition.repository)?;
            if !is_current(volume) && before.is_none_or(|seq| transition.result.seq <= seq) {
                outcomes[index] = Outcome::Ignored;
                continue;
            }
            let Some(whole) = with_carries(store, &staged, transition) else {
                continue;
            };
            outcomes[index] = match store.apply(volume, &whole) {
                Ok(applied) if transition.result.seq > before.unwrap_or(0) => {
                    outcomes[index] = Outcome::Applied(applied.activated);
                    continue 'search;
                }
                Ok(_) => Outcome::Ignored,
                Err(ImportError::WaitingForBase(_)) => Outcome::Waiting,
                Err(error @ ImportError::BundleMissing { .. }) => Outcome::Held(error.to_string()),
                Err(error @ ImportError::ViewOverlap { .. }) if before.is_none() => {
                    Outcome::Overlaps(error.to_string())
                }
                Err(error) => Outcome::Failed(error.to_string()),
            };
        }
        break;
    }
    // The lines of `current`, in manifest order, then what else applied.
    for transition in &current.transitions {
        // `staged` holds the current manifest too, equal to `current`.
        let found = candidates
            .iter()
            .position(|(volume, candidate)| is_current(volume) && *candidate == transition);
        let outcome = found.map_or(Outcome::Waiting, |index| outcomes[index].clone());
        if transition.is_carry() {
            report_line(report, transition, "carried");
        } else {
            report_outcome(report, transition, &outcome, true);
        }
    }
    for (index, (volume, transition)) in candidates.iter().enumerate() {
        if !is_current(volume) && matches!(outcomes[index], Outcome::Applied(_)) {
            report_outcome(report, transition, &outcomes[index], false);
        }
    }
    // A carry of the current volume at the very snapshot its repository is
    // at is a late copy: it brings its files on its own, filling holes,
    // after the transition it belonged to applied (protocol §6.3, R95).
    for transition in current.transitions.iter().filter(|t| t.is_carry()) {
        let at_result = store
            .state(&transition.repository)
            .map_err(|error| format!("{}: {error}", transition.repository))?
            .is_some_and(|state| {
                state.seq == transition.result.seq && state.root == Some(transition.result.root)
            });
        if at_result {
            store
                .apply(current, transition)
                .map_err(|error| format!("{}: {error}", transition.repository))?;
        }
    }
    for volume in &staged {
        if spent(store, volume)? {
            store
                .unstage_volume(&volume.bundle, volume.volume)
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// `transition` with the files of the carries it `needs`, or `None` while
/// a volume it names is not staged (protocol §5.3, §6.3). The files come
/// as the online history records the whole transition: the carries' in
/// volume order, then its own, so its `tid` is the one a repair line names
/// (protocol §4.2.2, I4).
fn with_carries(
    store: &ImportStore,
    staged: &[Volume],
    transition: &Transition,
) -> Option<Transition> {
    let mut files = Vec::new();
    let mut needs = transition.needs.clone();
    needs.sort_by_key(|need| need.volume);
    for need in &needs {
        if !store.volume_staged(&need.bundle, need.volume) {
            return None;
        }
        let volume = staged
            .iter()
            .find(|volume| volume.bundle == need.bundle && volume.volume == need.volume)?;
        for carry in &volume.transitions {
            if carry.is_carry()
                && carry.repository == transition.repository
                && carry.result == transition.result
            {
                files.extend(carry.files.iter().cloned());
            }
        }
    }
    files.extend(transition.files.iter().cloned());
    Some(Transition {
        files,
        needs: Vec::new(),
        ..transition.clone()
    })
}

/// Whether no transition of `volume` can apply any more: each repository
/// is unsubscribed or already at or past its result.
fn spent(store: &ImportStore, volume: &Volume) -> Result<bool, String> {
    for transition in &volume.transitions {
        if state_seq(store, &transition.repository)?.is_some_and(|seq| seq < transition.result.seq)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The sequence number of a subscribed repository, `None` for one with no
/// state.
fn state_seq(store: &ImportStore, repository: &str) -> Result<Option<u64>, String> {
    store
        .state(repository)
        .map(|state| state.map(|state| state.seq))
        .map_err(|error| format!("{repository}: {error}"))
}

/// Record the line, notes and counts of one transition's outcome.
///
/// A transition that failed prints its error and no status line, since
/// none of the statuses is true of it; the run then fails. Only the
/// current volume's transitions count as waiting.
fn report_outcome(report: &mut Report, transition: &Transition, outcome: &Outcome, current: bool) {
    let status = match outcome {
        Outcome::Applied(activated) => {
            report.applied += 1;
            if !activated {
                report.notes.push(format!(
                    "{} {} {}: the result root is held until its structural data is present",
                    transition.repository,
                    transition.result.seq,
                    tid_or_dash(transition)
                ));
            }
            "applied"
        }
        Outcome::Ignored => "ignored",
        Outcome::Overlaps(why) => {
            report.notes.push(format!(
                "{} {} {}: not started: {why}",
                transition.repository,
                transition.result.seq,
                tid_or_dash(transition)
            ));
            "ignored"
        }
        Outcome::Waiting => {
            if current {
                report.waiting += 1;
            }
            "waiting"
        }
        Outcome::Held(why) => {
            if current {
                report.waiting += 1;
            }
            report.notes.push(format!(
                "{} {} {}: not applied: {why}",
                transition.repository,
                transition.result.seq,
                tid_or_dash(transition)
            ));
            "waiting"
        }
        Outcome::Failed(error) => {
            report.failed = true;
            report.notes.push(format!(
                "{} {} {}: {error}",
                transition.repository,
                transition.result.seq,
                tid_or_dash(transition)
            ));
            return;
        }
    };
    report_line(report, transition, status);
}

/// Add the status line `<repository> <seq> <tid-or-dash> <status>`.
fn report_line(report: &mut Report, transition: &Transition, status: &str) {
    report.lines.push(format!(
        "{} {} {} {status}",
        transition.repository,
        transition.result.seq,
        tid_or_dash(transition)
    ));
}

/// The transition id, or `-` when the transition is not valid enough to
/// have one (protocol §4.2.2).
fn tid_or_dash(transition: &Transition) -> String {
    transition.tid().unwrap_or_else(|_| "-".to_string())
}

/// A count as a `u64`.
fn count(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

#[allow(clippy::missing_panics_doc, reason = "tests assert, which fail loudly")]
#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use jiff::Timestamp;

    use crate::NEWEST_SIGNATURE_FILE;
    use std::path::Path;

    use agm_core::build::{SnapshotFile, SnapshotSpec, build_snapshot};
    use agm_core::naming::{self, Category};
    use agm_core::root::{Kind, Root};
    use agm_core::store::{Hash, Store};
    use agm_core::tree::{self, Entry};
    use agm_core::volume::{Base, File, FileKind, Transition};
    use agm_export::{BuiltVolume, VolumePlan, WriteOptions, write_volume};
    use agm_import::ImportStore;

    use super::run;

    const CREATED: &str = "2026-12-08T19:47:50Z";
    const BUNDLE: &str = "20261208T1947Z-3f2a9c1e";
    const REPOSITORY: &str = "crates-top5000";
    const PAYLOAD: &[u8] = b"crate bytes";
    const INDEX: &[u8] = b"Package: serde\nVersion: 1.0.210\n";

    /// A temporary directory of the test, cleaned first and not made,
    /// removed with the guard.
    fn temp_dir(name: &str) -> agm_testutil::TestDir {
        agm_testutil::TestDir::unmade(&format!("cli-import-{name}"))
    }

    /// A byte length as a `u64`.
    fn length(bytes: &[u8]) -> u64 {
        u64::try_from(bytes.len()).expect("fits in a u64")
    }

    /// An online store holding one tiny snapshot, and the volume exported
    /// from it: one payload file and one structural index, so the volume
    /// has both kinds of archive (protocol §5.2).
    fn exported(dir: &Path) -> (BuiltVolume, Hash, Hash) {
        exported_with(dir, PAYLOAD)
    }

    /// As [`exported`], with `bytes` as the crate file.
    fn exported_with(dir: &Path, bytes: &[u8]) -> (BuiltVolume, Hash, Hash) {
        exported_as(dir, bytes, &WriteOptions::default())
    }

    /// As [`exported_with`], written with `options`.
    fn exported_as(dir: &Path, bytes: &[u8], options: &WriteOptions) -> (BuiltVolume, Hash, Hash) {
        let store = Store::open(&dir.join("online")).expect("open the online store");
        let payload = Hash::of(bytes);
        store.insert(&payload, bytes).expect("insert the payload");
        let index = Hash::of(INDEX);
        store.insert(&index, INDEX).expect("insert the index");
        // The tree is written with `write_node` and the snapshot over the
        // same files with `build_snapshot`; the tree bytes are a function
        // of the file set, so the snapshot names the nodes written here.
        let host = tree::write_node(
            &store,
            vec![
                Entry::file("Packages", index, length(INDEX)),
                Entry::file("serde-1.0.210.crate", payload, length(bytes)),
            ],
        )
        .expect("write the host directory");
        let tree_hash = tree::write_node(
            &store,
            vec![Entry::tree(
                "index.crates.io",
                host,
                length(INDEX).saturating_add(length(bytes)),
            )],
        )
        .expect("write the top tree");
        let root = build_snapshot(
            &store,
            &SnapshotSpec {
                repository: REPOSITORY.to_string(),
                kind: Kind::Cargo,
                seq: 1,
                created: CREATED.to_string(),
                upstream_point: "index".to_string(),
                parent: None,
                files: vec![
                    SnapshotFile {
                        path: "index.crates.io/Packages".to_string(),
                        hash: index,
                        size: length(INDEX),
                    },
                    SnapshotFile {
                        path: "index.crates.io/serde-1.0.210.crate".to_string(),
                        hash: payload,
                        size: length(bytes),
                    },
                ],
                view: None,
            },
        )
        .expect("build the snapshot");
        let text = store
            .get(&root)
            .expect("read the root")
            .expect("the root is stored");
        let document =
            Root::from_cjson(std::str::from_utf8(&text).expect("the root is text")).expect("parse");
        assert_eq!(
            document.tree, tree_hash,
            "the snapshot names the tree write_node wrote"
        );

        let path = naming::logical_path(
            Category::Payload,
            &payload,
            "serde-1.0.210.crate",
            None,
            false,
        );
        let plan = VolumePlan {
            bundle: BUNDLE.to_string(),
            volume: 1,
            volumes: 1,
            created: CREATED.to_string(),
            transitions: vec![Transition {
                repository: REPOSITORY.to_string(),
                bases: vec![None],
                result: Base { seq: 1, root },
                keep: vec![root],
                needs: Vec::new(),
                files: vec![File {
                    kind: FileKind::Blob,
                    path,
                    sha256: payload,
                    size: length(bytes),
                    repo: None,
                    prerequisites: Vec::new(),
                    tips: Vec::new(),
                }],
            }],
            structural: BTreeSet::from([root, tree_hash, index]),
            trust: Vec::new(),
        };
        let built = write_volume(plan.clone(), &store, &dir.join("media"), options)
            .expect("write the volume");
        crate::testing::sign(&built.path);
        (built, root, payload)
    }

    #[test]
    fn a_large_payload_streams_into_a_file() {
        // Larger than `inline_max` (3 KiB), so the store keeps it under
        // `objects/`; it travels archive → staging → store in chunks.
        let bytes: Vec<u8> = (0..3 * 1024 * 1024 + 7)
            .map(|index: u32| (index.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let dir = temp_dir("large");
        let (built, _root, payload) = exported_with(&dir, &bytes);
        let site = dir.join("site");
        crate::testing::trust(&site);
        let report = run(&built.path, &site, true).expect("import the volume");
        assert!(report.ok(), "{:?}", report.notes);
        let hex = payload.to_hex();
        let object = site
            .join(agm_import::import::STORE_DIR)
            .join(agm_core::store::OBJECTS_DIR)
            .join(&hex[..2])
            .join(&hex[2..]);
        assert_eq!(fs::read(&object).expect("the payload is a file"), bytes);
        // Nothing half-received is left behind.
        let incoming = site.join(super::STAGING_DIR).join("incoming");
        let left = fs::read_dir(&incoming).map_or(0, Iterator::count);
        assert_eq!(left, 0, "temporary files left in {}", incoming.display());
    }

    #[test]
    fn an_altered_payload_leaves_nothing_staged() {
        let dir = temp_dir("altered");
        let (built, _root, payload) = exported(&dir);
        // Rewrite every payload archive entry with other bytes of the same
        // length: the archive still reads, but the hash does not match.
        for archive in &built.manifest.archives {
            let path = built.path.join(archive);
            let mut data = fs::read(&path).expect("read the archive");
            if let Some(at) = data
                .windows(PAYLOAD.len())
                .position(|window| window == PAYLOAD)
            {
                data[at] ^= 0x20;
                fs::write(&path, data).expect("write the archive");
            }
        }
        let site = dir.join("site");
        crate::testing::trust(&site);
        let report = run(&built.path, &site, true).expect("the import runs");
        let staging = site.join(super::STAGING_DIR);
        assert!(
            !ImportStore::open(&site)
                .expect("open the site")
                .staged(&payload),
            "altered bytes were staged"
        );
        assert!(report.ignored > 0, "the altered entry is ignored");
        let incoming = staging.join("incoming");
        assert_eq!(fs::read_dir(&incoming).map_or(0, Iterator::count), 0);
    }

    /// Import `volume` into a fresh site and check that its one transition
    /// applied with nothing missing.
    fn imports_whole(volume: &Path, site: &Path, payload: Hash) {
        crate::testing::trust(site);
        let report = run(volume, site, true).expect("import the volume");
        assert!(report.ok(), "{:?}", report.notes);
        assert!(
            report
                .summary()
                .starts_with("applied 1, waiting 0, staged "),
            "{}",
            report.summary()
        );
        let imported = ImportStore::open(site).expect("open the site");
        let state = imported.state(REPOSITORY).unwrap().unwrap();
        assert_eq!(state.missing, Vec::new());
        assert!(imported.store().contains(&payload).unwrap());
    }

    #[test]
    fn a_tree_layout_volume_imports() {
        let dir = temp_dir("tree-layout");
        let options = WriteOptions {
            layout: agm_archive::options::Layout::Tree,
            ..WriteOptions::default()
        };
        let (built, _root, payload) = exported_as(&dir, PAYLOAD, &options);
        assert_eq!(built.manifest.archives, Vec::<String>::new());
        assert_eq!(built.manifest.meta[0].file, "meta");
        imports_whole(&built.path, &dir.join("site"), payload);
    }

    #[test]
    fn a_payload_file_beside_the_archives_imports() {
        let dir = temp_dir("loose");
        let options = WriteOptions {
            loose_above: 1,
            ..WriteOptions::default()
        };
        let (built, _root, payload) = exported_as(&dir, PAYLOAD, &options);
        let path = &built.manifest.transitions[0].files[0].path;
        assert!(built.path.join(path).is_file());
        assert_eq!(built.manifest.archives, Vec::<String>::new());
        imports_whole(&built.path, &dir.join("site"), payload);

        // A scanner removes it: the transition still applies, and the
        // file is a hole.
        fs::remove_file(built.path.join(path)).unwrap();
        let site = dir.join("site-scanned");
        crate::testing::trust(&site);
        let report = run(&built.path, &site, true).expect("import the volume");
        assert_eq!(report.applied, 1, "{report:?}");
        let state = ImportStore::open(&site)
            .unwrap()
            .state(REPOSITORY)
            .unwrap()
            .unwrap();
        assert_eq!(state.missing, vec![payload]);
    }

    #[test]
    fn a_file_cut_into_parts_imports_joined_and_a_lost_part_is_a_hole() {
        use agm_export::parts::part_path;

        let dir = temp_dir("parts");
        let bytes: Vec<u8> = (0..5000u32).map(|n| (n % 241) as u8).collect();
        let mut options = WriteOptions {
            loose_above: 1,
            ..WriteOptions::default()
        };
        agm_export::media::Media::Iso { capacity: 1 << 30 }.apply(&mut options);
        options.part_from = 1024;
        options.part_size = 1024;
        let (built, _root, payload) = exported_as(&dir, &bytes, &options);
        let path = &built.manifest.transitions[0].files[0].path;
        assert!(!built.path.join(path).exists());
        assert!(built.path.join(part_path(path, 5)).is_file());
        // Parts scattered below the volume, as a carousel or a scanner may
        // leave them: matched by their path's end, like any file.
        let moved = built.path.join("landed").join(part_path(path, 2));
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::rename(built.path.join(part_path(path, 2)), &moved).unwrap();
        imports_whole(&built.path, &dir.join("site"), payload);

        // `agm join` puts the file back whole for a scanner, then import
        // takes it as a plain file.
        fs::rename(&moved, built.path.join(part_path(path, 2))).unwrap();
        let done = crate::media::join(&built.path).unwrap();
        assert_eq!(done.joined, std::slice::from_ref(path));
        assert_eq!(fs::read(built.path.join(path)).unwrap(), bytes);
        assert!(!built.path.join(part_path(path, 1)).exists());
        imports_whole(&built.path, &dir.join("site-joined"), payload);

        // Cut again, and lose part 3: the transition applies with a hole.
        fs::remove_file(built.path.join(path)).unwrap();
        let built = exported_as(&dir, &bytes, &options).0;
        fs::remove_file(built.path.join(part_path(path, 3))).unwrap();
        let joined = crate::media::join(&built.path).unwrap();
        assert_eq!(joined.joined.len() + joined.bad.len(), 1, "{joined:?}");
        let site = dir.join("site-lost");
        crate::testing::trust(&site);
        let report = run(&built.path, &site, true).expect("import the volume");
        assert_eq!(report.applied, 1, "{report:?}");
        let state = ImportStore::open(&site)
            .unwrap()
            .state(REPOSITORY)
            .unwrap()
            .unwrap();
        assert_eq!(state.missing, vec![payload]);
    }

    #[test]
    fn an_extracted_or_renamed_archive_still_imports() {
        let dir = temp_dir("extracted");
        let (built, _root, payload) = exported(&dir);
        // A scanner extracts the payload archive somewhere below the
        // volume and removes it, and the structural archive is renamed.
        let archive = built.path.join(&built.manifest.archives[0]);
        let out = built.path.join("scanned").join("payload-0001");
        agm_archive::reader::scan(
            &archive,
            agm_archive::reader::Limits {
                max_entry_bytes: 1 << 20,
            },
            |entry| {
                let target = out.join(entry.path());
                fs::create_dir_all(target.parent().unwrap())?;
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes)?;
                fs::write(target, bytes)
            },
        )
        .unwrap();
        fs::remove_file(&archive).unwrap();
        let meta = built.path.join(&built.manifest.meta[0].file);
        fs::rename(&meta, built.path.join("meta").join("renamed.bin")).unwrap();
        imports_whole(&built.path, &dir.join("site"), payload);
    }

    /// R92: the payload archive repacked as a tar below a long extraction
    /// directory, so every path is over 100 bytes, as GNU tar writes it
    /// (long-name entries) and in pax format (`path` records), still
    /// imports whole.
    #[test]
    fn a_tar_repacked_with_long_paths_imports_whole() {
        for pax in [false, true] {
            let dir = temp_dir(if pax { "repacked-pax" } else { "repacked-gnu" });
            let (built, _root, payload) = exported(&dir);
            let archive = built.path.join(&built.manifest.archives[0]);
            let prefix = format!("extracted-{}", "x".repeat(100));
            let mut builder = tar::Builder::new(Vec::new());
            agm_archive::reader::scan(
                &archive,
                agm_archive::reader::Limits {
                    max_entry_bytes: 1 << 20,
                },
                |entry| {
                    let path = format!("{prefix}/{}", entry.path());
                    assert!(path.len() > 100);
                    let mut bytes = Vec::new();
                    entry.read_to_end(&mut bytes)?;
                    let mut header = if pax {
                        builder.append_pax_extensions([("path", path.as_bytes())])?;
                        let mut header = tar::Header::new_ustar();
                        header.set_path("short")?;
                        header
                    } else {
                        tar::Header::new_gnu()
                    };
                    header.set_size(bytes.len() as u64);
                    header.set_mode(0o644);
                    if pax {
                        header.set_cksum();
                        builder.append(&header, &bytes[..])
                    } else {
                        builder.append_data(&mut header, &path, &bytes[..])
                    }
                },
            )
            .unwrap();
            let tar = builder.into_inner().unwrap();
            fs::remove_file(&archive).unwrap();
            fs::write(archive.with_file_name("repacked.tar"), tar).unwrap();
            imports_whole(&built.path, &dir.join("site"), payload);
        }
    }

    #[test]
    fn a_volume_roundtrips_from_export_to_import() {
        let dir = temp_dir("roundtrip");
        let (built, root, payload) = exported(&dir);
        let tid = built.manifest.transitions[0]
            .tid()
            .expect("the transition has a tid");

        // The volume imports into a fresh store that trusts its signer: the
        // transition applies, its root is live and its payload file is in
        // the store.
        let site = dir.join("site");
        crate::testing::trust(&site);
        let report = run(&built.path, &site, true).expect("import the volume");
        assert!(report.ok(), "{:?}", report.notes);
        assert_eq!(
            report.signer.as_deref(),
            Some(crate::testing::key().fingerprint().as_str())
        );
        assert_eq!(report.summary(), "applied 1, waiting 0, staged 5 blobs");
        assert_eq!(report.lines, vec![format!("{REPOSITORY} 1 {tid} applied")]);
        assert_eq!(report.ignored, 0, "every entry of the volume is used");
        {
            let imported = ImportStore::open(&site).expect("open the site");
            let state = imported
                .state(REPOSITORY)
                .expect("read the state")
                .expect("the repository has a state");
            assert_eq!(state.repository, REPOSITORY);
            assert_eq!(state.seq, 1);
            assert_eq!(state.root, Some(root));
            assert_eq!(state.live, Some(root));
            assert_eq!(state.keep, vec![root]);
            assert_eq!(state.missing, Vec::new());
            assert!(
                imported
                    .store()
                    .contains(&payload)
                    .expect("contains the payload")
            );
            assert!(imported.store().contains(&root).expect("contains the root"));
            let verification = imported.verify().expect("verify the store");
            assert!(verification.ok(), "{:?}", verification.problems);
        }

        // The end of the run drops the staging copies of what applied: the
        // site holds only its store (protocol §6.3 step 8, R64). The
        // structural blobs left staging as they were committed; the payload
        // file's copy is the one left.
        let now = Timestamp::now();
        let ended = super::end_run(&site, now, jiff::SignedDuration::from_hours(24), true)
            .expect("end the run");
        assert_eq!((ended.pruned.volumes, ended.pruned.blobs), (0, 1));
        // And collects the main store, which holds only what the kept root
        // reaches (protocol §7.4, R63).
        let collected = ended.collected.expect("a transition applied");
        assert_eq!((collected.removed, collected.damaged), (0, false));
        {
            let imported = ImportStore::open(&site).expect("open the site");
            assert_eq!(imported.staged_volumes().expect("list"), Vec::new());
            assert_eq!(imported.staged_count().expect("count"), 0);
            assert!(imported.verify().expect("verify the store").ok());
        }

        // A second import of the same volume is a replay: nothing moves and
        // nothing is lost (protocol §6.3).
        let again = run(&built.path, &site, true).expect("import again");
        assert!(again.ok(), "{:?}", again.notes);
        assert_eq!(again.summary(), "applied 0, waiting 0, staged 5 blobs");
        assert_eq!(again.lines, vec![format!("{REPOSITORY} 1 {tid} ignored")]);
        {
            let imported = ImportStore::open(&site).expect("reopen the site");
            let state = imported
                .state(REPOSITORY)
                .expect("read the state")
                .expect("the repository has a state");
            assert_eq!(state.seq, 1);
            assert_eq!(state.live, Some(root));
            assert_eq!(state.missing, Vec::new());
        }

        // A volume whose payload archive was lost still applies: the file
        // becomes a hole, and the root goes live because its structural
        // data is complete (protocol §5.5 case 4, §7.1).
        fs::remove_file(built.path.join("payload/0001.zip")).expect("remove the payload archive");
        let holes = dir.join("site-without-payload");
        crate::testing::trust(&holes);
        let report = run(&built.path, &holes, true).expect("import the partial volume");
        assert!(report.ok(), "{:?}", report.notes);
        assert_eq!(report.summary(), "applied 1, waiting 0, staged 4 blobs");
        let without = ImportStore::open(&holes).expect("open the site");
        let state = without
            .state(REPOSITORY)
            .expect("read the state")
            .expect("the repository has a state");
        assert_eq!(state.seq, 1);
        assert_eq!(state.root, Some(root));
        assert_eq!(state.live, Some(root), "a hole does not hold the root back");
        assert_eq!(state.missing, vec![payload]);
        assert!(
            !without
                .store()
                .contains(&payload)
                .expect("contains the payload")
        );
        let verification = without.verify().expect("verify the store");
        assert!(verification.ok(), "{:?}", verification.problems);
    }

    /// One volume with a seed of each of two cargo views of the upstream
    /// `crates-io`, over the same tree: what a channel seed carries when
    /// both views are configured (B20).
    fn two_views_volume(dir: &Path) -> BuiltVolume {
        let store = Store::open(&dir.join("online")).expect("open the online store");
        let index = Hash::of(INDEX);
        let file = SnapshotFile {
            path: "index.crates.io/Packages".to_string(),
            hash: index,
            size: length(INDEX),
        };
        store.insert(&index, INDEX).expect("insert the index");
        let mut structural = BTreeSet::from([index]);
        let mut transitions = Vec::new();
        for repository in ["crates-full", "crates-top"] {
            let root = build_snapshot(
                &store,
                &SnapshotSpec {
                    repository: repository.to_string(),
                    kind: Kind::Cargo,
                    seq: 1,
                    created: CREATED.to_string(),
                    upstream_point: "index".to_string(),
                    parent: None,
                    files: vec![file.clone()],
                    view: Some(agm_core::root::View {
                        upstream: "crates-io".to_string(),
                        suites: Vec::new(),
                        repositories: Vec::new(),
                    }),
                },
            )
            .expect("build the snapshot");
            let text = store.get(&root).expect("read").expect("the root");
            let tree = Root::from_cjson(std::str::from_utf8(&text).expect("text"))
                .expect("parse")
                .tree;
            structural.extend([root, tree]);
            transitions.push(Transition {
                repository: repository.to_string(),
                bases: vec![None],
                result: Base { seq: 1, root },
                keep: vec![root],
                needs: Vec::new(),
                files: Vec::new(),
            });
        }
        let plan = VolumePlan {
            bundle: BUNDLE.to_string(),
            volume: 1,
            volumes: 1,
            created: CREATED.to_string(),
            transitions,
            structural,
            trust: Vec::new(),
        };
        let built = write_volume(plan, &store, &dir.join("media"), &WriteOptions::default())
            .expect("write the volume");
        crate::testing::sign(&built.path);
        built
    }

    #[test]
    fn a_seed_starts_one_view_of_an_upstream_and_a_subscription_chooses_it() {
        let dir = temp_dir("views");
        let built = two_views_volume(&dir);

        // A fresh site starts the first view and not the second, with a
        // note: the import does not fail for a choice it did not make.
        let site = dir.join("site");
        crate::testing::trust(&site);
        let report = run(&built.path, &site, true).expect("import");
        assert!(report.ok(), "{:?}", report.notes);
        assert_eq!(report.lines.len(), 2, "{:?}", report.lines);
        assert!(report.lines[0].ends_with(" applied"), "{:?}", report.lines);
        assert!(
            report.lines[0].starts_with("crates-full 1 "),
            "{:?}",
            report.lines
        );
        assert!(report.lines[1].ends_with(" ignored"), "{:?}", report.lines);
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.starts_with("crates-top 1 ")
                    && note.contains("not started: view-overlap: crates-top and crates-full")),
            "{:?}",
            report.notes
        );
        let imported = ImportStore::open(&site).expect("open the site");
        assert!(imported.state("crates-top").expect("state").is_none());
        drop(imported);

        // A site that subscribed to the second view first gets that one.
        let chosen = dir.join("chosen");
        crate::testing::trust(&chosen);
        ImportStore::open(&chosen)
            .expect("open")
            .set_structural_missing("crates-top", &[])
            .expect("subscribe");
        let report = run(&built.path, &chosen, true).expect("import");
        assert!(report.ok(), "{:?}", report.notes);
        let imported = ImportStore::open(&chosen).expect("open the site");
        assert_eq!(
            imported
                .state("crates-top")
                .expect("state")
                .map(|state| state.seq),
            Some(1)
        );
        assert!(imported.state("crates-full").expect("state").is_none());
        drop(imported);

        // Subscribing to both is the operator's mistake: the import fails,
        // naming both.
        let both = dir.join("both");
        crate::testing::trust(&both);
        let store = ImportStore::open(&both).expect("open");
        store
            .set_structural_missing("crates-full", &[])
            .expect("subscribe");
        store
            .set_structural_missing("crates-top", &[])
            .expect("subscribe");
        drop(store);
        let report = run(&built.path, &both, true).expect("import");
        assert!(!report.ok(), "{:?}", report.notes);
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("view-overlap: crates-top and crates-full")),
            "{:?}",
            report.notes
        );
    }

    #[test]
    fn no_verify_imports_without_reading_the_staged_copies() {
        let dir = temp_dir("no-verify");
        let (built, root, _payload) = exported(&dir);
        let site = dir.join("site");
        crate::testing::trust(&site);
        let report = run(&built.path, &site, false).expect("import the volume");
        assert!(report.ok(), "{:?}", report.notes);
        assert_eq!(report.summary(), "applied 1, waiting 0, staged 5 blobs");
        let imported = ImportStore::open(&site).expect("open the site");
        let state = imported
            .state(REPOSITORY)
            .expect("read the state")
            .expect("the repository has a state");
        assert_eq!(state.live, Some(root));
    }

    #[test]
    fn a_manifest_that_does_not_parse_is_refused() {
        let dir = temp_dir("bad-manifest");
        let volume = dir.join("agm-20261208T1947Z-3f2a9c1e-v1");
        fs::create_dir_all(&volume).expect("create the volume directory");
        fs::write(volume.join(super::VOLUME_FILE), r#"{"agm":"volume/1"}"#)
            .expect("write the manifest");
        // Signed and trusted, so the refusal is the parser's, not the
        // signature check's.
        crate::testing::sign(&volume);
        let site = dir.join("site");
        crate::testing::trust(&site);
        let error = run(&volume, &site, true).expect_err("refused").to_string();
        assert!(error.contains("volume.json"), "{error}");
        assert!(!error.starts_with("bad-signature"), "{error}");
    }

    /// Assert that importing `volume` into `site` is refused with `code`,
    /// and that nothing was staged or applied (protocol §6.1).
    fn assert_refused(volume: &Path, site: &Path, code: &str) {
        let error = run(volume, site, true)
            .expect_err("the volume is refused")
            .to_string();
        assert!(error.starts_with(&format!("{code}: ")), "{error}");
        let store = ImportStore::open(site).expect("open the site");
        assert_eq!(store.state(REPOSITORY).expect("read the state"), None);
        let staging = site.join(super::STAGING_DIR);
        let staged = fs::read_dir(&staging).map_or(0, |entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().is_file())
                .count()
        });
        assert_eq!(staged, 0, "nothing is staged from a refused volume");
    }

    thread_local! {
        /// Run once right after the import copies `volume.json`, to change
        /// the medium under it.
        pub(super) static AFTER_COPY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            std::cell::RefCell::new(None);
    }

    /// The import reads `volume.json` off the medium once: swapped after
    /// the copy, for garbage or for another signed manifest, it changes
    /// nothing, and the staged manifest is the bytes that were copied
    /// (R74).
    #[test]
    fn a_manifest_swapped_after_the_copy_changes_nothing() {
        let dir = temp_dir("swapped-manifest");
        let (built, _root, _payload) = exported(&dir);
        let manifest = built.path.join(super::VOLUME_FILE);
        let original = fs::read(&manifest).expect("the manifest");
        let site = dir.join("site");
        crate::testing::trust(&site);
        let swapped = manifest.clone();
        AFTER_COPY.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                fs::write(&swapped, b"{\"agm\":\"volume/1\"}").expect("swap the manifest");
            }));
        });
        let report = super::run_limited(&built.path, &site, true, crate::DEFAULT_MAX_MANIFEST)
            .expect("the copy imports");
        assert!(report.applied > 0);
        assert_eq!(
            fs::read(&manifest).expect("the swapped file"),
            b"{\"agm\":\"volume/1\"}"
        );
        // Applied whole, the volume is no longer staged; its copy is not
        // left behind either.
        let volumes = site
            .join(agm_import::import::STAGING_DIR)
            .join(agm_import::import::VOLUMES_DIR);
        let left: Vec<_> = fs::read_dir(&volumes)
            .expect("the staged volumes")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        assert_eq!(left, Vec::<std::ffi::OsString>::new());
        let store = ImportStore::open(&site).expect("open the site");
        let original =
            agm_core::volume::Volume::from_cjson(std::str::from_utf8(&original).expect("UTF-8"))
                .expect("the original manifest");
        assert_eq!(
            store
                .state(REPOSITORY)
                .expect("read the state")
                .map(|state| (state.seq, state.root)),
            Some((
                original.transitions[0].result.seq,
                Some(original.transitions[0].result.root)
            )),
            "the copied manifest's transition is applied"
        );
    }

    /// A `volume.json` larger than the limit is refused unread, as a
    /// `parse-error`, before its signature: nothing is staged; at the limit
    /// it imports (protocol §6.1, R77). `--expect-digest` and `agm sign`
    /// read it through the same bound.
    #[test]
    fn a_manifest_larger_than_the_limit_is_refused_unread() {
        let dir = temp_dir("max-manifest");
        let (built, _root, _payload) = exported(&dir);
        let manifest_bytes = fs::metadata(built.path.join(super::VOLUME_FILE))
            .expect("the manifest")
            .len();
        let site = dir.join("site");
        crate::testing::trust(&site);
        let error = super::run_limited(&built.path, &site, true, manifest_bytes - 1)
            .expect_err("refused")
            .to_string();
        assert!(error.starts_with("parse-error: "), "{error}");
        assert!(error.contains("--max-manifest"), "{error}");
        let store = ImportStore::open(&site).expect("open the site");
        assert_eq!(store.state(REPOSITORY).expect("read the state"), None);
        drop(store);
        let error = crate::volume::check_digest(&built.path, Some("00000"), manifest_bytes - 1)
            .expect_err("refused")
            .to_string();
        assert!(error.contains("parse-error: "), "{error}");
        let report = super::run_limited(&built.path, &site, true, manifest_bytes)
            .expect("imports at the limit");
        assert!(report.applied > 0);
    }

    #[test]
    fn an_unsigned_volume_is_refused() {
        let dir = temp_dir("unsigned");
        let (built, _root, _payload) = exported(&dir);
        fs::remove_file(built.path.join(crate::SIGNATURE_FILE)).expect("remove the signature");
        let site = dir.join("site");
        crate::testing::trust(&site);
        assert_refused(&built.path, &site, "bad-signature");
    }

    #[test]
    fn a_two_person_policy_needs_a_cosignature() {
        let dir = temp_dir("two-person");
        let (built, _root, _payload) = exported(&dir);
        let other = agm_sign::SigningKey::generate("Other <other@example.com>")
            .expect("generate another key");
        let site = dir.join("site");
        let mut trust = agm_sign::TrustStore::new();
        for (key, label) in [(crate::testing::key(), "first"), (&other, "second")] {
            let certificate = key.certificate_armored().expect("armor");
            trust
                .add(
                    agm_sign::TrustedKey::from_certificate(&certificate, label, CREATED)
                        .expect("entry"),
                )
                .expect("add");
        }
        crate::trust::save_trust(&site, &trust).expect("save the trust store");
        let policy = agm_sign::Policy::from_json(
            r#"{"agm":"trust-policy/1","accept":[{"all":[{"signers":2,"algorithms":[30]}]}]}"#,
        )
        .expect("policy");
        crate::trust::save_policy(&site, &agm_sign::Groups::default(), &policy).expect("save");
        assert_refused(&built.path, &site, "policy-not-met");

        // `agm cosign` appends the second signature.
        let manifest = fs::read(built.path.join(crate::VOLUME_FILE)).expect("read");
        let path = built.path.join(crate::SIGNATURE_FILE);
        let mut file = fs::read(&path).expect("read the signature");
        file.extend(other.sign_detached(&manifest).expect("sign"));
        fs::write(&path, file).expect("write");
        let report = run(&built.path, &site, true).expect("import");
        assert!(report.ok(), "{:?}", report.notes);
        let signers = report.signer.expect("the signers");
        assert!(signers.contains(&other.fingerprint()), "{signers}");
        assert!(
            signers.contains(&crate::testing::key().fingerprint()),
            "{signers}"
        );
    }

    #[test]
    fn a_volume_by_an_untrusted_signer_is_refused() {
        let dir = temp_dir("untrusted");
        let (built, _root, _payload) = exported(&dir);
        let other = agm_sign::SigningKey::generate("Other <other@example.com>")
            .expect("generate another key");
        let site = dir.join("site");
        crate::testing::trust_only(&site, &other);
        assert_refused(&built.path, &site, "untrusted-signer");
    }

    #[test]
    fn a_manifest_changed_after_signing_is_refused() {
        let dir = temp_dir("tampered");
        let (built, _root, _payload) = exported(&dir);
        let manifest = built.path.join(super::VOLUME_FILE);
        let text = fs::read_to_string(&manifest).expect("read the manifest");
        let tampered = text.replacen(REPOSITORY, "crates-top5001", 1);
        assert_ne!(text, tampered, "the manifest names the repository");
        fs::write(&manifest, tampered).expect("tamper with the manifest");
        let site = dir.join("site");
        crate::testing::trust(&site);
        let error = run(&built.path, &site, true)
            .expect_err("the volume is refused")
            .to_string();
        assert!(
            error.starts_with("bad-signature: ") || error.starts_with("untrusted-signer: "),
            "{error}"
        );
    }

    #[test]
    fn a_signature_older_than_the_age_bound_is_refused() {
        let dir = temp_dir("too-old");
        let (built, _root, _payload) = exported(&dir);
        let site = dir.join("site");
        crate::testing::trust(&site);
        // The site already accepted a volume signed 91 days from now, so a
        // signature made today is beyond the bound (protocol §9.2).
        let newest = Timestamp::now() + jiff::SignedDuration::from_hours(91 * 24);
        fs::write(site.join(NEWEST_SIGNATURE_FILE), format!("{newest}\n"))
            .expect("record a newer signature");
        assert_refused(&built.path, &site, "signature-too-old");
    }

    #[test]
    fn an_import_advances_the_newest_signature_time() {
        let dir = temp_dir("newest");
        let (built, _root, _payload) = exported(&dir);
        let site = dir.join("site");
        crate::testing::trust(&site);
        run(&built.path, &site, true).expect("import the volume");
        let read = |site: &Path| -> Timestamp {
            fs::read_to_string(site.join(NEWEST_SIGNATURE_FILE))
                .expect("the time is recorded")
                .trim()
                .parse()
                .expect("RFC 3339")
        };
        let first = read(&site);
        // An older time never replaces a newer one.
        let later = first + jiff::SignedDuration::from_hours(1);
        fs::write(site.join(NEWEST_SIGNATURE_FILE), format!("{later}\n")).expect("write");
        run(&built.path, &site, true).expect("import again");
        assert_eq!(read(&site), later);
    }

    #[test]
    fn an_empty_trust_store_accepts_nothing() {
        let dir = temp_dir("no-trust");
        let (built, _root, _payload) = exported(&dir);
        assert_refused(&built.path, &dir.join("site"), "untrusted-signer");
    }
}
