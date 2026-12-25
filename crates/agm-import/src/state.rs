//! Repository state (protocol §4.1): one CJSON document per repository.
//!
//! A document lives at `state/<repository>.json` below the site root and
//! holds the sequence number and root of the last applied transition, the
//! kept roots, the live root and the payload missing set. Sets are stored
//! sorted and unique; a missing root is written as JSON `null`.
//!
//! The document also carries the structural blobs that are not in the main
//! store yet (protocol §6.3 step 4). That list is not part of
//! [`RepoState`], which is the protocol 4.1 view; it is read from the
//! store with [`crate::ImportStore::structural_missing`] and drives
//! [`crate::ImportStore::apply`], which holds a root back from going live
//! while it is non-empty.
//!
//! It also keeps, for each applied transition that left holes, its `tid`
//! and the index of each hole in its `files` list, which is what a repair
//! line names (protocol §4.2.2, I4); a record keeps only the holes still in
//! the missing set, and goes when none is left.
//!
//! Documents are read and written with the strict CJSON parser and emitter
//! of [`crate::cjson`], so unknown fields are errors and the bytes are
//! canonical.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::cjson;
use agm_core::root::is_repository_id;
use agm_core::store::Hash;

use crate::error::Error;
use crate::fsutil;

/// The format tag of a repository state document (protocol §4.1).
pub const FORMAT: &str = "state/1";

/// The state of one repository (protocol §4.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoState {
    /// The repository id, a configuration key (protocol §1).
    pub repository: String,
    /// The sequence number of the last applied transition, or `0` before
    /// the first.
    pub seq: u64,
    /// The root of the last applied transition, or `None` before the
    /// first.
    pub root: Option<Hash>,
    /// The kept roots after the last transition, sorted and unique.
    pub keep: Vec<Hash>,
    /// The live root: normally `root`, but it can differ after a held
    /// activation or an explicit rollback (protocol §4.1, §7.2).
    pub live: Option<Hash>,
    /// The payload blobs reachable from the kept roots that never arrived
    /// intact (protocol §4.1), sorted and unique.
    pub missing: Vec<Hash>,
    /// The overlay tree of the live root, built for `missing` (protocol
    /// §7.3): `None` for a source type with no filtered path, or before a
    /// root is live. Written only when set.
    pub overlay: Option<Hash>,
}

impl RepoState {
    /// The state of a repository before its first transition: sequence
    /// `0`, no root, nothing kept or live, and nothing missing.
    #[must_use]
    pub fn at_nothing(repository: impl Into<String>) -> Self {
        Self {
            repository: repository.into(),
            seq: 0,
            root: None,
            keep: Vec::new(),
            live: None,
            missing: Vec::new(),
            overlay: None,
        }
    }

    /// Serialise the state as the CJSON document stored under
    /// `state/<repository>.json`.
    ///
    /// The six fields of [`RepoState`] are written; the structural list is
    /// not part of this view and is omitted, so a document that carries
    /// one reads back as a [`RepoState`] without it.
    ///
    /// # Errors
    /// Returns an error if the repository id is invalid, if `root` is set
    /// exactly when `seq` is not zero, or if CJSON cannot encode the
    /// value.
    pub fn to_cjson(&self) -> Result<String, Error> {
        render(&Document::from_repo(self, &[]))
    }

    /// Parse a state document strictly (protocol §1 and §4.1).
    ///
    /// The document must name a valid repository id. The id is not
    /// compared with an expected one here; a caller that knows which file
    /// it read should use [`load`], which does that check. An optional
    /// `structural_missing` list is accepted and dropped, because
    /// [`RepoState`] does not carry it.
    ///
    /// # Errors
    /// Returns an error for an unknown field, a missing or mistyped field,
    /// an invalid hash, or a `root` that does not match `seq`.
    pub fn from_cjson(text: &str) -> Result<Self, Error> {
        Ok(Document::parse(text, None)?.into_repo())
    }
}

/// The stored document: the six fields of [`RepoState`] plus the structural
/// blobs that are not in the main store yet (protocol §6.3 step 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Document {
    pub(crate) repository: String,
    pub(crate) seq: u64,
    pub(crate) root: Option<Hash>,
    pub(crate) keep: Vec<Hash>,
    pub(crate) live: Option<Hash>,
    pub(crate) missing: Vec<Hash>,
    pub(crate) overlay: Option<Hash>,
    pub(crate) structural_missing: Vec<Hash>,
    pub(crate) holes: Vec<HoleRecord>,
}

/// The holes one applied transition left (protocol §4.2.2, I4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoleRecord {
    /// The `seq` of the transition's result.
    pub seq: u64,
    /// The transition id, eight Crockford characters.
    pub tid: String,
    /// Each hole's index in the transition's `files` list and its hash,
    /// by index.
    pub files: Vec<(u64, Hash)>,
}

/// `holes` with only the files still in `missing`, merged by transition,
/// sorted by `seq` and `tid`, each record's files by index; a record with
/// none left goes.
pub(crate) fn prune_holes(holes: &[HoleRecord], missing: &[Hash]) -> Vec<HoleRecord> {
    let missing: BTreeSet<&Hash> = missing.iter().collect();
    let mut merged: std::collections::BTreeMap<(u64, &str), BTreeSet<(u64, Hash)>> =
        std::collections::BTreeMap::new();
    for record in holes {
        merged
            .entry((record.seq, record.tid.as_str()))
            .or_default()
            .extend(
                record
                    .files
                    .iter()
                    .filter(|(_, hash)| missing.contains(hash))
                    .copied(),
            );
    }
    merged
        .into_iter()
        .filter(|(_, files)| !files.is_empty())
        .map(|((seq, tid), files)| HoleRecord {
            seq,
            tid: tid.to_string(),
            files: files.into_iter().collect(),
        })
        .collect()
}

impl Document {
    pub(crate) fn from_repo(repo: &RepoState, structural_missing: &[Hash]) -> Self {
        Self {
            repository: repo.repository.clone(),
            seq: repo.seq,
            root: repo.root,
            keep: repo.keep.clone(),
            live: repo.live,
            missing: repo.missing.clone(),
            overlay: repo.overlay,
            structural_missing: sorted_unique(structural_missing.iter().copied()),
            holes: Vec::new(),
        }
    }

    pub(crate) fn into_repo(self) -> RepoState {
        RepoState {
            repository: self.repository,
            seq: self.seq,
            root: self.root,
            keep: self.keep,
            live: self.live,
            missing: self.missing,
            overlay: self.overlay,
        }
    }

    fn parse(text: &str, expected: Option<&str>) -> Result<Self, Error> {
        let input: DocumentIn = cjson::from_reader(text.as_bytes())
            .map_err(|error| invalid(expected, error.to_string()))?;
        if input.agm != FORMAT {
            return Err(invalid(expected, "unknown state format"));
        }
        let repository = input.repository;
        if !is_repository_id(&repository) {
            return Err(invalid(
                expected,
                format!("invalid repository id {repository:?}"),
            ));
        }
        if let Some(expected) = expected
            && repository != expected
        {
            return Err(invalid(
                Some(expected),
                format!("the document is for {repository:?}"),
            ));
        }
        let seq = input.seq.get();
        let root = input
            .root
            .ok_or_else(|| invalid(expected, "missing field \"root\""))?;
        if root.is_some() != (seq > 0) {
            return Err(invalid(
                expected,
                "root must be set exactly when seq is not zero",
            ));
        }
        let live = input
            .live
            .ok_or_else(|| invalid(expected, "missing field \"live\""))?;
        if input.overlay.is_some() && live.is_none() {
            return Err(invalid(expected, "an overlay needs a live root"));
        }
        let mut holes = Vec::new();
        for record in input.holes.unwrap_or_default() {
            if !agm_core::crockford::is_valid(&record.tid, 8) {
                return Err(invalid(expected, format!("invalid tid {:?}", record.tid)));
            }
            holes.push(HoleRecord {
                seq: record.seq.get(),
                tid: record.tid,
                files: record
                    .files
                    .into_iter()
                    .map(|file| (file.index.get(), file.sha256))
                    .collect(),
            });
        }
        Ok(Self {
            repository,
            seq,
            root,
            keep: sorted_unique(input.keep),
            live,
            missing: sorted_unique(input.missing),
            overlay: input.overlay,
            structural_missing: sorted_unique(input.structural_missing.unwrap_or_default()),
            holes,
        })
    }

    fn to_cjson(&self) -> Result<String, Error> {
        render(self)
    }
}

/// Load the stored document of `repository` from `directory`.
///
/// Returns `Ok(None)` when the repository has no state document yet.
///
/// # Errors
/// Returns an error if the repository id is invalid, if the document
/// cannot be read, or if it is corrupt or belongs to another repository.
pub(crate) fn load(directory: &Path, repository: &str) -> Result<Option<Document>, Error> {
    let path = path(directory, repository)?;
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    Ok(Some(Document::parse(&text, Some(repository))?))
}

/// The structural blobs recorded for `repository`, or an empty list when
/// the repository has no state document.
///
/// # Errors
/// Returns an error if the repository id is invalid or the document cannot
/// be read or parsed.
pub(crate) fn structural_missing(directory: &Path, repository: &str) -> Result<Vec<Hash>, Error> {
    Ok(load(directory, repository)?.map_or_else(Vec::new, |document| document.structural_missing))
}

/// Write `document` to `state/<repository>.json`, atomically.
///
/// # Errors
/// Returns an error if the document cannot be encoded or the file cannot
/// be written.
pub(crate) fn save(directory: &Path, document: &Document) -> Result<(), Error> {
    let text = document.to_cjson()?;
    let path = path(directory, &document.repository)?;
    fsutil::write_atomic(&path, text.as_bytes())
}

/// The ids of the repositories with a state document in `directory`, sorted.
///
/// # Errors
/// Returns an error if the directory cannot be read or a state document
/// cannot be parsed.
pub(crate) fn repositories(directory: &Path) -> Result<Vec<String>, Error> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut repositories = BTreeSet::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        if !is_repository_id(stem) {
            continue;
        }
        if let Some(document) = load(directory, stem)? {
            repositories.insert(document.repository);
        }
    }
    Ok(repositories.into_iter().collect())
}

/// The path of the state document of `repository` in `directory`.
///
/// # Errors
/// Returns an error if the repository id is not a valid configuration key.
fn path(directory: &Path, repository: &str) -> Result<PathBuf, Error> {
    if !is_repository_id(repository) {
        return Err(Error::InvalidRepository(repository.to_string()));
    }
    Ok(directory.join(format!("{repository}.json")))
}

/// Render a state document as canonical CJSON.
///
/// An empty structural list is the same as no list and is omitted, so a
/// normal document has exactly the protocol fields; so is an unset
/// overlay.
fn render(document: &Document) -> Result<String, Error> {
    let Document {
        repository,
        seq,
        root,
        keep,
        live,
        missing,
        overlay,
        structural_missing,
        holes,
    } = document;
    let (seq, root, live, overlay) = (*seq, *root, *live, *overlay);
    if !is_repository_id(repository) {
        return Err(invalid(Some(repository), "invalid repository id"));
    }
    if root.is_some() != (seq > 0) {
        return Err(invalid(
            Some(repository),
            "root must be set exactly when seq is not zero",
        ));
    }
    if overlay.is_some() && live.is_none() {
        return Err(invalid(Some(repository), "an overlay needs a live root"));
    }
    let structural_missing = sorted_unique(structural_missing.iter().copied());
    let missing = sorted_unique(missing.iter().copied());
    let holes: Vec<HoleOut> = prune_holes(holes, &missing)
        .into_iter()
        .map(|record| HoleOut {
            seq: record.seq,
            tid: record.tid,
            files: record
                .files
                .into_iter()
                .map(|(index, sha256)| HoleFileOut { index, sha256 })
                .collect(),
        })
        .collect();
    let out = DocumentOut {
        agm: FORMAT,
        repository,
        seq,
        root,
        live,
        overlay,
        keep: &sorted_unique(keep.iter().copied()),
        missing: &missing,
        structural_missing: (!structural_missing.is_empty()).then_some(&structural_missing),
        holes: (!holes.is_empty()).then_some(&holes),
    };
    cjson::to_string(&out).map_err(Error::Cjson)
}

/// A state document in its declared order (DESIGN §3.3): the short fields,
/// then the lists; `overlay`, `structural_missing` and `holes` only when
/// set.
#[derive(serde::Serialize)]
struct DocumentOut<'a> {
    agm: &'static str,
    repository: &'a str,
    seq: u64,
    root: Option<Hash>,
    live: Option<Hash>,
    #[serde(skip_serializing_if = "Option::is_none")]
    overlay: Option<Hash>,
    keep: &'a [Hash],
    missing: &'a [Hash],
    #[serde(skip_serializing_if = "Option::is_none")]
    structural_missing: Option<&'a Vec<Hash>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    holes: Option<&'a Vec<HoleOut>>,
}

/// A hole record in its declared order: `seq`, `tid`, `files`.
#[derive(serde::Serialize)]
struct HoleOut {
    seq: u64,
    tid: String,
    files: Vec<HoleFileOut>,
}

/// One hole: `index`, `sha256`.
#[derive(serde::Serialize)]
struct HoleFileOut {
    index: u64,
    sha256: Hash,
}

/// A hole record as read.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HoleIn {
    seq: cjson::Int53,
    tid: String,
    files: Vec<HoleFileIn>,
}

/// One hole as read.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HoleFileIn {
    index: cjson::Int53,
    sha256: Hash,
}

/// A state document as read, its fields in any order.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(
    clippy::option_option,
    reason = "root and live are absent (refused), null (nothing yet) or a hash"
)]
struct DocumentIn {
    agm: String,
    repository: String,
    seq: cjson::Int53,
    #[serde(default, deserialize_with = "cjson::nullable")]
    root: Option<Option<Hash>>,
    #[serde(default, deserialize_with = "cjson::nullable")]
    live: Option<Option<Hash>>,
    #[serde(default, deserialize_with = "cjson::some")]
    overlay: Option<Hash>,
    keep: Vec<Hash>,
    missing: Vec<Hash>,
    #[serde(default, deserialize_with = "cjson::some")]
    structural_missing: Option<Vec<Hash>>,
    #[serde(default, deserialize_with = "cjson::some")]
    holes: Option<Vec<HoleIn>>,
}

/// The hashes, sorted and without duplicates.
fn sorted_unique(hashes: impl IntoIterator<Item = Hash>) -> Vec<Hash> {
    let mut set = BTreeSet::new();
    set.extend(hashes);
    set.into_iter().collect()
}

fn invalid(expected: Option<&str>, message: impl std::fmt::Display) -> Error {
    Error::State {
        repository: expected.unwrap_or_default().to_string(),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use agm_core::store::Hash;

    use super::{Document, FORMAT, HoleRecord, RepoState, load, repositories, save};

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    fn temp_dir(name: &str) -> agm_testutil::TestDir {
        agm_testutil::TestDir::new(&format!("import-state-{name}"))
    }

    fn document(repository: &str, seq: u64, root: Option<Hash>) -> String {
        let root = match root {
            Some(root) => format!("\"{}\"", root.to_hex()),
            None => "null".to_string(),
        };
        format!(
            "{{\"agm\":\"{FORMAT}\",\"keep\":[],\"live\":null,\"missing\":[],\"repository\":\"{repository}\",\"root\":{root},\"seq\":{seq}}}"
        )
    }

    #[test]
    fn roundtrips_and_sorts_the_sets() {
        let directory = temp_dir("roundtrip");
        let first = hash(0x11);
        let second = hash(0x22);
        let hole = hash(0x33);
        let structural = hash(0x44);
        // The stored document holds sorted, unique sets; the view below is
        // the same state in the normalized form.
        let stored = Document {
            repository: "crates-top5000".to_string(),
            seq: 2,
            root: Some(second),
            keep: vec![second, first, first],
            live: Some(first),
            missing: vec![hole, first, hole],
            overlay: None,
            structural_missing: vec![structural, hole],
            // A hole record keeps only what is still missing, and one
            // with nothing left goes.
            holes: vec![
                HoleRecord {
                    seq: 2,
                    tid: "7KQ2M9XA".to_string(),
                    files: vec![(4, hole), (1, second)],
                },
                HoleRecord {
                    seq: 1,
                    tid: "0000000Z".to_string(),
                    files: vec![(0, second)],
                },
            ],
        };
        save(&directory, &stored).expect("save");
        assert_eq!(
            load(&directory, "crates-top5000")
                .expect("load")
                .expect("a document")
                .holes,
            vec![HoleRecord {
                seq: 2,
                tid: "7KQ2M9XA".to_string(),
                files: vec![(4, hole)],
            }]
        );
        let text =
            fs::read_to_string(directory.join("crates-top5000.json")).expect("read the document");
        let parsed: RepoState = RepoState::from_cjson(&text).expect("parse the view");
        assert_eq!(
            parsed,
            RepoState {
                repository: "crates-top5000".to_string(),
                seq: 2,
                root: Some(second),
                keep: vec![first, second],
                live: Some(first),
                missing: vec![first, hole],
                overlay: None,
            }
        );
        assert_eq!(
            super::structural_missing(&directory, "crates-top5000").expect("structural"),
            vec![hole, structural]
        );
        // The stored document is canonical CJSON and its sets are sorted.
        assert!(!text.contains(": "));
        assert!(!text.contains(", "));
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        for field in ["keep", "missing", "structural_missing"] {
            let items = value.get(field).expect("field").as_array().expect("array");
            let texts: Vec<&str> = items
                .iter()
                .map(|item| item.as_str().expect("hash"))
                .collect();
            let mut sorted = texts.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(texts, sorted, "{field} is not sorted and unique");
        }
        assert_eq!(
            repositories(&directory).expect("repositories"),
            vec!["crates-top5000".to_string()]
        );
        assert_eq!(
            load(&directory, "crates-top5000")
                .expect("load")
                .map(Document::into_repo),
            Some(parsed)
        );
    }

    #[test]
    fn rejects_unknown_fields_and_inconsistent_roots() {
        let first = hash(0x11);
        let text = document("r", 1, Some(first));
        assert!(RepoState::from_cjson(&text).is_ok());
        let broken = text.replace(r#""repository":"r""#, r#""repository":"r","extra":1"#);
        assert!(RepoState::from_cjson(&broken).is_err());
        // A mistyped field is an error.
        assert!(
            RepoState::from_cjson(&text.replace(r#""missing":[]"#, r#""missing":{}"#)).is_err()
        );
        // A root at sequence 0, or a root without a sequence, is inconsistent.
        assert!(RepoState::from_cjson(&document("r", 0, Some(first))).is_err());
        assert!(RepoState::from_cjson(&document("r", 1, None)).is_err());
        // A bad hash, a bad repository id and a bad format tag are errors.
        assert!(RepoState::from_cjson(&text.replace(&first.to_hex(), &"Z".repeat(64))).is_err());
        assert!(
            RepoState::from_cjson(&text.replace(r#""repository":"r""#, r#""repository":"R""#))
                .is_err()
        );
        assert!(RepoState::from_cjson(&text.replace("state/1", "state/2")).is_err());
    }

    #[test]
    fn load_binds_the_document_to_its_repository() {
        let directory = temp_dir("load");
        assert!(load(&directory, "r").expect("missing is none").is_none());
        assert_eq!(
            repositories(&directory).expect("repositories"),
            Vec::<String>::new()
        );
        let repo = RepoState::at_nothing("r");
        save(&directory, &Document::from_repo(&repo, &[])).expect("save");
        assert_eq!(
            load(&directory, "r")
                .expect("load")
                .map(Document::into_repo),
            Some(repo)
        );
        assert_eq!(
            super::structural_missing(&directory, "r").expect("structural"),
            Vec::<Hash>::new()
        );
        assert_eq!(
            repositories(&directory).expect("repositories"),
            vec!["r".to_string()]
        );
        // An invalid repository id cannot name a document safely.
        assert!(load(&directory, "../escape").is_err());
        assert!(
            save(
                &directory,
                &Document::from_repo(&RepoState::at_nothing("bad id"), &[])
            )
            .is_err()
        );

        // A document that names another repository is not returned for this
        // one, and the repository list stays trustworthy.
        let foreign = temp_dir("foreign");
        fs::write(foreign.join("s.json"), document("r", 1, Some(hash(0x11)))).expect("write");
        assert!(load(&foreign, "s").is_err());
    }

    #[test]
    fn an_overlay_is_written_when_set_and_needs_a_live_root() {
        let root = hash(0x11);
        let overlay = hash(0x55);
        let mut state = RepoState::at_nothing("crates-io");
        state.seq = 1;
        state.root = Some(root);
        state.keep = vec![root];
        state.live = Some(root);
        state.overlay = Some(overlay);
        let text = state.to_cjson().expect("render");
        let (r, o) = (root.to_hex(), overlay.to_hex());
        assert_eq!(
            text,
            format!(
                "{{\"agm\":\"{FORMAT}\",\"repository\":\"crates-io\",\"seq\":1,\"root\":\"{r}\",\"live\":\"{r}\",\"overlay\":\"{o}\",\"keep\":[\"{r}\"],\"missing\":[]}}"
            )
        );
        assert_eq!(RepoState::from_cjson(&text).expect("parse"), state);
        // Without an overlay the field is left out, as before A8.
        state.overlay = None;
        assert!(!state.to_cjson().expect("render").contains("overlay"));
        // An overlay with nothing live is refused both ways.
        let orphan = text.replace(&format!("\"live\":\"{r}\""), "\"live\":null");
        assert!(RepoState::from_cjson(&orphan).is_err());
        state.overlay = Some(overlay);
        state.live = None;
        assert!(state.to_cjson().is_err());
    }

    #[test]
    fn the_public_view_omits_the_structural_list() {
        let directory = temp_dir("view");
        let first = hash(0x11);
        let structural = hash(0x77);
        let repo = RepoState {
            repository: "r".to_string(),
            seq: 1,
            root: Some(first),
            keep: vec![first],
            live: Some(first),
            missing: Vec::new(),
            overlay: None,
        };
        save(&directory, &Document::from_repo(&repo, &[structural])).expect("save");
        let text = fs::read_to_string(directory.join("r.json")).expect("read");
        assert!(text.contains(r#""structural_missing""#));
        let view: RepoState = RepoState::from_cjson(&text).expect("parse");
        assert_eq!(view, repo);
        assert!(
            !view
                .to_cjson()
                .expect("render")
                .contains("structural_missing")
        );
    }
}
