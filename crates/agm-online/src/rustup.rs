//! `agm sync` and `agm plan` for the one independent rustup repository (F3).
//!
//! The persisted `rustup-selection/1` document is authoritative. It records
//! the actual hash and size of every served leaf and of online-only inputs;
//! the fetch index is only a revalidation cache. A sync stages all index
//! changes in memory, saves that index first, and atomically renames the
//! complete selection last. Planning never consults the fetch index.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::Read as _;

use agm_core::build::SnapshotFile;
use agm_core::cjson;
use agm_core::root::Kind;
use agm_core::store::Hash;
use agm_src_http::{FetchIndex, IndexEntry};
use agm_src_rustup::{
    Channel, ComponentSelection, Manifest, ManifestList, ManifestRelease, ManifestSelection,
    PlanFile, ReleaseStable, SnapshotPlan, Toolchain, archived_installer, current_installer,
    explicit_manifest_path, explicit_version_matches, installer_plan, installer_script_file,
    manifest_paths, parse_manifest, parse_manifests_txt, parse_release_stable,
    parse_sha256_sidecar, plan_manifests, release_stable_file, resolve_manifest_selection,
    select_components, tracking_manifest_path,
};
use serde::{Deserialize, Serialize};

use crate::config::RustupRepository;
use crate::dir::Online;
use crate::error::Error;
use crate::kind::{Local, Missing, UpstreamSync};
use crate::release::{Built, Planned};
use crate::sync::{Fetch, SyncReport};

/// The authoritative online generation format. It never crosses the gap.
pub(crate) const SELECTION_FORMAT: &str = "rustup-selection/1";
/// The exact online-only input used by latest-N selectors.
const MANIFESTS_URL: &str = "https://static.rust-lang.org/manifests.txt";
/// The largest authoritative selection read or written, in bytes.
const MAX_SELECTION_BYTES: u64 = 64 * 1024 * 1024;
/// The most served leaves in one selection.
const MAX_LEAVES: usize = 1_000_000;
/// The most online-only inputs in one selection.
const MAX_ONLINE_INPUTS: usize = 16;
/// Bounds for every metadata document and carried sidecar/script.
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_MANIFEST_LIST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RELEASE_BYTES: u64 = 64 * 1024;
const MAX_SIDECAR_BYTES: u64 = 4096;
const MAX_ASC_BYTES: u64 = 1024 * 1024;
const MAX_SCRIPT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_URL_BYTES: usize = 4096;

/// One served leaf in an authoritative generation.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectedLeaf {
    /// The exact HTTPS URL fetched online.
    pub(crate) url: String,
    /// Its scheme-less served path, including a significant trailing `/`.
    pub(crate) path: String,
    /// The actual SHA-256 of the stored bytes.
    pub(crate) sha256: Hash,
    /// The actual stored byte length.
    #[serde(deserialize_with = "cjson::int53")]
    pub(crate) size: u64,
}

/// One online-only input, recorded for GC and repair but never planned.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct OnlineInput {
    /// The exact HTTPS URL fetched online.
    pub(crate) url: String,
    /// The actual SHA-256 of the stored bytes.
    pub(crate) sha256: Hash,
    /// The actual stored byte length.
    #[serde(deserialize_with = "cjson::int53")]
    pub(crate) size: u64,
}

/// A complete authoritative rustup generation.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    agm: String,
    repository: String,
    upstream_point: String,
    #[serde(
        serialize_with = "serialize_leaves",
        deserialize_with = "deserialize_leaves"
    )]
    leaves: Vec<SelectedLeaf>,
    #[serde(
        serialize_with = "serialize_online_inputs",
        deserialize_with = "deserialize_online_inputs"
    )]
    online_inputs: Vec<OnlineInput>,
}

impl Selection {
    /// Build a canonical generation from unordered records. Semantic and
    /// store checks are performed by [`Selection::validate`] and the adapter.
    pub(crate) fn new(
        repository: &str,
        mut leaves: Vec<SelectedLeaf>,
        mut online_inputs: Vec<OnlineInput>,
    ) -> Self {
        leaves.sort_by(|left, right| left.path.cmp(&right.path));
        online_inputs.sort_by(|left, right| left.url.cmp(&right.url));
        let upstream_point = resolved_point(&leaves, &online_inputs);
        Self {
            agm: SELECTION_FORMAT.to_string(),
            repository: repository.to_string(),
            upstream_point,
            leaves,
            online_inputs,
        }
    }

    /// The served leaves, sorted by path.
    pub(crate) fn leaves(&self) -> &[SelectedLeaf] {
        &self.leaves
    }

    /// The online-only inputs, sorted by URL.
    pub(crate) fn online_inputs(&self) -> &[OnlineInput] {
        &self.online_inputs
    }

    /// Validate the format, repository, bounds, ordering, URLs, hashes, sizes,
    /// and the canonical resolved-selection identity.
    fn validate(&self, repository: &str) -> Result<(), String> {
        if self.agm != SELECTION_FORMAT {
            return Err(format!("expected {SELECTION_FORMAT}, found {:?}", self.agm));
        }
        if self.repository != repository {
            return Err(format!(
                "selection is for {:?}, not {repository:?}",
                self.repository
            ));
        }
        if self.leaves.is_empty() || self.leaves.len() > MAX_LEAVES {
            return Err(format!("leaf count must be 1 to {MAX_LEAVES}"));
        }
        if self.online_inputs.len() > MAX_ONLINE_INPUTS {
            return Err(format!(
                "at most {MAX_ONLINE_INPUTS} online inputs are allowed"
            ));
        }
        if self
            .leaves
            .windows(2)
            .any(|pair| pair[0].path >= pair[1].path)
        {
            return Err("leaves are not sorted by unique path".to_string());
        }
        if self
            .leaves
            .windows(2)
            .any(|pair| pair[0].url >= pair[1].url)
        {
            return Err("leaves are not sorted by unique URL".to_string());
        }
        if self
            .online_inputs
            .windows(2)
            .any(|pair| pair[0].url >= pair[1].url)
        {
            return Err("online inputs are not sorted by unique URL".to_string());
        }
        for leaf in &self.leaves {
            validate_leaf_url(&leaf.url, &leaf.path)?;
        }
        for input in &self.online_inputs {
            if input.url != MANIFESTS_URL {
                return Err(format!("unsupported online input {:?}", input.url));
            }
            validate_url(&input.url, None)?;
        }
        let expected = resolved_point(&self.leaves, &self.online_inputs);
        if self.upstream_point != expected {
            return Err(format!(
                "upstream_point {:?} does not match the resolved selection {expected}",
                self.upstream_point
            ));
        }
        Ok(())
    }
}

/// Hash the canonical resolved records, not cache validators or document
/// formatting. NUL separators make every field boundary unambiguous.
fn resolved_point(leaves: &[SelectedLeaf], online_inputs: &[OnlineInput]) -> String {
    let mut hasher = Hash::hasher();
    for leaf in leaves {
        for part in ["L", &leaf.url, &leaf.path, &leaf.sha256.to_hex()] {
            hasher.update(part.as_bytes());
            hasher.update(&[0]);
        }
        hasher.update(leaf.size.to_string().as_bytes());
        hasher.update(b"\n");
    }
    for input in online_inputs {
        for part in ["I", &input.url, &input.sha256.to_hex()] {
            hasher.update(part.as_bytes());
            hasher.update(&[0]);
        }
        hasher.update(input.size.to_string().as_bytes());
        hasher.update(b"\n");
    }
    format!("rustup {}", hasher.finish().0.to_hex())
}

/// Validate an approved HTTPS URL and, for a leaf, its exact served path.
fn validate_url(url: &str, path: Option<&str>) -> Result<(), String> {
    if url.len() > MAX_URL_BYTES {
        return Err(format!("URL exceeds {MAX_URL_BYTES} bytes"));
    }
    let served = agm_core::url::served_path(url).map_err(|error| error.to_string())?;
    if path.is_some_and(|expected| expected != served) {
        return Err(format!("URL {url:?} does not match served path {path:?}"));
    }
    let host = agm_core::url::host(url).map_err(|error| error.to_string())?;
    match host {
        "static.rust-lang.org" => Ok(()),
        "sh.rustup.rs" if url == "https://sh.rustup.rs/" => Ok(()),
        _ => Err(format!("unapproved rustup URL host in {url:?}")),
    }
}

/// Validate one served leaf's URL and its exact protocol path shape.
fn validate_leaf_url(url: &str, path: &str) -> Result<(), String> {
    validate_url(url, Some(path))?;
    validate_leaf_path(path)
}

/// Whether a path is one of the raw files protocol §3.3 permits a rustup
/// snapshot to serve. This is deliberately stricter than host validation:
/// hand-edited state and manifest-driven URLs cannot add hidden files,
/// artifacts, manifests.txt, or unrelated static-host content.
fn validate_leaf_path(path: &str) -> Result<(), String> {
    if path
        .split('/')
        .any(|segment| agm_core::served::is_hidden(segment) || segment == "artifacts")
        || path.rsplit('/').next() == Some("manifests.txt")
    {
        return Err(format!(
            "hidden, artifact, or online-only rustup path {path:?}"
        ));
    }
    if path == "sh.rustup.rs/" || structural_path(path) {
        return Ok(());
    }
    let Some((host, rest)) = path.split_once('/') else {
        return Err(format!("invalid rustup leaf path {path:?}"));
    };
    if host != agm_src_rustup::DIST_HOST {
        return Err(format!("unapproved rustup leaf path {path:?}"));
    }
    if let Some(component) = rest.strip_prefix("dist/") {
        let mut parts = component.split('/');
        let (Some(date), Some(filename), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("invalid rustup component path {path:?}"));
        };
        let parsed = date
            .parse::<jiff::civil::Date>()
            .map_err(|_| format!("invalid component date in {path:?}"))?;
        if parsed.to_string() == date && valid_component_filename(filename) {
            return Ok(());
        }
    }
    if let Some(installer) = rest.strip_prefix("rustup/dist/") {
        let mut parts = installer.split('/');
        let (Some(host), Some(_), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("invalid current installer path {path:?}"));
        };
        let pair = current_installer(host).map_err(|error| error.to_string())?;
        if pair.binary.path == path || pair.sha256.path == path {
            return Ok(());
        }
    }
    if let Some(installer) = rest.strip_prefix("rustup/archive/") {
        let mut parts = installer.split('/');
        let (Some(version), Some(host), Some(_), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("invalid archived installer path {path:?}"));
        };
        let pair = archived_installer(version, host).map_err(|error| error.to_string())?;
        if pair.binary.path == path || pair.sha256.path == path {
            return Ok(());
        }
    }
    Err(format!("unapproved rustup leaf path {path:?}"))
}

/// Whether a dated component filename has the protocol's compressed-archive
/// shape. Source-code artifacts are not component selections (F3).
fn valid_component_filename(filename: &str) -> bool {
    if filename.is_empty()
        || filename.len() > 255
        || filename.starts_with('.')
        || filename.contains("..")
        || filename.contains("-src.tar.")
        || !filename
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return false;
    }
    let Some(stem) = filename
        .strip_suffix(".tar.gz")
        .or_else(|| filename.strip_suffix(".tar.xz"))
    else {
        return false;
    };
    for (hyphen, _) in stem.match_indices('-').filter(|(index, _)| {
        stem[*index + 1..]
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_digit())
    }) {
        if !agm_src_rustup::is_valid_component_name(&stem[..hyphen]) {
            continue;
        }
        let version_start = hyphen + 1;
        if agm_src_rustup::is_valid_release_version(&stem[version_start..]) {
            return true;
        }
        for (offset, _) in stem[version_start..].match_indices('-') {
            let split = version_start + offset;
            if agm_src_rustup::is_valid_release_version(&stem[version_start..split])
                && agm_src_rustup::is_valid_target(&stem[split + 1..])
            {
                return true;
            }
        }
    }
    false
}

/// Serialize a leaf list only within its count bound.
fn serialize_leaves<S>(values: &[SelectedLeaf], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    if values.len() > MAX_LEAVES {
        return Err(serde::ser::Error::custom("too many rustup leaves"));
    }
    values.serialize(serializer)
}

/// Serialize an online-input list only within its count bound.
fn serialize_online_inputs<S>(values: &[OnlineInput], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    if values.len() > MAX_ONLINE_INPUTS {
        return Err(serde::ser::Error::custom("too many rustup online inputs"));
    }
    values.serialize(serializer)
}

/// Read a leaf list, refusing entry `MAX_LEAVES + 1` as it arrives.
fn deserialize_leaves<'de, D>(deserializer: D) -> Result<Vec<SelectedLeaf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bounded_vec(deserializer, MAX_LEAVES)
}

/// Read an online-input list, refusing excess entries as they arrive.
fn deserialize_online_inputs<'de, D>(deserializer: D) -> Result<Vec<OnlineInput>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bounded_vec(deserializer, MAX_ONLINE_INPUTS)
}

/// A serde sequence visitor with a hard allocation/count bound.
fn bounded_vec<'de, D, T>(deserializer: D, limit: usize) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Visitor<T> {
        limit: usize,
        marker: std::marker::PhantomData<fn() -> T>,
    }
    impl<'de, T> serde::de::Visitor<'de> for Visitor<T>
    where
        T: Deserialize<'de>,
    {
        type Value = Vec<T>;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(out, "at most {} entries", self.limit)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut values = Vec::new();
            while let Some(value) = seq.next_element::<T>()? {
                if values.len() == self.limit {
                    return Err(serde::de::Error::custom(format!(
                        "more than {} entries",
                        self.limit
                    )));
                }
                values.push(value);
            }
            Ok(values)
        }
    }
    deserializer.deserialize_seq(Visitor {
        limit,
        marker: std::marker::PhantomData,
    })
}

/// Parse one selection through a hard streaming byte bound.
fn parse_selection(
    reader: impl std::io::Read,
    repository: &str,
    limit: u64,
) -> Result<Selection, String> {
    let selection: Selection = cjson::from_reader(agm_core::fsio::Bounded::new(reader, limit))
        .map_err(|error| error.to_string())?;
    selection.validate(repository)?;
    Ok(selection)
}

/// Read the authoritative selection of `repository`, if one exists.
pub(crate) fn read_selection(
    online: &Online,
    repository: &RustupRepository,
) -> Result<Option<Selection>, Error> {
    let path = online.selection_path(&repository.id);
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    parse_selection(file, &repository.id, MAX_SELECTION_BYTES)
        .map(Some)
        .map_err(|error| Error::state(path.display().to_string(), error))
}

/// A writer that enforces the selection byte bound during CJSON streaming.
struct CountingWriter<'a> {
    inner: &'a mut dyn std::io::Write,
    written: u64,
    limit: u64,
}

impl std::io::Write for CountingWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let offered = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if self.written.saturating_add(offered) > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("selection exceeds {} bytes", self.limit),
            ));
        }
        let written = self.inner.write(bytes)?;
        self.written = self
            .written
            .saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Write a complete selection through a bounded streaming atomic rename.
fn write_selection_bounded(
    online: &Online,
    selection: &Selection,
    limit: u64,
) -> Result<(), Error> {
    selection
        .validate(&selection.repository)
        .map_err(|error| Error::selection(&selection.repository, error))?;
    let path = online.selection_path(&selection.repository);
    agm_core::fsio::write_atomic_with(&path, |out| {
        let mut bounded = CountingWriter {
            inner: out,
            written: 0,
            limit,
        };
        cjson::to_writer(&mut bounded, selection).map_err(std::io::Error::other)
    })
    .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}

/// Atomically replace the authoritative selection, within the format bound.
pub(crate) fn write_selection(online: &Online, selection: &Selection) -> Result<(), Error> {
    write_selection_bounded(online, selection, MAX_SELECTION_BYTES)
}

/// The two commit steps, separate so failure injection can prove that the
/// old authoritative generation remains plannable. The write is never
/// attempted when saving the index fails.
fn commit_steps(
    online: &Online,
    index: &mut FetchIndex,
    selection: &Selection,
    save_index: impl FnOnce(&Online, &mut FetchIndex) -> Result<(), Error>,
    write: impl FnOnce(&Online, &Selection) -> Result<(), Error>,
) -> Result<(), Error> {
    save_index(online, index)?;
    write(online, selection)
}

/// One data file known before the data phase. Size is learned on arrival.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DataFile {
    url: String,
    path: String,
    expected: Option<Hash>,
    expected_size: Option<u64>,
    max_size: Option<u64>,
}

/// Metadata and data share this staged state until the commit.
struct Pending {
    index: FetchIndex,
    plan: SnapshotPlan,
    leaves: BTreeMap<String, SelectedLeaf>,
    data: BTreeMap<String, DataFile>,
    online_inputs: BTreeMap<String, OnlineInput>,
}

/// The adapter of the one independent rustup repository.
pub(crate) struct Adapter<'a> {
    repository: &'a RustupRepository,
    pending: Option<Pending>,
    fetched: u64,
    unchanged: u64,
    notes: Vec<String>,
    failed: Vec<String>,
}

impl<'a> Adapter<'a> {
    pub(crate) fn new(repository: &'a RustupRepository) -> Self {
        Self {
            repository,
            pending: None,
            fetched: 0,
            unchanged: 0,
            notes: Vec::new(),
            failed: Vec::new(),
        }
    }
}

/// Whether an error is an upstream/view failure that belongs in `SyncReport`
/// rather than a local configuration, store, or state failure that must
/// propagate to the operator.
fn is_view_error(error: &Error) -> bool {
    error.is_view()
}

/// The report suffix for a failure before a new generation was committed.
fn view_message(error: &Error) -> String {
    format!("{error}; previous selection stays")
}

impl UpstreamSync for Adapter<'_> {
    fn metadata<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        _now: jiff::Timestamp,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(async move {
            let mut run = Metadata::new(online, fetch, self.repository);
            let result = run.resolve().await;
            self.fetched += run.fetched;
            self.unchanged += run.unchanged;
            match result {
                Ok(()) => {
                    self.pending = Some(run.into_pending());
                    Ok(())
                }
                Err(error) if is_view_error(&error) => {
                    Err(Error::selection(&self.repository.id, view_message(&error)))
                }
                Err(error) => Err(error),
            }
        })
    }

    fn missing(&self, online: &Online) -> Result<Missing, Error> {
        self.pending
            .as_ref()
            .map_or(Ok(Missing::default()), |pending| missing(online, pending))
    }

    fn data<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        view: &'a str,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(async move {
            if view != self.repository.id {
                return Err(Error::Config(format!("{view}: not the rustup repository")));
            }
            let Some(pending) = self.pending.take() else {
                return Ok(());
            };
            let mut run = Metadata::from_pending(online, fetch, self.repository, pending);
            let result = async {
                let selection = run.download().await?;
                commit_steps(
                    online,
                    &mut run.index,
                    &selection,
                    Online::save_fetch_index,
                    write_selection,
                )?;
                Ok::<Selection, Error>(selection)
            }
            .await;
            self.fetched += run.fetched;
            self.unchanged += run.unchanged;
            match result {
                Ok(selection) => self.notes.push(format!(
                    "{view}: {} leaves and {} online inputs selected",
                    selection.leaves.len(),
                    selection.online_inputs.len()
                )),
                Err(error) if is_view_error(&error) => {
                    self.failed.push(view_message(&error));
                }
                Err(error) => return Err(error),
            }
            Ok(())
        })
    }

    fn finish(self: Box<Self>, report: &mut SyncReport) {
        report.fetched += self.fetched;
        report.unchanged += self.unchanged;
        report.notes.extend(self.notes);
        report.failed.extend(self.failed);
    }

    fn plan(&self, online: &Online, view: &str) -> Result<Built, Error> {
        plan_selection(online, self.repository, view)
    }
}

/// One fetched alias and its strictly parsed manifest.
struct Alias {
    manifest: Manifest,
    sha256: Hash,
}

/// The complete metadata/data run, including its uncommitted fetch index.
struct Metadata<'a> {
    online: &'a Online,
    fetch: &'a Fetch<'a>,
    repository: &'a RustupRepository,
    index: FetchIndex,
    plan: SnapshotPlan,
    leaves: BTreeMap<String, SelectedLeaf>,
    data: BTreeMap<String, DataFile>,
    online_inputs: BTreeMap<String, OnlineInput>,
    manifest_list: Option<ManifestList>,
    fetched: u64,
    unchanged: u64,
}

impl<'a> Metadata<'a> {
    fn new(online: &'a Online, fetch: &'a Fetch<'a>, repository: &'a RustupRepository) -> Self {
        Self {
            online,
            fetch,
            repository,
            index: online.fetch_index(&repository.id),
            plan: SnapshotPlan::default(),
            leaves: BTreeMap::new(),
            data: BTreeMap::new(),
            online_inputs: BTreeMap::new(),
            manifest_list: None,
            fetched: 0,
            unchanged: 0,
        }
    }

    fn from_pending(
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        repository: &'a RustupRepository,
        pending: Pending,
    ) -> Self {
        Self {
            online,
            fetch,
            repository,
            index: pending.index,
            plan: pending.plan,
            leaves: pending.leaves,
            data: pending.data,
            online_inputs: pending.online_inputs,
            manifest_list: None,
            fetched: 0,
            unchanged: 0,
        }
    }

    fn into_pending(self) -> Pending {
        Pending {
            index: self.index,
            plan: self.plan,
            leaves: self.leaves,
            data: self.data,
            online_inputs: self.online_inputs,
        }
    }

    fn error(&self, error: impl fmt::Display) -> Error {
        Error::selection(&self.repository.id, error.to_string())
    }

    /// A local store or authoritative-state inconsistency, which must not be
    /// hidden in the view-failure report.
    fn state(&self, message: impl fmt::Display) -> Error {
        Error::state(format!("rustup store {}", self.repository.id), message)
    }

    /// Check actual identity, length, approved URL, and store presence/size.
    fn check_entry(
        &self,
        entry: &IndexEntry,
        expected: Option<Hash>,
        expected_size: Option<u64>,
        max_size: u64,
    ) -> Result<(), Error> {
        validate_url(&entry.url, None).map_err(|error| self.error(error))?;
        if entry.size > max_size {
            return Err(self.error(format!("{} exceeds the {max_size} byte limit", entry.url)));
        }
        if expected.is_some_and(|hash| hash != entry.sha256) {
            return Err(self.error(format!(
                "{} has SHA-256 {}, expected {}",
                entry.url,
                entry.sha256,
                expected.unwrap_or(entry.sha256)
            )));
        }
        if expected_size.is_some_and(|size| size != entry.size) {
            return Err(self.error(format!(
                "{} has size {}, expected {}",
                entry.url,
                entry.size,
                expected_size.unwrap_or(entry.size)
            )));
        }
        if !self.online.store.contains(&entry.sha256)? {
            return Err(self.state(format!("{} is not in the store", entry.url)));
        }
        let actual = self
            .online
            .store
            .size(&entry.sha256)?
            .ok_or_else(|| self.state(format!("{} has no stored size", entry.url)))?;
        if actual != entry.size {
            return Err(self.state(format!(
                "{} has actual stored size {actual}, expected {}",
                entry.url, entry.size
            )));
        }
        Ok(())
    }

    /// Fetch one URL, using expected-hash store hits directly and otherwise
    /// revalidating through the staged fetch index. Every result is checked.
    async fn fetch(
        &mut self,
        url: &str,
        expected: Option<Hash>,
        expected_size: Option<u64>,
        max_size: u64,
    ) -> Result<IndexEntry, Error> {
        validate_url(url, None).map_err(|error| self.error(error))?;
        let previous = self.index.get(url)?;
        if let Some(hash) = expected
            && self.online.store.contains(&hash)?
        {
            let size = self
                .online
                .store
                .size(&hash)?
                .ok_or_else(|| self.state(format!("{url} has no stored size")))?;
            let entry = previous
                .clone()
                .filter(|entry| entry.sha256 == hash && entry.size == size)
                .unwrap_or_else(|| IndexEntry {
                    url: url.to_string(),
                    etag: None,
                    last_modified: None,
                    sha256: hash,
                    size,
                });
            self.check_entry(&entry, expected, expected_size, max_size)?;
            self.index.insert(entry.clone());
            return Ok(entry);
        }
        match self
            .fetch
            .url_bounded(previous.as_ref(), url, expected, expected_size, max_size)
            .await
        {
            Ok(Some(entry)) => {
                self.check_entry(&entry, expected, expected_size, max_size)?;
                self.fetched += 1;
                self.index.insert(entry.clone());
                Ok(entry)
            }
            Ok(None) => {
                let entry = previous.ok_or_else(|| self.state("304 without a validator"))?;
                self.check_entry(&entry, expected, expected_size, max_size)?;
                self.unchanged += 1;
                Ok(entry)
            }
            Err(error) => Err(error),
        }
    }

    /// Read a stored entry only after its recorded and actual sizes agree,
    /// then verify the bytes' actual hash while reading the bounded body.
    fn read_entry(&self, entry: &IndexEntry, max_size: u64) -> Result<Vec<u8>, Error> {
        if entry.size > max_size {
            return Err(self.error(format!(
                "{} exceeds the {max_size} byte read limit",
                entry.url
            )));
        }
        let actual = self
            .online
            .store
            .size(&entry.sha256)?
            .ok_or_else(|| self.state(format!("{} is not in the store", entry.url)))?;
        if actual != entry.size {
            return Err(self.state(format!(
                "{} has actual size {actual}, recorded {}",
                entry.url, entry.size
            )));
        }
        let blob = self
            .online
            .store
            .open_blob(&entry.sha256)?
            .ok_or_else(|| self.state(format!("{} disappeared from the store", entry.url)))?;
        if blob.len() != entry.size {
            return Err(self.state(format!("{} changed size before reading", entry.url)));
        }
        let mut bytes = Vec::new();
        blob.take(entry.size.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| Error::io(format!("reading {}", entry.url), error))?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != entry.size {
            return Err(self.state(format!("{} changed size while reading", entry.url)));
        }
        let hash = Hash::of(&bytes);
        if hash != entry.sha256 {
            return Err(self.state(format!(
                "{} hashes to {hash}, recorded {}",
                entry.url, entry.sha256
            )));
        }
        Ok(bytes)
    }

    /// Fetch and read one bounded UTF-8 metadata document.
    async fn fetch_text(
        &mut self,
        url: &str,
        max_size: u64,
    ) -> Result<(IndexEntry, String), Error> {
        let entry = self.fetch(url, None, None, max_size).await?;
        let bytes = self.read_entry(&entry, max_size)?;
        let text = String::from_utf8(bytes)
            .map_err(|error| self.error(format!("{} is not UTF-8: {error}", entry.url)))?;
        Ok((entry, text))
    }

    /// Convert a fetched entry to a leaf and merge it without hiding a
    /// cross-selector path/URL/hash/size conflict.
    fn add_leaf(&mut self, entry: &IndexEntry) -> Result<(), Error> {
        let path = agm_core::url::served_path(&entry.url)
            .map_err(|error| self.error(error))?
            .to_string();
        validate_leaf_url(&entry.url, &path).map_err(|error| self.error(error))?;
        let leaf = SelectedLeaf {
            url: entry.url.clone(),
            path: path.clone(),
            sha256: entry.sha256,
            size: entry.size,
        };
        if let Some(previous) = self.leaves.get(&path)
            && previous != &leaf
        {
            return Err(self.error(format!("conflicting selections for {path}")));
        }
        self.leaves.insert(path, leaf);
        Ok(())
    }

    /// Merge one planned data file, retaining a newly learned expected hash.
    fn add_data(&mut self, file: DataFile) -> Result<(), Error> {
        if structural_path(&file.path) {
            return Err(self.error(format!(
                "structural metadata {} cannot be payload",
                file.path
            )));
        }
        validate_leaf_url(&file.url, &file.path).map_err(|error| self.error(error))?;
        if let Some(previous) = self.data.get_mut(&file.path) {
            if previous.url != file.url
                || previous
                    .expected
                    .is_some_and(|hash| file.expected.is_some_and(|new| new != hash))
                || previous
                    .expected_size
                    .is_some_and(|size| file.expected_size.is_some_and(|new| new != size))
            {
                return Err(self.error(format!("conflicting data files for {}", file.path)));
            }
            if previous.expected.is_none() {
                previous.expected = file.expected;
            }
            if previous.expected_size.is_none() {
                previous.expected_size = file.expected_size;
            }
            previous.max_size = match (previous.max_size, file.max_size) {
                (Some(left), Some(right)) => Some(left.min(right)),
                (left, right) => left.or(right),
            };
            return Ok(());
        }
        self.data.insert(file.path.clone(), file);
        Ok(())
    }

    /// Add component archives only when their exact URL and hash occur in
    /// the manifest being selected. Structural metadata is never payload.
    fn add_component_plan(
        &mut self,
        manifest: &Manifest,
        plan: &SnapshotPlan,
    ) -> Result<(), Error> {
        for file in plan.files() {
            if structural_path(&file.path) {
                return Err(self.error(format!(
                    "structural metadata {} cannot be a component",
                    file.path
                )));
            }
            let matched = manifest.target_entries().any(|(_, _, target)| {
                [
                    (&target.url, &target.hash),
                    (&target.xz_url, &target.xz_hash),
                    (&target.zst_url, &target.zst_hash),
                ]
                .into_iter()
                .any(|(url, hash)| match (url, hash, file.sha256.as_deref()) {
                    (Some(url), Some(hash), Some(expected)) => url == &file.url && hash == expected,
                    _ => false,
                })
            });
            if !matched {
                return Err(self.error(format!(
                    "component URL {} and hash are not in the selected manifest",
                    file.url
                )));
            }
            let expected = file
                .sha256
                .as_deref()
                .map(Hash::from_hex)
                .transpose()
                .map_err(|error| self.error(error))?;
            self.add_data(DataFile {
                url: file.url.clone(),
                path: file.path.clone(),
                expected,
                expected_size: file.size,
                max_size: None,
            })?;
        }
        Ok(())
    }

    /// Fetch and verify one manifest alias and its own two sidecars.
    async fn alias(&mut self, path: &str) -> Result<Alias, Error> {
        let sha_path = format!("{path}.sha256");
        let asc_path = format!("{path}.asc");
        if self.leaves.contains_key(path)
            && self.leaves.contains_key(&sha_path)
            && self.leaves.contains_key(&asc_path)
        {
            let leaf = &self.leaves[path];
            let entry = IndexEntry {
                url: leaf.url.clone(),
                etag: None,
                last_modified: None,
                sha256: leaf.sha256,
                size: leaf.size,
            };
            let bytes = self.read_entry(&entry, MAX_MANIFEST_BYTES)?;
            let text = String::from_utf8(bytes)
                .map_err(|error| self.error(format!("{path} is not UTF-8: {error}")))?;
            let manifest = parse_manifest(&text).map_err(|error| self.error(error))?;
            return Ok(Alias {
                manifest,
                sha256: leaf.sha256,
            });
        }

        let url = format!("https://{path}");
        let filename = path
            .rsplit('/')
            .next()
            .ok_or_else(|| self.error(format!("manifest path {path:?} has no filename")))?;
        let (sha_entry, sha_text) = self
            .fetch_text(&format!("{url}.sha256"), MAX_SIDECAR_BYTES)
            .await?;
        let expected = parse_manifest_sidecar(&sha_text, filename)
            .map_err(|error| self.error(format!("{url}.sha256: {error}")))?;
        let expected_hash = Hash::from_hex(&expected).map_err(|error| self.error(error))?;
        let manifest_entry = self
            .fetch(&url, Some(expected_hash), None, MAX_MANIFEST_BYTES)
            .await?;
        let bytes = self.read_entry(&manifest_entry, MAX_MANIFEST_BYTES)?;
        let manifest_text = String::from_utf8(bytes)
            .map_err(|error| self.error(format!("{url} is not UTF-8: {error}")))?;
        let actual = Hash::of(manifest_text.as_bytes());
        if actual != expected_hash || manifest_entry.sha256 != expected_hash {
            return Err(self.error(format!(
                "{url}.sha256 names {expected}, but the manifest is {actual}"
            )));
        }
        let manifest = parse_manifest(&manifest_text).map_err(|error| self.error(error))?;
        let asc_entry = self
            .fetch(&format!("{url}.asc"), None, None, MAX_ASC_BYTES)
            .await?;
        self.add_leaf(&manifest_entry)?;
        self.add_leaf(&sha_entry)?;
        self.add_leaf(&asc_entry)?;
        Ok(Alias {
            manifest,
            sha256: actual,
        })
    }

    /// Fetch latest-N's exact online input once, never as a snapshot leaf.
    async fn manifest_list(&mut self) -> Result<ManifestList, Error> {
        if let Some(list) = &self.manifest_list {
            return Ok(list.clone());
        }
        let (entry, text) = self
            .fetch_text(MANIFESTS_URL, MAX_MANIFEST_LIST_BYTES)
            .await?;
        let list = parse_manifests_txt(&text).map_err(|error| self.error(error))?;
        let input = OnlineInput {
            url: entry.url.clone(),
            sha256: entry.sha256,
            size: entry.size,
        };
        if let Some(previous) = self.online_inputs.get(&entry.url)
            && previous != &input
        {
            return Err(self.error("conflicting manifests.txt inputs"));
        }
        self.online_inputs.insert(entry.url, input);
        self.manifest_list = Some(list.clone());
        Ok(list)
    }

    /// Resolve one selector's exact alias set and component plans, extending
    /// the shared plan to expose conflicts with every other selector.
    async fn finish_selector(
        &mut self,
        resolved: &ManifestSelection,
        primary: &BTreeMap<String, Manifest>,
        components: &ComponentSelection,
        unavailable: &mut BTreeSet<String>,
    ) -> Result<(), Error> {
        let paths = manifest_paths(resolved).map_err(|error| self.error(error))?;
        let mut hashes = BTreeMap::new();
        for path in paths {
            let alias = self.alias(&path).await?;
            if let Some((channel, date)) = dated_path_channel(&path) {
                ManifestRelease::from_manifest(channel, date, &alias.manifest)
                    .map_err(|error| self.error(error))?;
            }
            hashes.insert(path, alias.sha256.to_hex());
        }
        let manifests = plan_manifests(resolved, &hashes).map_err(|error| self.error(error))?;
        self.plan
            .extend(&manifests)
            .map_err(|error| self.error(error))?;
        for (path, manifest) in primary {
            match select_components(manifest, components) {
                Ok(plan) => {
                    self.plan.extend(&plan).map_err(|error| self.error(error))?;
                    self.add_component_plan(manifest, &plan)?;
                }
                Err(error) => {
                    unavailable.insert(format!("{path}: {error}"));
                }
            }
        }
        Ok(())
    }

    /// Resolve one explicit, dated, tracking, or latest-N selector.
    async fn resolve_selector(
        &mut self,
        toolchain: &Toolchain,
        components: &ComponentSelection,
        unavailable: &mut BTreeSet<String>,
    ) -> Result<(), Error> {
        match toolchain {
            Toolchain::ExplicitVersion(version) => {
                let path = explicit_manifest_path(version).map_err(|error| self.error(error))?;
                let alias = self.alias(&path).await?;
                let actual = alias
                    .manifest
                    .release_version()
                    .map_err(|error| self.error(error))?;
                if !explicit_version_matches(version, actual) {
                    return Err(self.error(format!(
                        "explicit toolchain {version:?} was served by incompatible release {actual:?}"
                    )));
                }
                let primary = BTreeMap::from([(path, alias.manifest)]);
                let resolved = resolve_manifest_selection(toolchain, Vec::new())
                    .map_err(|error| self.error(error))?;
                self.finish_selector(&resolved, &primary, components, unavailable)
                    .await
            }
            Toolchain::Dated(dated) => {
                let path = dated.manifest_path();
                let alias = self.alias(&path).await?;
                ManifestRelease::from_manifest(dated.channel, dated.date, &alias.manifest)
                    .map_err(|error| self.error(error))?;
                let primary = BTreeMap::from([(path, alias.manifest)]);
                let resolved = resolve_manifest_selection(toolchain, Vec::new())
                    .map_err(|error| self.error(error))?;
                self.finish_selector(&resolved, &primary, components, unavailable)
                    .await
            }
            Toolchain::Tracking(channel) => {
                let path = tracking_manifest_path(*channel);
                let alias = self.alias(&path).await?;
                let release =
                    ManifestRelease::from_manifest(*channel, alias.manifest.date, &alias.manifest)
                        .map_err(|error| self.error(error))?;
                let primary = BTreeMap::from([(path, alias.manifest)]);
                let resolved = resolve_manifest_selection(toolchain, vec![release])
                    .map_err(|error| self.error(error))?;
                self.finish_selector(&resolved, &primary, components, unavailable)
                    .await
            }
            Toolchain::LatestN(latest) => {
                let list = self.manifest_list().await?;
                let dated = list
                    .latest_n(latest.channel, latest.n.get())
                    .map_err(|error| self.error(error))?;
                let mut releases = Vec::with_capacity(dated.len());
                let mut primary = BTreeMap::new();
                for dated in dated {
                    let path = dated.manifest_path();
                    let alias = self.alias(&path).await?;
                    let release =
                        ManifestRelease::from_manifest(dated.channel, dated.date, &alias.manifest)
                            .map_err(|error| self.error(error))?;
                    releases.push(release);
                    primary.insert(path, alias.manifest);
                }
                let resolved = resolve_manifest_selection(toolchain, releases)
                    .map_err(|error| self.error(error))?;
                self.finish_selector(&resolved, &primary, components, unavailable)
                    .await
            }
        }
    }

    /// Fetch release-stable and every current/archive installer sidecar;
    /// binaries and the script remain data-phase files.
    async fn installers(&mut self, release: &ReleaseStable) -> Result<(), Error> {
        let planned =
            installer_plan(&self.repository.hosts, release).map_err(|error| self.error(error))?;
        self.plan
            .extend(&planned)
            .map_err(|error| self.error(error))?;
        for host in &self.repository.hosts {
            for pair in [
                current_installer(host).map_err(|error| self.error(error))?,
                archived_installer(&release.version, host).map_err(|error| self.error(error))?,
            ] {
                let filename = pair
                    .binary
                    .path
                    .rsplit('/')
                    .next()
                    .ok_or_else(|| self.error("installer has no filename"))?;
                let (entry, text) = self.fetch_text(&pair.sha256.url, MAX_SIDECAR_BYTES).await?;
                let expected = parse_installer_sidecar(&text, filename)
                    .map_err(|error| self.error(format!("{}: {error}", pair.sha256.url)))?;
                self.add_leaf(&entry)?;
                self.add_data(DataFile {
                    url: pair.binary.url,
                    path: pair.binary.path,
                    expected: Some(expected),
                    expected_size: None,
                    max_size: None,
                })?;
            }
        }
        let script = installer_script_file();
        self.add_data(DataFile {
            url: script.url,
            path: script.path,
            expected: None,
            expected_size: None,
            max_size: Some(MAX_SCRIPT_BYTES),
        })
    }

    /// Resolve all metadata before any payload data is fetched.
    async fn resolve(&mut self) -> Result<(), Error> {
        let components = self
            .repository
            .component_selection()
            .map_err(|error| self.error(error))?;
        let mut unavailable = BTreeSet::new();
        for toolchain in &self.repository.toolchains {
            self.resolve_selector(toolchain, &components, &mut unavailable)
                .await?;
        }
        if !unavailable.is_empty() {
            return Err(self.error(format!(
                "unavailable rustup selections: {}",
                unavailable.into_iter().collect::<Vec<_>>().join("; ")
            )));
        }

        // Installer sidecars are payload too (protocol §3.3), so they are not
        // fetched until every component/target is known to be available.
        let release_file = release_stable_file();
        let (entry, text) = self
            .fetch_text(&release_file.url, MAX_RELEASE_BYTES)
            .await?;
        let release = parse_release_stable(&text).map_err(|error| self.error(error))?;
        self.add_leaf(&entry)?;
        self.installers(&release).await?;
        self.check_complete_plan()
    }

    /// Every planned path must be either an actual metadata leaf or a data
    /// file, and every actual file must be planned. Online inputs stay out.
    fn check_complete_plan(&self) -> Result<(), Error> {
        let planned: BTreeSet<&str> = self
            .plan
            .files()
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        if let Some(path) = self
            .leaves
            .keys()
            .find(|path| self.data.contains_key(*path))
        {
            return Err(self.error(format!("{path} is both structural metadata and payload")));
        }
        for file in self.plan.files() {
            if let Some(leaf) = self.leaves.get(&file.path) {
                check_plan_leaf(file, leaf).map_err(|error| self.error(error))?;
            } else if let Some(data) = self.data.get(&file.path) {
                if data.url != file.url
                    || file.sha256.as_deref().is_some_and(|expected| {
                        data.expected.map(|hash| hash.to_hex()).as_deref() != Some(expected)
                    })
                {
                    return Err(self.error(format!("conflicting plan data for {}", file.path)));
                }
            } else {
                return Err(self.error(format!("{} was not fetched or planned", file.path)));
            }
        }
        for path in self.leaves.keys().chain(self.data.keys()) {
            if !planned.contains(path.as_str()) {
                return Err(self.error(format!("unplanned rustup path {path}")));
            }
        }
        Ok(())
    }

    /// Fetch every remaining data file and build a complete actual selection.
    async fn download(&mut self) -> Result<Selection, Error> {
        let data: Vec<DataFile> = self.data.values().cloned().collect();
        for file in data {
            let entry = self
                .fetch(
                    &file.url,
                    file.expected,
                    file.expected_size,
                    file.max_size.unwrap_or(u64::MAX),
                )
                .await?;
            self.add_leaf(&entry)?;
            self.data.remove(&file.path);
        }
        self.check_complete_plan()?;
        let selection = Selection::new(
            &self.repository.id,
            self.leaves.values().cloned().collect(),
            self.online_inputs.values().cloned().collect(),
        );
        selection
            .validate(&self.repository.id)
            .map_err(|error| self.state(error))?;
        for leaf in &selection.leaves {
            if !self.online.store.contains(&leaf.sha256)? {
                return Err(self.state(format!("{} is not stored", leaf.path)));
            }
            let actual = self
                .online
                .store
                .size(&leaf.sha256)?
                .ok_or_else(|| self.state(format!("{} has no size", leaf.path)))?;
            if actual != leaf.size {
                return Err(self.state(format!(
                    "{} has size {actual}, selection records {}",
                    leaf.path, leaf.size
                )));
            }
        }
        Ok(selection)
    }
}

/// Check a pure plan file against the actual leaf fetched for it.
fn check_plan_leaf(file: &PlanFile, leaf: &SelectedLeaf) -> Result<(), String> {
    if file.url != leaf.url {
        return Err(format!("{} changed URL", file.path));
    }
    if file
        .sha256
        .as_deref()
        .is_some_and(|expected| expected != leaf.sha256.to_hex())
    {
        return Err(format!("{} changed SHA-256", file.path));
    }
    if file.size.is_some_and(|expected| expected != leaf.size) {
        return Err(format!("{} changed size", file.path));
    }
    Ok(())
}

/// Parse a manifest sidecar's exact two-space filename form and hash.
fn parse_manifest_sidecar(text: &str, filename: &str) -> Result<String, String> {
    let sidecar = parse_sha256_sidecar(text).map_err(|error| error.to_string())?;
    if !text.get(64..).is_some_and(|rest| rest.starts_with("  ")) {
        return Err("expected `<hash>  <filename>`".to_string());
    }
    sidecar
        .verify_filename(Some(filename))
        .map_err(|error| error.to_string())?;
    Ok(sidecar.sha256)
}

/// Parse an installer sidecar's exact `*./` form and Linux/Windows filename.
fn parse_installer_sidecar(text: &str, filename: &str) -> Result<Hash, String> {
    let sidecar = parse_sha256_sidecar(text).map_err(|error| error.to_string())?;
    // The recorded Windows response is a bare 64-character hash plus LF,
    // without a filename. The URL already names the exact .exe sidecar;
    // Linux and named Windows forms retain mandatory filename verification.
    if std::path::Path::new(filename)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        && sidecar.filename.is_none()
    {
        return Hash::from_hex(&sidecar.sha256).map_err(|error| error.to_string());
    }
    if !text.get(64..).is_some_and(|rest| rest.starts_with(" *./")) {
        return Err("expected `<hash> *./<filename>`".to_string());
    }
    sidecar
        .verify_filename(Some(filename))
        .map_err(|error| error.to_string())?;
    Hash::from_hex(&sidecar.sha256).map_err(|error| error.to_string())
}

/// Return the channel/date asserted by an exact dated channel-manifest path.
fn dated_path_channel(path: &str) -> Option<(Channel, jiff::civil::Date)> {
    let rest = path.strip_prefix("static.rust-lang.org/dist/")?;
    let (date, filename) = rest.split_once('/')?;
    if filename.contains('/') {
        return None;
    }
    let channel = filename
        .strip_prefix("channel-rust-")
        .and_then(|name| name.strip_suffix(".toml"))?
        .parse()
        .ok()?;
    let date = date.parse().ok()?;
    Some((channel, date))
}

/// Whether a served path is structural under the shared core rules.
fn structural_path(path: &str) -> bool {
    let Some((host, rest)) = path.split_once('/') else {
        return false;
    };
    let mut names: Vec<&str> = rest.split('/').collect();
    if let Some(last) = names.last_mut()
        && last.is_empty()
    {
        *last = ".";
    }
    Kind::Rustup.is_structural(host, &names)
}

/// Count every payload file not already stored. Known lengths form the byte
/// request; unknown lengths count as files and consume no byte budget.
fn missing(online: &Online, pending: &Pending) -> Result<Missing, Error> {
    let mut total = Missing::default();
    for leaf in pending.leaves.values() {
        if structural_path(&leaf.path) || online.store.contains(&leaf.sha256)? {
            continue;
        }
        total.bytes = total.bytes.saturating_add(leaf.size);
    }
    for file in pending.data.values() {
        if structural_path(&file.path) {
            continue;
        }
        let stored = match file.expected {
            Some(hash) => online.store.contains(&hash)?,
            None => false,
        };
        if stored {
            continue;
        }
        match file.expected_size {
            Some(size) => total.bytes = total.bytes.saturating_add(size),
            None => total.unknown = total.unknown.saturating_add(1),
        }
    }
    Ok(total)
}

/// Plan only from the authoritative selection's path/hash/size records.
fn plan_selection(
    online: &Online,
    repository: &RustupRepository,
    view: &str,
) -> Result<Built, Error> {
    if view != repository.id {
        return Err(Error::Config(format!("{view}: not the rustup repository")));
    }
    let Some(selection) = read_selection(online, repository)? else {
        return Ok(Built::Skip(format!(
            "{view}: nothing synced yet; run `agm sync`"
        )));
    };
    let mut files = Vec::with_capacity(selection.leaves.len());
    for leaf in &selection.leaves {
        if !online.store.contains(&leaf.sha256)? {
            return Err(Error::plan(
                view,
                format!("{} is missing; run `agm sync`", leaf.path),
            ));
        }
        let actual = online
            .store
            .size(&leaf.sha256)?
            .ok_or_else(|| Error::plan(view, format!("{} has no stored size", leaf.path)))?;
        if actual != leaf.size {
            return Err(Error::plan(
                view,
                format!(
                    "{} has size {actual}, selection records {}; run `agm sync`",
                    leaf.path, leaf.size
                ),
            ));
        }
        files.push(SnapshotFile {
            path: leaf.path.clone(),
            hash: leaf.sha256,
            size: leaf.size,
        });
    }
    Ok(Built::Go(Planned {
        files,
        upstream_point: selection.upstream_point.clone(),
        note: format!(
            " ({} leaves, {} online inputs)",
            selection.leaves.len(),
            selection.online_inputs.len()
        ),
        kind: Kind::Rustup,
        view: None,
        instead: None,
        recorded: None,
    }))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::io;

    use agm_src_http::{BoxBody, FetchError, FetchSpec, Fetcher, Headers, ReadBody};
    use agm_testutil::TestDir;

    use super::*;
    use crate::config::CONFIG_FILE;
    use crate::sync::{session, sync_within};

    const HOST: &str = "x86_64-unknown-linux-gnu";
    const WINDOWS: &str = "x86_64-pc-windows-msvc";
    const TARGET: &str = "wasm32-unknown-unknown";
    const NOW: &str = "2026-12-19T00:00:00Z";
    const OLD_DATED: &str = "static.rust-lang.org/dist/2026-01-02/channel-rust-stable.toml";
    const OLD_VERSIONED: &str = "static.rust-lang.org/dist/channel-rust-1.0.0.toml";
    const NEW_DATED: &str = "static.rust-lang.org/dist/2026-02-03/channel-rust-stable.toml";
    const NEW_VERSIONED: &str = "static.rust-lang.org/dist/channel-rust-1.1.0.toml";
    const CANONICAL: &str = "static.rust-lang.org/dist/channel-rust-stable.toml";

    /// An in-memory upstream with content-hash validators. A matching
    /// validator receives 304; changed or missing content receives 200/404.
    struct Mock {
        files: BTreeMap<String, Vec<u8>>,
        calls: RefCell<Vec<FetchSpec>>,
        omit_content_length: bool,
    }

    impl Mock {
        fn new(files: Vec<(String, Vec<u8>)>) -> Self {
            let files = files
                .into_iter()
                .map(|(path, body)| (format!("https://{path}"), body))
                .collect();
            Self {
                files,
                calls: RefCell::new(Vec::new()),
                omit_content_length: false,
            }
        }

        fn without_content_length(mut self) -> Self {
            self.omit_content_length = true;
            self
        }

        fn pipeline() -> Self {
            Self::new(agm_src_rustup::testing::pipeline_fixture().files)
        }

        fn remove(&mut self, path: &str) {
            self.files.remove(&format!("https://{path}"));
        }
    }

    impl Fetcher for Mock {
        fn get(
            &self,
            spec: &FetchSpec,
        ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
            self.calls.borrow_mut().push(spec.clone());
            let Some(body) = self.files.get(&spec.url).cloned() else {
                let headers = Headers {
                    etag: None,
                    last_modified: None,
                    content_length: Some(0),
                    range_start: None,
                    status: 404,
                    extra: BTreeMap::new(),
                };
                return std::future::ready(Ok((
                    headers,
                    Box::pin(ReadBody(io::Cursor::new(Vec::new()))) as BoxBody<'_>,
                )));
            };
            let etag = Hash::of(&body).to_hex();
            if spec.etag.as_deref() == Some(etag.as_str()) {
                let headers = Headers {
                    etag: Some(etag),
                    last_modified: None,
                    content_length: Some(0),
                    range_start: None,
                    status: 304,
                    extra: BTreeMap::new(),
                };
                return std::future::ready(Ok((
                    headers,
                    Box::pin(ReadBody(io::Cursor::new(Vec::new()))) as BoxBody<'_>,
                )));
            }
            let headers = Headers {
                etag: Some(etag),
                last_modified: None,
                content_length: if self.omit_content_length {
                    None
                } else {
                    u64::try_from(body.len()).ok()
                },
                range_start: None,
                status: 200,
                extra: BTreeMap::new(),
            };
            std::future::ready(Ok((
                headers,
                Box::pin(ReadBody(io::Cursor::new(body))) as BoxBody<'_>,
            )))
        }
    }

    fn now() -> jiff::Timestamp {
        NOW.parse().expect("reference time")
    }

    fn make_online(tag: &str, config: &str) -> (TestDir, Online) {
        let dir = TestDir::new(tag);
        fs::write(dir.join(CONFIG_FILE), config).expect("write config");
        let online = Online::open(&dir).expect("open online");
        (dir, online)
    }

    fn config(toolchains: &str, formats: &str) -> String {
        format!(
            "[repository.r]\nkind = \"rustup\"\ntoolchains = {toolchains}\n\
             hosts = [\"{HOST}\"]\ntargets = [\"{TARGET}\"]\nprofile = \"minimal\"\n\
             formats = {formats}\n"
        )
    }

    fn online(tag: &str, toolchains: &str, formats: &str) -> (TestDir, Online) {
        make_online(tag, &config(toolchains, formats))
    }

    fn sync(online: &Online, mock: &Mock) -> SyncReport {
        let engine = agm_fetch::Engine::new(mock).expect("engine");
        sync_within(online, now(), &engine, |_| Ok(u64::MAX)).expect("contained sync report")
    }

    fn repository(online: &Online) -> &RustupRepository {
        online.config.repositories["r"].rustup().expect("rustup")
    }

    fn selection(online: &Online) -> Selection {
        read_selection(online, repository(online))
            .expect("read selection")
            .expect("selection exists")
    }

    fn planned(online: &Online) -> (Vec<SnapshotFile>, String) {
        match plan_selection(online, repository(online), "r").expect("plan selection") {
            Built::Go(planned) => (planned.files, planned.upstream_point),
            Built::Skip(line) => panic!("selection was not planned: {line}"),
        }
    }

    fn manifest_aliases(files: &[SnapshotFile]) -> Vec<&str> {
        files
            .iter()
            .map(|file| file.path.as_str())
            .filter(|path| {
                path.contains("channel-rust-")
                    && std::path::Path::new(path)
                        .extension()
                        .is_some_and(|extension| extension == "toml")
            })
            .collect()
    }

    fn assert_success(report: &SyncReport) {
        assert!(report.failed.is_empty(), "{:?}", report.failed);
    }

    /// Advance one explicit manifest to a new component hash and re-sign its
    /// test sidecar with the new manifest hash, leaving the old generation's
    /// store blobs untouched for atomicity assertions.
    fn retarget_manifest(
        mut files: Vec<(String, Vec<u8>)>,
        manifest_path: &str,
        component_path: &str,
        old_hash: Hash,
        new_hash: Hash,
    ) -> Vec<(String, Vec<u8>)> {
        let component_name = component_path.rsplit('/').next().unwrap();
        let mut manifest = None;
        for (path, body) in &mut files {
            if path == manifest_path {
                let text = String::from_utf8(body.clone()).unwrap();
                assert!(text.contains(component_name));
                *body = text
                    .replace(&old_hash.to_hex(), &new_hash.to_hex())
                    .into_bytes();
                manifest = Some(body.clone());
            }
        }
        let manifest = manifest.expect("manifest to retarget");
        let manifest_hash = Hash::of(&manifest).to_hex();
        for (path, body) in &mut files {
            if path == &format!("{manifest_path}.sha256") {
                let mut text = String::from_utf8(body.clone()).unwrap();
                text.replace_range(..64, &manifest_hash);
                *body = text.into_bytes();
            }
        }
        files
    }

    fn assert_common(online: &Online, expect_manifest_list: bool) {
        let selected = selection(online);
        let (files, point) = planned(online);
        assert_eq!(point, selected.upstream_point);
        assert_eq!(point.len(), "rustup ".len() + 64);
        assert!(
            files
                .iter()
                .all(|file| !file.path.ends_with("manifests.txt")
                    && !file.path.contains("artifacts"))
        );
        assert_eq!(
            selected.online_inputs().len(),
            usize::from(expect_manifest_list)
        );
        if expect_manifest_list {
            assert_eq!(selected.online_inputs()[0].url, MANIFESTS_URL);
        }
        for path in [
            format!("static.rust-lang.org/rustup/dist/{HOST}/rustup-init"),
            format!("static.rust-lang.org/rustup/dist/{HOST}/rustup-init.sha256"),
            format!("static.rust-lang.org/rustup/archive/1.29.4/{HOST}/rustup-init"),
            format!("static.rust-lang.org/rustup/archive/1.29.4/{HOST}/rustup-init.sha256"),
            "sh.rustup.rs/".to_string(),
        ] {
            assert!(files.iter().any(|file| file.path == path), "{path}");
        }
        for file in files {
            assert!(online.store.contains(&file.hash).unwrap());
            assert_eq!(online.store.size(&file.hash).unwrap(), Some(file.size));
        }
    }

    fn assert_selector(
        tag: &str,
        toolchains: &str,
        expected: &[&str],
        expect_manifest_list: bool,
    ) -> (TestDir, Online, Mock) {
        let (dir, online) = online(tag, toolchains, "[\"xz\"]");
        let mock = Mock::pipeline();
        let report = sync(&online, &mock);
        assert_success(&report);
        assert_common(&online, expect_manifest_list);
        let (files, _) = planned(&online);
        assert_eq!(manifest_aliases(&files), expected, "{tag}");
        assert!(
            files
                .iter()
                .filter(|file| file.path.contains(".tar."))
                .all(|file| file.path.ends_with(".tar.xz")),
            "xz is the default"
        );
        (dir, online, mock)
    }

    #[test]
    fn a_recorded_sync_replays_to_the_same_selection() {
        let (_fetch_dir, fetch_host) = online("rustup-replay-a", "[\"stable\"]", "[\"xz\"]");
        let (_sign_dir, sign_host) = online("rustup-replay-b", "[\"stable\"]", "[\"xz\"]");
        let mock = Mock::pipeline();
        let engine = agm_fetch::Engine::new(&mock).unwrap();
        let record = crate::testing::assert_replays(&fetch_host, &sign_host, &engine, now());
        assert!(
            record.requests().len() > 3,
            "{:?}",
            record.requests().keys()
        );
    }

    #[test]
    fn explicit_dated_tracking_and_latest_n_select_exact_aliases() {
        assert_selector("rustup-explicit", "[\"1.0.0\"]", &[OLD_VERSIONED], false);
        assert_selector(
            "rustup-dated",
            "[\"stable-2026-01-02\"]",
            &[OLD_DATED],
            false,
        );
        assert_selector(
            "rustup-tracking",
            "[\"stable\"]",
            &[NEW_DATED, NEW_VERSIONED, CANONICAL],
            false,
        );
        assert_selector(
            "rustup-latest-two",
            "[{ stable = \"latest-n\", n = 2 }]",
            &[
                OLD_DATED,
                NEW_DATED,
                OLD_VERSIONED,
                NEW_VERSIONED,
                CANONICAL,
            ],
            true,
        );
    }

    #[test]
    fn mixed_selectors_are_a_deterministic_union_and_warm_sync_is_unchanged() {
        let selectors =
            "[\"1.0.0\", \"stable-2026-01-02\", \"stable\", { stable = \"latest-n\", n = 2 }]";
        let (dir, online) = online("rustup-mixed", selectors, "[\"xz\"]");
        let mock = Mock::pipeline();
        assert_success(&sync(&online, &mock));
        assert_common(&online, true);
        let before = planned(&online);
        assert_eq!(
            manifest_aliases(&before.0),
            [
                OLD_DATED,
                NEW_DATED,
                OLD_VERSIONED,
                NEW_VERSIONED,
                CANONICAL
            ]
        );
        let selection_bytes = fs::read(online.selection_path("r")).unwrap();
        let calls_before = mock.calls.borrow().len();

        let report = sync(&online, &mock);
        assert_success(&report);
        assert_eq!(report.fetched, 0, "all warm requests are known or 304");
        assert!(report.unchanged > 0);
        assert_eq!(planned(&online), before);
        assert_eq!(
            fs::read(online.selection_path("r")).unwrap(),
            selection_bytes
        );
        assert!(
            mock.calls.borrow()[calls_before..]
                .iter()
                .all(|spec| spec.etag.is_some()),
            "warm metadata revalidates with validators"
        );
        drop(dir);
    }

    #[test]
    fn xz_and_gzip_are_carried_together_and_gz_only_with_xz_fails() {
        let (_dir, both) = online("rustup-xz-gz", "[\"1.0.0\"]", "[\"xz\", \"gz\"]");
        assert_success(&sync(&both, &Mock::pipeline()));
        let (files, _) = planned(&both);
        assert!(files.iter().any(|file| file.path.ends_with(".tar.xz")));
        assert!(files.iter().any(|file| file.path.ends_with(".tar.gz")));

        let (_dir, refused) = online("rustup-gz-only", "[\"1.0.0\"]", "[\"gz\"]");
        let report = sync(&refused, &Mock::pipeline());
        assert!(
            report
                .failed
                .iter()
                .any(|failure| failure.contains("decision 49")),
            "{:?}",
            report.failed
        );
        assert!(!refused.selection_path("r").exists());
    }

    #[test]
    fn every_unavailable_name_is_aggregated_before_data() {
        let text = config("[\"1.0.0\"]", "[\"xz\"]").replace(
            &format!("targets = [\"{TARGET}\"]"),
            "targets = [\"missing-target\"]\ncomponents = [\"missing-one\", \"missing-two\"]",
        );
        let (_dir, online) = make_online("rustup-unavailable", &text);
        let mock = Mock::pipeline();
        let report = sync(&online, &mock);
        let failures = report.failed.join("\n");
        for name in ["missing-one", "missing-two", "missing-target"] {
            assert!(failures.contains(name), "{name}: {failures}");
        }
        assert!(!online.selection_path("r").exists());
        for spec in mock.calls.borrow().iter() {
            let url = spec.url.as_str();
            assert!(
                !url.contains(".tar.")
                    && !url.contains("/rustup/dist/")
                    && !url.contains("/rustup/archive/")
                    && !url.starts_with("https://sh.rustup.rs/"),
                "payload was fetched before availability was known: {url}"
            );
            assert_ne!(url, release_stable_file().url, "release metadata was early");
        }
    }

    #[test]
    fn windows_current_and_archive_installers_and_script_are_fetched() {
        let text = format!(
            "[repository.r]\nkind = \"rustup\"\ntoolchains = [\"stable\"]\n\
             hosts = [\"{HOST}\", \"{WINDOWS}\"]\n"
        );
        let (_dir, online) = make_online("rustup-windows-installers", &text);
        let mock = Mock::pipeline();
        let engine = agm_fetch::Engine::new(&mock).unwrap();
        let selected = session(&online, &engine, None, async |fetch| {
            let repository = repository(&online);
            let mut run = Metadata::new(&online, fetch, repository);
            let release_file = release_stable_file();
            let (entry, text) = run.fetch_text(&release_file.url, MAX_RELEASE_BYTES).await?;
            let release = parse_release_stable(&text).map_err(|error| run.error(error))?;
            run.add_leaf(&entry)?;
            run.installers(&release).await?;
            run.download().await
        })
        .expect("Linux and Windows installers");
        for path in [
            format!("static.rust-lang.org/rustup/dist/{WINDOWS}/rustup-init.exe"),
            format!("static.rust-lang.org/rustup/dist/{WINDOWS}/rustup-init.exe.sha256"),
            format!("static.rust-lang.org/rustup/archive/1.29.4/{WINDOWS}/rustup-init.exe"),
            format!("static.rust-lang.org/rustup/archive/1.29.4/{WINDOWS}/rustup-init.exe.sha256"),
            "sh.rustup.rs/".to_string(),
        ] {
            assert!(
                selected.leaves().iter().any(|leaf| leaf.path == path),
                "{path}"
            );
        }
    }

    #[test]
    fn metadata_and_data_404_hash_and_size_failures_preserve_the_old_plan() {
        let (_dir, online) = online("rustup-atomic-errors", "[\"1.0.0\"]", "[\"xz\"]");
        let mock = Mock::pipeline();
        assert_success(&sync(&online, &mock));
        let old_bytes = fs::read(online.selection_path("r")).unwrap();
        let old_plan = planned(&online);

        let mut missing_alias = Mock::pipeline();
        missing_alias.remove(&format!("{OLD_VERSIONED}.asc"));
        let report = sync(&online, &missing_alias);
        assert!(report.failed.iter().any(|failure| failure.contains("404")));
        assert_eq!(fs::read(online.selection_path("r")).unwrap(), old_bytes);
        assert_eq!(planned(&online), old_plan);

        let component = old_plan
            .0
            .iter()
            .find(|file| file.path.ends_with(".tar.xz"))
            .expect("component")
            .clone();
        let intended = Hash::of(b"intended new component bytes");
        let retargeted = retarget_manifest(
            agm_src_rustup::testing::pipeline_fixture().files,
            OLD_VERSIONED,
            &component.path,
            component.hash,
            intended,
        );
        let mut missing_data = retargeted.clone();
        missing_data.retain(|(path, _)| path != &component.path);
        let report = sync(&online, &Mock::new(missing_data));
        assert!(
            report.failed.iter().any(|failure| failure.contains("404")),
            "{:?}",
            report.failed
        );
        assert_eq!(fs::read(online.selection_path("r")).unwrap(), old_bytes);
        assert_eq!(planned(&online), old_plan);

        let mut wrong_hash = retargeted;
        wrong_hash
            .iter_mut()
            .find(|(path, _)| path == &component.path)
            .unwrap()
            .1 = b"wrong component bytes".to_vec();
        let report = sync(&online, &Mock::new(wrong_hash));
        assert!(
            report
                .failed
                .iter()
                .any(|failure| failure.contains("SHA-256")),
            "{:?}",
            report.failed
        );
        assert_eq!(fs::read(online.selection_path("r")).unwrap(), old_bytes);
        assert_eq!(planned(&online), old_plan);

        let script = installer_script_file();
        let body = b"#!/bin/sh\n# artificial installer script stand-in; do not execute\n";
        let mock = Mock::new(vec![(script.path.clone(), body.to_vec())]);
        let engine = agm_fetch::Engine::new(&mock).unwrap();
        let result = session(&online, &engine, None, async |fetch| {
            fetch
                .url_bounded(
                    None,
                    &script.url,
                    Some(Hash::of(body)),
                    Some(body.len() as u64 + 1),
                    body.len() as u64 + 2,
                )
                .await
        });
        let error = result.unwrap_err();
        assert!(error.to_string().contains("published size"), "{error}");
        assert_eq!(fs::read(online.selection_path("r")).unwrap(), old_bytes);
        assert_eq!(planned(&online), old_plan);
    }

    #[test]
    fn a_rustup_data_failure_does_not_abort_another_kind() {
        let text = format!(
            "{}\n[repository.zhttp]\nkind = \"http\"\nurls = [\"https://example.org/z\"]\n",
            config("[\"1.0.0\"]", "[\"xz\"]")
        );
        let (_dir, online) = make_online("rustup-other-kind", &text);
        let mut files = agm_src_rustup::testing::pipeline_fixture().files;
        files.push(("example.org/z".to_string(), b"other kind".to_vec()));
        assert_success(&sync(&online, &Mock::new(files.clone())));
        let old_bytes = fs::read(online.selection_path("r")).unwrap();
        files.retain(|(path, _)| path != "sh.rustup.rs/");
        let report = sync(&online, &Mock::new(files));
        assert_ne!(report.failed, Vec::<String>::new());
        assert_eq!(fs::read(online.selection_path("r")).unwrap(), old_bytes);
        let index = online.fetch_index("zhttp");
        assert_eq!(
            index.get("https://example.org/z").unwrap().unwrap().sha256,
            Hash::of(b"other kind")
        );
    }

    #[test]
    fn commit_failures_and_a_crash_between_steps_never_make_a_hybrid_plan() {
        let (_dir, online) = online("rustup-commit", "[\"1.0.0\"]", "[\"xz\"]");
        assert_success(&sync(&online, &Mock::pipeline()));
        let old = selection(&online);
        let old_bytes = fs::read(online.selection_path("r")).unwrap();
        let old_plan = planned(&online);
        let body = b"new immutable leaf";
        let hash = online.store.insert(&Hash::of(body), body).unwrap();
        let path =
            "static.rust-lang.org/dist/2026-03-04/rustc-9.9.9-x86_64-unknown-linux-gnu.tar.xz"
                .to_string();
        let url = format!("https://{path}");
        let mut leaves = old.leaves().to_vec();
        leaves.push(SelectedLeaf {
            url: url.clone(),
            path: path.clone(),
            sha256: hash,
            size: body.len() as u64,
        });
        let new = Selection::new("r", leaves, old.online_inputs().to_vec());

        let mut index = online.fetch_index("r");
        let write_called = Cell::new(false);
        let error = commit_steps(
            &online,
            &mut index,
            &new,
            |_, _| Err(Error::state("test", "index save failed")),
            |_, _| {
                write_called.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("index save failed"));
        assert!(!write_called.get());
        assert_eq!(fs::read(online.selection_path("r")).unwrap(), old_bytes);
        assert_eq!(planned(&online), old_plan);

        let mut index = online.fetch_index("r");
        index.insert(IndexEntry {
            url: url.clone(),
            etag: None,
            last_modified: None,
            sha256: hash,
            size: body.len() as u64,
        });
        // The index commit succeeds and the selection write fails before its
        // rename: this is also the state left by a crash between the steps.
        let error = commit_steps(
            &online,
            &mut index,
            &new,
            Online::save_fetch_index,
            |_, _| Err(Error::state("test", "selection write failed")),
        )
        .unwrap_err();
        assert!(error.to_string().contains("selection write failed"));
        assert_eq!(fs::read(online.selection_path("r")).unwrap(), old_bytes);
        assert_eq!(
            planned(&online),
            old_plan,
            "the newer index is not plan input"
        );
        assert_eq!(
            online.fetch_index("r").get(&url).unwrap().unwrap().sha256,
            hash
        );

        // An error reported after the atomic rename may leave the new whole
        // generation, never a mixture of old and new leaves.
        let mut index = online.fetch_index("r");
        index.insert(IndexEntry {
            url: url.clone(),
            etag: None,
            last_modified: None,
            sha256: hash,
            size: body.len() as u64,
        });
        let error = commit_steps(
            &online,
            &mut index,
            &new,
            Online::save_fetch_index,
            |online, selection| {
                write_selection(online, selection)?;
                Err(Error::state("test", "after rename"))
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("after rename"));
        assert_eq!(selection(&online), new);
        let (files, _) = planned(&online);
        assert!(files.iter().any(|file| file.path == path));
        assert_eq!(files.len(), new.leaves().len());
    }

    #[test]
    fn sidecar_forms_are_exact_and_response_bounds_apply_while_streaming() {
        let hash = Hash::of(b"body").to_hex();
        assert_eq!(
            parse_manifest_sidecar(
                &format!("{hash}  channel-rust-stable.toml\n"),
                "channel-rust-stable.toml"
            )
            .unwrap(),
            hash
        );
        for bad in [
            format!("{hash}\n"),
            format!("{hash} *./channel-rust-stable.toml\n"),
            format!("{hash}  channel-rust-beta.toml\n"),
        ] {
            assert!(
                parse_manifest_sidecar(&bad, "channel-rust-stable.toml").is_err(),
                "{bad:?}"
            );
        }
        assert_eq!(
            parse_installer_sidecar(&format!("{hash} *./rustup-init.exe\n"), "rustup-init.exe")
                .unwrap(),
            Hash::of(b"body")
        );
        let windows =
            include_str!("../../agm-src-rustup/tests/fixtures/real-1.100.1/rustup-init.exe.sha256");
        assert_eq!(
            parse_installer_sidecar(windows, "rustup-init.exe").unwrap(),
            Hash::from_hex("0dc87b5146cae6cc2f7dd73ba0c44d5937cdbb50b3937d6a5bb3b9a8f303876b")
                .unwrap()
        );
        assert!(parse_installer_sidecar(windows, "rustup-init").is_err());
        let linux =
            include_str!("../../agm-src-rustup/tests/fixtures/real-1.100.1/rustup-init.sha256");
        assert_eq!(
            parse_installer_sidecar(linux, "rustup-init").unwrap(),
            Hash::from_hex("dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13")
                .unwrap()
        );
        for bad in [
            format!("{hash}  rustup-init.exe\n"),
            format!("{hash} *./rustup-init\n"),
        ] {
            assert!(parse_installer_sidecar(&bad, "rustup-init.exe").is_err());
        }

        let (_dir, online) = online("rustup-stream-bound", "[\"stable\"]", "[\"xz\"]");
        let path =
            "static.rust-lang.org/dist/2026-01-02/rustc-1.0.0-x86_64-unknown-linux-gnu.tar.xz";
        let url = format!("https://{path}");
        let mock = Mock::new(vec![(path.to_string(), b"12345".to_vec())]).without_content_length();
        let engine = agm_fetch::Engine::new(&mock).unwrap();
        let result = session(&online, &engine, None, async |fetch| {
            fetch.url_bounded(None, &url, None, None, 4).await
        });
        let error = result.unwrap_err();
        assert!(error.to_string().contains("byte limit"), "{error}");
        assert!(!online.store.contains(&Hash::of(b"12345")).unwrap());
    }

    #[test]
    fn a_manifest_sidecar_must_match_its_alias_and_bytes() {
        let (_dir, online) = online("rustup-sidecar-bytes", "[\"1.0.0\"]", "[\"xz\"]");
        let mut files = agm_src_rustup::testing::pipeline_fixture().files;
        let manifest_body = files
            .iter()
            .find(|(path, _)| path == OLD_VERSIONED)
            .unwrap()
            .1
            .clone();
        let sidecar = format!("{OLD_VERSIONED}.sha256");
        let body = files
            .iter_mut()
            .find(|(path, _)| path == &sidecar)
            .unwrap()
            .1
            .clone();
        let mut text = String::from_utf8(body).unwrap();
        text.replace_range(..64, &Hash::of(b"not the manifest").to_hex());
        files
            .iter_mut()
            .find(|(path, _)| path == &sidecar)
            .unwrap()
            .1 = text.into_bytes();
        let mock = Mock::new(files);
        let report = sync(&online, &mock);
        assert!(
            report
                .failed
                .iter()
                .any(|failure| failure.contains("expected SHA-256")),
            "{:?}",
            report.failed
        );
        assert!(!online.selection_path("r").exists());
        assert!(!online.store.contains(&Hash::of(&manifest_body)).unwrap());
        let calls = mock.calls.borrow();
        let sidecar_at = calls
            .iter()
            .position(|spec| spec.url == format!("https://{sidecar}"))
            .expect("sidecar request");
        let manifest_at = calls
            .iter()
            .position(|spec| spec.url == format!("https://{OLD_VERSIONED}"))
            .expect("manifest request");
        assert!(sidecar_at < manifest_at, "sidecar must be fetched first");
        assert_eq!(
            calls[manifest_at].expected_sha256,
            Some(Hash::of(b"not the manifest")),
            "the published hash is checked on arrival"
        );
    }

    #[test]
    fn manifest_cannot_inject_structural_metadata_as_a_component() {
        let (_dir, online) = online("rustup-component-metadata", "[\"1.0.0\"]", "[\"xz\"]");
        let mut files = agm_src_rustup::testing::pipeline_fixture().files;
        let malicious = "https://static.rust-lang.org/dist/channel-rust-nightly.toml";
        let mut manifest = None;
        for (path, body) in &mut files {
            if path == OLD_VERSIONED {
                let text = String::from_utf8(body.clone()).unwrap();
                let changed = text.replacen(
                    &format!(
                        "https://static.rust-lang.org/dist/2026-01-02/rustc-1.0.0-{HOST}.tar.xz"
                    ),
                    malicious,
                    1,
                );
                assert_ne!(changed, text, "component URL was replaced");
                *body = changed.into_bytes();
                manifest = Some(body.clone());
            }
        }
        let manifest = manifest.expect("manifest");
        let hash = Hash::of(&manifest).to_hex();
        for (path, body) in &mut files {
            if path == &format!("{OLD_VERSIONED}.sha256") {
                let mut text = String::from_utf8(body.clone()).unwrap();
                text.replace_range(..64, &hash);
                *body = text.into_bytes();
            }
        }
        let mock = Mock::new(files);
        let report = sync(&online, &mock);
        assert!(
            report
                .failed
                .iter()
                .any(|failure| failure.contains("structural metadata")),
            "{:?}",
            report.failed
        );
        assert!(!online.selection_path("r").exists());
        assert!(
            !mock.calls.borrow().iter().any(|spec| spec.url == malicious),
            "the injected metadata URL was fetched"
        );
    }

    #[test]
    fn local_metadata_errors_propagate_through_the_adapter() {
        let (_dir, online) = online("rustup-local-metadata", "[\"1.0.0\"]", "[\"xz\"]");
        let url = release_stable_file().url;
        online
            .store
            .fetch_table("r")
            .put([(url.as_str(), b"not CJSON".as_slice())])
            .unwrap();
        let mock = Mock::pipeline();
        let engine = agm_fetch::Engine::new(&mock).unwrap();
        let result = sync_within(&online, now(), &engine, |_| Ok(u64::MAX));
        assert!(
            matches!(result, Err(Error::State { .. })),
            "local metadata errors must not become view failures: {result:?}"
        );
    }

    #[test]
    fn local_commit_errors_propagate_through_the_adapter() {
        let (_dir, online) = online("rustup-local-commit", "[\"1.0.0\"]", "[\"xz\"]");
        assert_success(&sync(&online, &Mock::pipeline()));
        let path = online.selection_path("r");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let mock = Mock::pipeline();
        let engine = agm_fetch::Engine::new(&mock).unwrap();
        let result = sync_within(&online, now(), &engine, |_| Ok(u64::MAX));
        assert!(
            matches!(result, Err(Error::Io { .. })),
            "local state errors must not become view failures: {result:?}"
        );
    }

    #[test]
    fn explicit_version_rejects_an_incompatible_manifest() {
        let (_dir, online) = online("rustup-explicit-mismatch", "[\"1.0.0\"]", "[\"xz\"]");
        let mut files = agm_src_rustup::testing::pipeline_fixture().files;
        let mut manifest = None;
        for (path, body) in &mut files {
            if path == OLD_VERSIONED {
                let text = String::from_utf8(body.clone()).unwrap();
                *body = text.replacen("1.0.0", "9.9.9", 1).into_bytes();
                manifest = Some(body.clone());
            }
        }
        let manifest = manifest.expect("explicit manifest");
        let hash = Hash::of(&manifest).to_hex();
        for (path, body) in &mut files {
            if path == &format!("{OLD_VERSIONED}.sha256") {
                let mut text = String::from_utf8(body.clone()).unwrap();
                text.replace_range(..64, &hash);
                *body = text.into_bytes();
            }
        }
        let report = sync(&online, &Mock::new(files));
        assert!(
            report
                .failed
                .iter()
                .any(|failure| failure.contains("incompatible release")),
            "{:?}",
            report.failed
        );
        assert!(!online.selection_path("r").exists());
    }

    fn format_fixture() -> Selection {
        Selection::new(
            "r",
            vec![SelectedLeaf {
                url: format!("https://{CANONICAL}"),
                path: CANONICAL.to_string(),
                sha256: Hash::of(b"manifest"),
                size: 8,
            }],
            vec![OnlineInput {
                url: MANIFESTS_URL.to_string(),
                sha256: Hash::of(b"list"),
                size: 4,
            }],
        )
    }

    #[test]
    fn selection_cjson_is_golden_strict_bounded_and_rejects_duplicate_paths() {
        let selection = format_fixture();
        let text = cjson::to_string(&selection).unwrap();
        let expected = format!(
            concat!(
                "{{\"agm\":\"rustup-selection/1\",\"repository\":\"r\",",
                "\"upstream_point\":\"{}\",\"leaves\":[{{",
                "\"url\":\"https://{}\",\"path\":\"{}\",",
                "\"sha256\":\"{}\",\"size\":8}}],\"online_inputs\":[{{",
                "\"url\":\"{}\",\"sha256\":\"{}\",\"size\":4}}]}}"
            ),
            selection.upstream_point,
            CANONICAL,
            CANONICAL,
            Hash::of(b"manifest").to_hex(),
            MANIFESTS_URL,
            Hash::of(b"list").to_hex()
        );
        assert_eq!(text, expected);
        assert_eq!(
            parse_selection(text.as_bytes(), "r", MAX_SELECTION_BYTES).unwrap(),
            selection
        );
        let unknown = text.replacen("\"leaves\"", "\"unknown\":1,\"leaves\"", 1);
        assert!(parse_selection(unknown.as_bytes(), "r", MAX_SELECTION_BYTES).is_err());
        assert!(parse_selection(text.as_bytes(), "other", MAX_SELECTION_BYTES).is_err());
        assert!(parse_selection(text.as_bytes(), "r", 16).is_err());

        let leaf = selection.leaves()[0].clone();
        let duplicate = Selection::new("r", vec![leaf.clone(), leaf], Vec::new());
        assert!(duplicate.validate("r").is_err());

        let two_leaves = format!(
            "[{0},{0}]",
            cjson::to_string(&selection.leaves()[0]).unwrap()
        );
        let mut de = serde_json::Deserializer::from_str(&two_leaves);
        assert!(bounded_vec::<_, SelectedLeaf>(&mut de, 1).is_err());

        let (_dir, online) = online("rustup-selection-bound", "[\"stable\"]", "[\"xz\"]");
        let path = online.selection_path("r");
        fs::write(&path, b"old").unwrap();
        assert!(write_selection_bounded(&online, &selection, 16).is_err());
        assert_eq!(fs::read(path).unwrap(), b"old");
    }

    #[test]
    fn real_manifest_component_paths_pass_the_online_validator() {
        let manifest = parse_manifest(include_str!(
            "../../agm-src-rustup/tests/fixtures/real-1.100.1/channel-rust-1.100.1.toml"
        ))
        .expect("real manifest");
        let selection = ComponentSelection::new(
            vec![HOST.to_string()],
            vec![TARGET.to_string()],
            agm_src_rustup::Profile::Minimal,
            vec!["rust-analysis".to_string()],
            BTreeSet::from([agm_src_rustup::Format::Xz]),
        )
        .expect("real component selection");
        let plan = select_components(&manifest, &selection).expect("real component plan");
        assert_eq!(plan.len(), 5, "minimal three, cross target, rust-analysis");
        for file in plan.files() {
            validate_leaf_path(&file.path).unwrap_or_else(|error| panic!("{}: {error}", file.path));
        }
    }

    #[test]
    fn selection_accepts_only_protocol_leaf_paths() {
        for path in [
            "static.rust-lang.org/dist/manifests.txt",
            "static.rust-lang.org/dist/2026-01-02/.agm-evil",
            "static.rust-lang.org/dist/2026-01-02/artifacts/rustc.tar.gz",
            "static.rust-lang.org/dist/2026-01-02/rustc-1.0.0-src.tar.gz",
            "static.rust-lang.org/dist/old.txt",
            "static.rust-lang.org/dist/2026-01-02/not-a-component.tar.gz",
            "static.rust-lang.org/other/file",
            "sh.rustup.rs/rustup-init",
        ] {
            let selection = Selection::new(
                "r",
                vec![SelectedLeaf {
                    url: format!("https://{path}"),
                    path: path.to_string(),
                    sha256: Hash::of(b"x"),
                    size: 1,
                }],
                Vec::new(),
            );
            assert!(selection.validate("r").is_err(), "accepted {path}");
        }
        for path in [
            "static.rust-lang.org/dist/2026-01-02/rustc-1.0.0-x86_64-unknown-linux-gnu.tar.xz",
            "static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init",
            "static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init.sha256",
            "static.rust-lang.org/rustup/archive/1.29.4/x86_64-pc-windows-msvc/rustup-init.exe",
            "static.rust-lang.org/rustup/archive/1.29.4/x86_64-pc-windows-msvc/rustup-init.exe.sha256",
            "sh.rustup.rs/",
        ] {
            let selection = Selection::new(
                "r",
                vec![SelectedLeaf {
                    url: format!("https://{path}"),
                    path: path.to_string(),
                    sha256: Hash::of(b"x"),
                    size: 1,
                }],
                Vec::new(),
            );
            selection
                .validate("r")
                .unwrap_or_else(|error| panic!("{path}: {error}"));
        }
    }
}
