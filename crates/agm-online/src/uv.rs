//! The `uv` repository (H8, DESIGN §9.3, decision 61): uv's releases for
//! the configured triples, chosen through the GitHub API as a
//! `github-release` view chooses tags, and the Python builds each release's
//! list (`download-metadata.json` at its tag, check C3) names for the
//! configured Pythons and triples.
//!
//! The sync writes `uv-selection/1` (DESIGN §3.5), online only, last and
//! whole; the plan serves each leaf at its `github.com` path and under
//! Astral's names, and each installer at its short URLs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use agm_core::build::SnapshotFile;
use agm_core::cjson;
use agm_core::root::Kind;
use agm_core::store::Hash;
use agm_src_ghrel::Release;
use agm_src_http::{FetchIndex, IndexEntry};
use agm_src_uv::{
    UV_REPO, astral_alias, download_metadata_urls, installer_paths, leaf_path,
    parse_download_metadata, release_assets, select_builds,
};
use serde::{Deserialize, Serialize};

use crate::config::{GithubAssets, UvRepository};
use crate::dir::Online;
use crate::error::Error;
use crate::github_release::{ApiCache, resolve_releases};
use crate::kind::{Local, Missing, UpstreamSync};
use crate::pypi::read_blob;
use crate::release::{Built, Planned};
use crate::rustup::{OnlineInput, SelectedLeaf};
use crate::sync::{Fetch, SyncReport, UrlJob};

/// The format of the selection.
const SELECTION_FORMAT: &str = "uv-selection/1";
/// The largest selection read.
const MAX_SELECTION: u64 = 64 * 1024 * 1024;
/// The most leaves of a selection.
const MAX_LEAVES: usize = 1_000_000;
/// The largest list of builds read: uv 0.14.0's is 3.9 MB.
const MAX_LIST: u64 = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// the selection document
// ---------------------------------------------------------------------------

/// One uv release of a selection.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Version {
    tag: String,
    /// Whether this is the newest release chosen, whose installer is
    /// served at the latest installer's URLs.
    latest: bool,
}

/// A complete `uv-selection/1`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    agm: String,
    repository: String,
    upstream_point: String,
    versions: Vec<Version>,
    leaves: Vec<SelectedLeaf>,
    online_inputs: Vec<OnlineInput>,
    cache: Vec<ApiCache>,
}

impl Selection {
    /// Every leaf, sorted by path.
    pub(crate) fn leaves(&self) -> &[SelectedLeaf] {
        &self.leaves
    }

    /// The lists of builds this selection read.
    pub(crate) fn online_inputs(&self) -> &[OnlineInput] {
        &self.online_inputs
    }

    fn validate(&self, repository: &str) -> Result<(), String> {
        if self.agm != SELECTION_FORMAT {
            return Err(format!("expected {SELECTION_FORMAT}, found {:?}", self.agm));
        }
        if self.repository != repository {
            return Err(format!("selection is for {:?}", self.repository));
        }
        if self.leaves.len() > MAX_LEAVES {
            return Err(format!("more than {MAX_LEAVES} leaves"));
        }
        if self
            .versions
            .windows(2)
            .any(|pair| pair[0].tag >= pair[1].tag)
            || self
                .versions
                .iter()
                .filter(|version| version.latest)
                .count()
                != 1
        {
            return Err("versions are not sorted unique tags with one latest".to_string());
        }
        if self
            .leaves
            .windows(2)
            .any(|pair| pair[0].path >= pair[1].path)
        {
            return Err("leaves are not sorted by unique path".to_string());
        }
        for leaf in &self.leaves {
            if leaf_path(&leaf.url).map_err(|error| error.to_string())? != leaf.path {
                return Err(format!("{}: not the path of its URL", leaf.url));
            }
        }
        let lists: BTreeSet<String> = self
            .versions
            .iter()
            .flat_map(|version| download_metadata_urls(&version.tag))
            .collect();
        if let Some(input) = self
            .online_inputs
            .iter()
            .find(|input| !lists.contains(&input.url))
        {
            return Err(format!("{}: not the list of a version", input.url));
        }
        if self.upstream_point != point(&self.versions, &self.leaves, &self.online_inputs) {
            return Err("upstream_point does not match the selection".to_string());
        }
        Ok(())
    }
}

/// `uv <hex>` over the resolved records, NUL between fields.
fn point(versions: &[Version], leaves: &[SelectedLeaf], online_inputs: &[OnlineInput]) -> String {
    let mut hasher = Hash::hasher();
    let mut put = |parts: &[&str]| {
        for part in parts {
            hasher.update(part.as_bytes());
            hasher.update(&[0]);
        }
    };
    for version in versions {
        put(&[
            "V",
            &version.tag,
            if version.latest { "latest" } else { "" },
        ]);
    }
    for leaf in leaves {
        put(&[
            "L",
            &leaf.url,
            &leaf.path,
            &leaf.sha256.to_hex(),
            &leaf.size.to_string(),
        ]);
    }
    for input in online_inputs {
        put(&[
            "I",
            &input.url,
            &input.sha256.to_hex(),
            &input.size.to_string(),
        ]);
    }
    format!("uv {}", hasher.finish().0.to_hex())
}

/// The selection of `repository`, if there is one.
///
/// # Errors
/// Returns an error when it cannot be read or is not a valid selection.
pub(crate) fn read_selection(
    online: &Online,
    repository: &UvRepository,
) -> Result<Option<Selection>, Error> {
    let path = online.selection_path(&repository.id);
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    let selection: Selection =
        cjson::from_reader(agm_core::fsio::Bounded::new(file, MAX_SELECTION))
            .map_err(|error| Error::state(path.display().to_string(), error))?;
    selection
        .validate(&repository.id)
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    Ok(Some(selection))
}

/// Replace the selection, atomically.
fn write_selection(online: &Online, selection: &Selection) -> Result<(), Error> {
    selection
        .validate(&selection.repository)
        .map_err(|error| Error::selection(&selection.repository, error))?;
    let path = online.selection_path(&selection.repository);
    agm_core::fsio::write_atomic_with(&path, |out| {
        cjson::to_writer(out, selection).map_err(std::io::Error::other)
    })
    .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}

// ---------------------------------------------------------------------------
// the adapter
// ---------------------------------------------------------------------------

/// One file of the data phase, its hash known from its release or list.
#[derive(Clone, Debug)]
struct DataFile {
    url: String,
    path: String,
    expected: Option<Hash>,
    size: Option<u64>,
}

/// What the metadata phase leaves for the data phase.
struct Pending {
    index: FetchIndex,
    versions: Vec<Version>,
    online_inputs: Vec<OnlineInput>,
    cache: Vec<ApiCache>,
    data: Vec<DataFile>,
}

/// The adapter of the one `uv` repository.
pub(crate) struct Adapter<'a> {
    repository: &'a UvRepository,
    pending: Option<Pending>,
    fetched: u64,
    unchanged: u64,
    notes: Vec<String>,
    failed: Vec<String>,
}

impl<'a> Adapter<'a> {
    pub(crate) fn new(repository: &'a UvRepository) -> Self {
        Self {
            repository,
            pending: None,
            fetched: 0,
            unchanged: 0,
            notes: Vec::new(),
            failed: Vec::new(),
        }
    }

    fn fail(&self, message: impl std::fmt::Display) -> Error {
        Error::selection(&self.repository.id, message)
    }

    /// The metadata phase: the releases, their assets and lists, and the
    /// builds the lists name.
    async fn resolve(
        &mut self,
        online: &Online,
        fetch: &Fetch<'_>,
        now: jiff::Timestamp,
    ) -> Result<Pending, Error> {
        let id = &self.repository.id;
        let mut cache = read_selection(online, self.repository)?
            .map_or_else(Vec::new, |selection| selection.cache);
        let assets = GithubAssets {
            repo: agm_src_ghrel::parse_repo(UV_REPO).map_err(|error| self.fail(error))?,
            tags: self.repository.versions.clone(),
            // Every asset: one a release lacks is a note, not a failure.
            files: vec!["*".to_string()],
        };
        let releases = resolve_releases(online, fetch, now, id, &assets, &mut cache).await?;
        let latest = newest(&releases).ok_or_else(|| self.fail("no uv release chosen"))?;
        let mut index = online.fetch_index(id);
        let mut data = BTreeMap::new();
        let mut versions = Vec::new();
        let mut online_inputs = Vec::new();
        for release in &releases {
            versions.push(Version {
                tag: release.tag.clone(),
                latest: release.tag == latest,
            });
            self.release_files(release, &mut data)?;
            let (input, text) = self.list(online, fetch, &mut index, &release.tag).await?;
            online_inputs.push(input);
            let builds = parse_download_metadata(&text)
                .map_err(|error| self.fail(format!("uv {}'s list: {error}", release.tag)))?;
            drop(text);
            let selected =
                select_builds(&builds, &self.repository.pythons, &self.repository.triples);
            self.notes.extend(
                selected
                    .notes
                    .iter()
                    .map(|note| format!("{id}: uv {}: {note}", release.tag)),
            );
            for build in selected.builds {
                let file = DataFile {
                    path: leaf_path(&build.url).map_err(|error| self.fail(error))?,
                    expected: build
                        .sha256
                        .as_deref()
                        .map(Hash::from_hex)
                        .transpose()
                        .map_err(|error| self.fail(error))?,
                    url: build.url,
                    size: None,
                };
                add_data(&mut data, file).map_err(|error| self.fail(error))?;
            }
        }
        versions.sort_by(|left, right| left.tag.cmp(&right.tag));
        online_inputs.sort_by(|left, right| left.url.cmp(&right.url));
        Ok(Pending {
            index,
            versions,
            online_inputs,
            cache,
            data: data.into_values().collect(),
        })
    }

    /// The assets of `release` a site needs, into `data`; one it lacks is
    /// a note.
    fn release_files(
        &mut self,
        release: &Release,
        data: &mut BTreeMap<String, DataFile>,
    ) -> Result<(), Error> {
        for name in release_assets(&self.repository.triples) {
            let Some(asset) = release.assets.iter().find(|asset| asset.name == name) else {
                self.notes.push(format!(
                    "{}: uv {} has no asset {name}",
                    self.repository.id, release.tag
                ));
                continue;
            };
            let file = DataFile {
                path: leaf_path(&asset.url).map_err(|error| self.fail(error))?,
                expected: asset
                    .sha256
                    .as_deref()
                    .map(Hash::from_hex)
                    .transpose()
                    .map_err(|error| self.fail(error))?,
                url: asset.url.clone(),
                size: asset.size,
            };
            add_data(data, file).map_err(|error| self.fail(error))?;
        }
        Ok(())
    }

    /// The list of builds of uv `tag`, at its current place, else its
    /// older one; an online input.
    async fn list(
        &mut self,
        online: &Online,
        fetch: &Fetch<'_>,
        index: &mut FetchIndex,
        tag: &str,
    ) -> Result<(OnlineInput, String), Error> {
        let mut last = None;
        for url in download_metadata_urls(tag) {
            let previous = index.get(&url)?;
            let job = UrlJob::plain(&url, previous.clone());
            let result = fetch
                .urls_within(std::slice::from_ref(&job), MAX_LIST)
                .await
                .pop()
                .unwrap_or_else(|| Err(self.fail(format!("{url}: not fetched"))));
            let entry = match result {
                Ok(Some(entry)) => {
                    self.fetched += 1;
                    index.insert(entry.clone());
                    entry
                }
                Ok(None) => {
                    self.unchanged += 1;
                    previous.ok_or_else(|| self.fail(format!("{url}: 304 without a known body")))?
                }
                Err(error) if error.status() == Some(404) => {
                    last = Some(error);
                    continue;
                }
                Err(error) => return Err(error),
            };
            let text = text_of(online, &entry)?;
            let input = OnlineInput {
                url: entry.url,
                sha256: entry.sha256,
                size: entry.size,
            };
            return Ok((input, text));
        }
        Err(last.unwrap_or_else(|| self.fail(format!("uv {tag}: no list of builds"))))
    }

    /// The data phase: the files the store lacks, then the selection.
    async fn fetch_data(
        &mut self,
        online: &Online,
        fetch: &Fetch<'_>,
        pending: Pending,
    ) -> Result<Selection, Error> {
        let Pending {
            mut index,
            versions,
            online_inputs,
            cache,
            data,
        } = pending;
        let mut leaves = BTreeMap::new();
        let mut jobs = Vec::new();
        for file in data {
            if let Some(hash) = file.expected
                && let Some(size) = online.store.size(&hash)?
            {
                if file.size.is_some_and(|expected| expected != size) {
                    return Err(self.fail(format!(
                        "{}: the store's size is not the release's",
                        file.url
                    )));
                }
                leaves.insert(
                    file.path.clone(),
                    SelectedLeaf {
                        url: file.url,
                        path: file.path,
                        sha256: hash,
                        size,
                    },
                );
                continue;
            }
            jobs.push(UrlJob {
                previous: index.get(&file.url)?,
                url: file.url,
                expected: file.expected,
                expected_size: file.size,
                signed: None,
            });
        }
        let results = fetch.urls(&jobs).await;
        let mut failed = Vec::new();
        for (job, result) in jobs.into_iter().zip(results) {
            let entry = match result {
                Ok(Some(entry)) => {
                    self.fetched += 1;
                    index.insert(entry.clone());
                    entry
                }
                Ok(None) => {
                    self.unchanged += 1;
                    let Some(entry) = job.previous else {
                        failed.push(format!("{}: 304 without a known body", job.url));
                        continue;
                    };
                    entry
                }
                Err(error) if error.is_view() => {
                    failed.push(error.to_string());
                    continue;
                }
                Err(error) => return Err(error),
            };
            let path = leaf_path(&entry.url).map_err(|error| self.fail(error))?;
            leaves.insert(
                path.clone(),
                SelectedLeaf {
                    url: entry.url,
                    path,
                    sha256: entry.sha256,
                    size: entry.size,
                },
            );
        }
        if !failed.is_empty() {
            online.save_fetch_index(&mut index)?;
            return Err(self.fail(failed.join("; ")));
        }
        let leaves: Vec<SelectedLeaf> = leaves.into_values().collect();
        let selection = Selection {
            agm: SELECTION_FORMAT.to_string(),
            repository: self.repository.id.clone(),
            upstream_point: point(&versions, &leaves, &online_inputs),
            versions,
            leaves,
            online_inputs,
            cache,
        };
        online.save_fetch_index(&mut index)?;
        write_selection(online, &selection)?;
        Ok(selection)
    }
}

/// The newest of `releases` by version, its tag.
fn newest(releases: &[Release]) -> Option<String> {
    releases
        .iter()
        .max_by(|left, right| {
            match (
                left.tag.parse::<agm_src_pypi::Version>(),
                right.tag.parse::<agm_src_pypi::Version>(),
            ) {
                (Ok(left), Ok(right)) => left.cmp(&right),
                _ => left.tag.cmp(&right.tag),
            }
        })
        .map(|release| release.tag.clone())
}

/// A stored list's text.
fn text_of(online: &Online, entry: &IndexEntry) -> Result<String, Error> {
    let bytes = read_blob(online, &entry.url, entry.sha256, entry.size, MAX_LIST)?;
    String::from_utf8(bytes).map_err(|_| Error::selection(&entry.url, "not UTF-8"))
}

/// Merge one data file, refusing two hashes for one path.
fn add_data(data: &mut BTreeMap<String, DataFile>, file: DataFile) -> Result<(), String> {
    if let Some(known) = data.get(&file.path) {
        if known.expected != file.expected {
            return Err(format!("{}: named with two hashes", file.url));
        }
        return Ok(());
    }
    data.insert(file.path.clone(), file);
    Ok(())
}

/// A view's failure, which keeps its previous selection.
fn view_message(error: &Error) -> String {
    format!("{error}; previous selection stays")
}

impl UpstreamSync for Adapter<'_> {
    fn metadata<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        now: jiff::Timestamp,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(async move {
            match self.resolve(online, fetch, now).await {
                Ok(pending) => {
                    self.pending = Some(pending);
                    Ok(())
                }
                Err(error) if error.is_view() => {
                    Err(Error::selection(&self.repository.id, view_message(&error)))
                }
                Err(error) => Err(error),
            }
        })
    }

    fn missing(&self, online: &Online) -> Result<Missing, Error> {
        let mut missing = Missing::default();
        for file in self.pending.iter().flat_map(|pending| &pending.data) {
            if let Some(hash) = file.expected
                && online.store.contains(&hash)?
            {
                continue;
            }
            match file.size {
                Some(size) => missing.bytes = missing.bytes.saturating_add(size),
                None => missing.unknown += 1,
            }
        }
        Ok(missing)
    }

    fn data<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        view: &'a str,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(async move {
            if view != self.repository.id {
                return Err(Error::Config(format!("{view}: not the uv repository")));
            }
            let Some(pending) = self.pending.take() else {
                return Ok(());
            };
            match self.fetch_data(online, fetch, pending).await {
                Ok(selection) => self.notes.push(format!(
                    "{view}: {} uv releases, {} files selected",
                    selection.versions.len(),
                    selection.leaves.len()
                )),
                Err(error) if error.is_view() => self.failed.push(view_message(&error)),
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

/// The snapshot of the selection (protocol §3.3): each leaf at its
/// `github.com` path and below `releases.astral.sh/github/`, and each
/// release's installer at its short URLs, the newest's at the latest's.
fn plan_selection(online: &Online, repository: &UvRepository, view: &str) -> Result<Built, Error> {
    if view != repository.id {
        return Err(Error::Config(format!("{view}: not the uv repository")));
    }
    let Some(selection) = read_selection(online, repository)? else {
        return Ok(Built::Skip(format!(
            "{view}: nothing synced yet; run `agm sync`"
        )));
    };
    let mut files = BTreeMap::new();
    for leaf in &selection.leaves {
        if online.store.size(&leaf.sha256)? != Some(leaf.size) {
            return Err(Error::plan(
                view,
                format!("{} is missing or damaged; run `agm sync`", leaf.path),
            ));
        }
        let mut paths = vec![leaf.path.clone()];
        paths.extend(astral_alias(&leaf.path));
        if let Some(version) = selection.versions.iter().find(|version| {
            leaf.path
                == format!(
                    "github.com/{UV_REPO}/releases/download/{}/uv-installer.sh",
                    version.tag
                )
        }) {
            paths.extend(installer_paths(&version.tag, version.latest));
        }
        for path in paths {
            files.insert(
                path.clone(),
                SnapshotFile {
                    path,
                    hash: leaf.sha256,
                    size: leaf.size,
                },
            );
        }
    }
    Ok(Built::Go(Planned {
        files: files.into_values().collect(),
        upstream_point: selection.upstream_point.clone(),
        note: format!(
            " ({} uv releases, {} files)",
            selection.versions.len(),
            selection.leaves.len()
        ),
        kind: Kind::Uv,
        view: None,
        instead: None,
        recorded: None,
    }))
}
