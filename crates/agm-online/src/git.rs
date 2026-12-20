//! `agm sync` for a `git` repository (DESIGN §8.1, protocol §3.4, decision
//! 56): a group of git repos, each fetched with the system `git` into a
//! bare repository of the online directory, `git/<host>/<path>.git`.
//!
//! Only branches and tags are fetched. What the group selected is its
//! authoritative `selection/<repository>.json` (`git-selection/2`), which
//! names the `.agm-refs` blob of each repo. It is written once every repo
//! of the group is in, so a repo that fails leaves the previous one. The
//! refs of the bare repositories are scratch: they follow upstream, and may
//! be newer than any selection. Nothing here prunes objects, so what an
//! older selection names stays.
//!
//! `git` sees none of the host's configuration ([`command`]): what it
//! writes depends on upstream and on its version.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use agm_core::build::SnapshotFile;
use agm_core::cjson;
use agm_core::refs::Refs;
use agm_core::root::{Kind, View};
use agm_core::store::Hash;
use agm_src_git::lfs;
use agm_src_git::process::{self, Out};
use serde::{Deserialize, Serialize};

use crate::config::GitRepository;
use crate::dir::Online;
use crate::error::Error;
use crate::git_lfs::{self, SelectedLfs};
use crate::kind::{Local, Missing, UpstreamSync};
use crate::release::{Built, Planned};
use crate::sync::{Fetch, SyncReport};

/// The format tag of [`Selection`].
const FORMAT: &str = "git-selection/2";
/// The one before Git LFS (G8): not read, the next sync writes it again.
const OLD_FORMAT: &str = "git-selection/1";
/// The bytes of a selection document: half a million LFS objects.
const MAX_SELECTION_BYTES: u64 = 64 * 1024 * 1024;
/// The bytes of one repo's ref list: about a million refs, 8 times what
/// `rust-lang/rust` lists with its pull requests (`docs/refs/git.md` §2).
const MAX_REFS_BYTES: u64 = 64 * 1024 * 1024;
/// What `.agm-refs` carries (decision 56), as fetch refspecs: upstream may
/// rewrite any of them.
const REFSPECS: [&str; 2] = ["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"];

/// What a group selected, as the last complete sync left it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    /// Always [`FORMAT`].
    agm: String,
    /// The repository id.
    repository: String,
    /// The repos of the group, sorted by name.
    pub(crate) repos: Vec<SelectedRepo>,
}

/// One git repo of a [`Selection`].
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectedRepo {
    /// Its full name, e.g. `github.com/tokio-rs/tokio`.
    pub repo: String,
    /// The blob of its `.agm-refs` list.
    pub refs: Hash,
    /// The size of that list.
    #[serde(deserialize_with = "cjson::int53")]
    pub size: u64,
    /// Its Git LFS objects; `None` when they are not mirrored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lfs: Option<SelectedLfs>,
}

impl Selection {
    /// The ref list of each repo of the group.
    ///
    /// # Errors
    /// Returns an error when one is not in the store.
    pub(crate) fn refs(&self, online: &Online) -> Result<BTreeMap<String, Refs>, Error> {
        self.repos
            .iter()
            .map(|repo| Ok((repo.repo.clone(), read_refs(online, &repo.refs)?)))
            .collect()
    }
}

/// The format of a selection alone, whatever else is there.
#[derive(Deserialize)]
struct Tag {
    agm: String,
}

/// The selection of `repository`, `None` before its first complete sync.
///
/// # Errors
/// Returns an error when the file cannot be read or is not valid.
pub(crate) fn read_selection(
    online: &Online,
    repository: &str,
) -> Result<Option<Selection>, Error> {
    let path = online.selection_path(repository);
    let state = |message: &dyn std::fmt::Display| Error::state(path.display().to_string(), message);
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    let mut text = Vec::new();
    file.take(MAX_SELECTION_BYTES + 1)
        .read_to_end(&mut text)
        .map_err(|error| Error::io(format!("reading {}", path.display()), error))?;
    if text.len() as u64 > MAX_SELECTION_BYTES {
        return Err(state(&format!("more than {MAX_SELECTION_BYTES} bytes")));
    }
    if serde_json::from_slice::<Tag>(&text).is_ok_and(|tag| tag.agm == OLD_FORMAT) {
        return Ok(None);
    }
    let selection: Selection =
        cjson::from_reader(text.as_slice()).map_err(|error| state(&error))?;
    let sorted = selection
        .repos
        .windows(2)
        .all(|pair| pair[0].repo < pair[1].repo);
    if selection.agm != FORMAT || selection.repository != repository || !sorted {
        return Err(state(&"not this git repository's selection"));
    }
    Ok(Some(selection))
}

/// Replace the selection of its repository.
fn write_selection(online: &Online, selection: &Selection) -> Result<(), Error> {
    let path = online.selection_path(&selection.repository);
    let text = cjson::to_string(selection)
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    agm_core::fsio::write_atomic(&path, text.as_bytes())
        .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}

/// The bare repository of the git repo `repo`, shared by every group that
/// names it.
pub(crate) fn repo_dir(online: &Online, repo: &str) -> PathBuf {
    online.dir.join("git").join(format!("{repo}.git"))
}

/// A `git` command of [`process::command`], for https upstreams only.
pub(crate) fn command(online: &Online) -> Command {
    let mut command = process::command(&online.dir.join("git"));
    let settings = [
        // A redirect may not leave https.
        ("protocol.https.allow", "always"),
        // A transfer under 1 kB/s for a minute is dead.
        ("http.lowSpeedLimit", "1000"),
        ("http.lowSpeedTime", "60"),
    ];
    let extra = online.git_settings.iter();
    for (name, value) in settings
        .into_iter()
        .chain(extra.map(|(name, value)| (name.as_str(), value.as_str())))
    {
        command.arg("-c").arg(format!("{name}={value}"));
    }
    command
}

/// [`process::run`]: its outer error, this machine's, stops the sync.
///
/// # Errors
/// Returns [`Error::Io`] when git cannot be run at all, or says that this
/// machine's disk failed it.
pub(crate) fn run_with(
    command: Command,
    input: &[u8],
    out: Out,
) -> Result<Result<Vec<u8>, String>, Error> {
    process::run(command, input, out).map_err(failed)
}

/// An error of this machine while running git.
pub(crate) fn failed(error: std::io::Error) -> Error {
    Error::io("running git, which `git` repositories need", error)
}

/// [`run_with`] without input.
fn run(command: Command, limit: u64) -> Result<Result<Vec<u8>, String>, Error> {
    run_with(command, &[], Out::Read(limit))
}

/// The branches and tags of `<id>` and name pairs, and `head` when it names
/// one of them.
fn selected<'a>(
    pairs: impl Iterator<Item = (&'a str, &'a str)>,
    head: Option<&str>,
) -> Result<Refs, String> {
    let refs: Vec<(String, String)> = pairs
        .filter(|(_, name)| name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
        .filter(|(_, name)| !name.ends_with("^{}"))
        .map(|(id, name)| (id.to_string(), name.to_string()))
        .collect();
    if refs.is_empty() {
        return Err("no branch and no tag".to_string());
    }
    let head = head.filter(|head| refs.iter().any(|(_, name)| name == head));
    let head = head.map(str::to_string);
    Ok(Refs { refs, head })
}

/// The refs `git ls-remote --symref` lists: `<id>\t<name>` lines, with
/// `ref: <name>\tHEAD` before them when HEAD is symbolic.
fn advertised(output: &[u8]) -> Result<Refs, String> {
    let text = std::str::from_utf8(output).map_err(|_| "a ref is not UTF-8".to_string())?;
    let mut head = None;
    let mut pairs = Vec::new();
    for line in text.lines() {
        let (value, name) = line
            .split_once('\t')
            .ok_or_else(|| format!("not a ref: {line:?}"))?;
        match value.strip_prefix("ref: ") {
            Some(target) if name == "HEAD" => head = Some(target),
            Some(_) => {}
            None => pairs.push((value, name)),
        }
    }
    selected(pairs.into_iter(), head)
}

/// The branches and tags the bare repository `dir` has, with the HEAD
/// upstream advertised.
fn local_refs(online: &Online, dir: &Path, head: Option<&str>) -> Result<Refs, Error> {
    let mut command = command(online);
    command
        .arg("--git-dir")
        .arg(dir)
        .args(["for-each-ref", "--format=%(objectname) %(refname)"])
        .args(["refs/heads", "refs/tags"]);
    let damaged = |message: String| Error::state(dir.display().to_string(), message);
    let output = run(command, MAX_REFS_BYTES)?.map_err(damaged)?;
    let text = std::str::from_utf8(&output).map_err(|error| damaged(error.to_string()))?;
    let pairs = text.lines().filter_map(|line| line.split_once(' '));
    // An empty repository has no refs yet: not an error here.
    Ok(selected(pairs, head).unwrap_or(Refs {
        refs: Vec::new(),
        head: None,
    }))
}

/// The [`UpstreamSync`] of one `git` repository, its own upstream.
pub(crate) struct Adapter<'a> {
    repository: &'a GitRepository,
    /// Repos fetched, and found unchanged.
    fetched: u64,
    unchanged: u64,
    /// One message per repo that failed.
    failed: Vec<String>,
    notes: Vec<String>,
    /// What the metadata phase selected, when no repo failed: the LFS
    /// objects are still to come.
    pending: Option<Vec<SelectedRepo>>,
}

impl<'a> Adapter<'a> {
    /// The adapter of `repository`.
    pub(crate) fn new(repository: &'a GitRepository) -> Self {
        Self {
            repository,
            fetched: 0,
            unchanged: 0,
            failed: Vec::new(),
            notes: Vec::new(),
            pending: None,
        }
    }

    /// Bring the bare repository of `repo` to what upstream has, and put
    /// its ref list in the store. Its LFS objects are found, not fetched;
    /// `previous` is what the last sync selected.
    fn repo(
        &mut self,
        online: &Online,
        repo: &str,
        previous: Option<&SelectedRepo>,
    ) -> Result<SelectedRepo, Error> {
        let url = format!("https://{repo}.git");
        let dir = repo_dir(online, repo);
        let mut list = command(online);
        list.args(["ls-remote", "--symref", "--", &url]);
        let upstream = run(list, MAX_REFS_BYTES)?
            .and_then(|output| advertised(&output))
            .map_err(|message| Error::upstream(repo, message))?;
        let head = upstream.head.as_deref();
        // Refused here, a name the format cannot carry costs no download.
        let text = |refs: &Refs| {
            refs.to_text()
                .map_err(|error| Error::upstream(repo, format!("its refs: {error}")))
        };
        let wanted = text(&upstream)?;
        init(online, &dir, &upstream)?;
        let mut have = text(&local_refs(online, &dir, head)?)?;
        if have == wanted {
            self.unchanged += 1;
        } else {
            let mut fetch = command(online);
            fetch
                .arg("--git-dir")
                .arg(&dir)
                .args(["fetch", "--quiet", "--prune", "--no-tags", "--force"])
                .args(["--no-write-fetch-head", "--no-auto-maintenance"])
                .args(["--no-recurse-submodules", "--", &url])
                .args(REFSPECS);
            run(fetch, MAX_REFS_BYTES)?.map_err(|message| Error::upstream(repo, message))?;
            // Upstream may have moved since it listed its refs: what was
            // fetched is what counts.
            let fetched = local_refs(online, &dir, head)?;
            if fetched.refs.is_empty() {
                return Err(Error::upstream(repo, "its refs went away during the fetch"));
            }
            have = text(&fetched)?;
            self.fetched += 1;
        }
        let refs = online
            .store
            .insert(&Hash::of(have.as_bytes()), have.as_bytes())?;
        let previous = previous.filter(|previous| previous.refs == refs);
        let (lfs, note) = git_lfs::select(
            online,
            repo,
            &read_refs(online, &refs)?,
            &self.repository.lfs,
            previous.and_then(|previous| previous.lfs.as_ref()),
        )?;
        let id = &self.repository.id;
        self.notes.extend(note.map(|note| format!("{id}: {note}")));
        Ok(SelectedRepo {
            repo: repo.to_string(),
            refs,
            size: have.len() as u64,
            lfs,
        })
    }

    /// Fetch every repo of the group, and find its LFS objects.
    fn group(&mut self, online: &Online) -> Result<(), Error> {
        let repository = self.repository;
        let previous = read_selection(online, &repository.id)?;
        let previous = previous.map_or_else(Vec::new, |selection| selection.repos);
        let mut repos = Vec::new();
        for repo in &repository.repos {
            let before = previous.iter().find(|previous| previous.repo == *repo);
            match self.repo(online, repo, before) {
                Ok(selected) => repos.push(selected),
                Err(error) if error.is_view() => {
                    self.failed.push(format!("{}: {error}", repository.id));
                }
                Err(error) => return Err(error),
            }
        }
        if repos.len() == repository.repos.len() {
            self.pending = Some(repos);
        }
        Ok(())
    }

    /// Download the LFS objects of every repo, then replace the selection
    /// of the group when none failed.
    async fn objects(&mut self, online: &Online, fetch: &Fetch<'_>) -> Result<(), Error> {
        let Some(mut repos) = self.pending.take() else {
            return Ok(());
        };
        let repository = self.repository;
        for repo in &mut repos {
            let Some(lfs) = &mut repo.lfs else {
                continue;
            };
            match git_lfs::download(online, fetch, &repo.repo, lfs).await {
                Ok(fetched) => self.fetched += fetched,
                Err(error) if error.is_local() => return Err(error),
                Err(error) => self.failed.push(format!(
                    "{}: the LFS objects of {} (`lfs = \"none\"` leaves them out): {error}",
                    repository.id, repo.repo
                )),
            }
            let absent = lfs.objects.len() - lfs.carried().count();
            if absent > 0 {
                self.notes.push(format!(
                    "{}: {}: {absent} LFS objects left out, upstream does not have them",
                    repository.id, repo.repo
                ));
            }
        }
        if !self.failed.is_empty() {
            return Ok(());
        }
        let objects = || repos.iter().filter_map(|repo| repo.lfs.as_ref());
        let carried = || objects().flat_map(SelectedLfs::carried);
        let mut note = format!("{}: {} repos selected", repository.id, repos.len());
        if carried().next().is_some() {
            let bytes: u64 = carried().map(|object| object.size).sum();
            let _ = write!(note, ", {} LFS objects ({bytes} bytes)", carried().count());
        }
        self.notes.push(note);
        write_selection(
            online,
            &Selection {
                agm: FORMAT.to_string(),
                repository: repository.id.clone(),
                repos,
            },
        )
    }
}

/// Create the bare repository `dir` unless it is there, with the object
/// format of upstream's ids.
fn init(online: &Online, dir: &Path, upstream: &Refs) -> Result<(), Error> {
    let sha256 = upstream.refs.iter().any(|(id, _)| id.len() == 64);
    process::init(command(online), dir, sha256)
        .map_err(failed)?
        .map_err(|message| Error::state(dir.display().to_string(), message))
}

impl UpstreamSync for Adapter<'_> {
    /// The git objects, whose size git says only by sending them, and the
    /// list of LFS objects that they name. One repo at a time, blocking:
    /// the upstreams run one after the other, so no download waits for it.
    fn metadata<'a>(
        &'a mut self,
        online: &'a Online,
        _: &'a Fetch<'a>,
        _: jiff::Timestamp,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(std::future::ready(self.group(online)))
    }

    /// The LFS objects, but for those upstream did not have last time.
    fn missing(&self, online: &Online) -> Result<Missing, Error> {
        let mut sizes = BTreeMap::new();
        for repo in self.pending.iter().flatten() {
            for object in repo.lfs.iter().flat_map(SelectedLfs::carried) {
                if !online.store.contains(&object.oid)? {
                    sizes.insert(object.oid, object.size);
                }
            }
        }
        let bytes = sizes
            .values()
            .fold(0, |sum: u64, size| sum.saturating_add(*size));
        Ok(Missing { bytes, unknown: 0 })
    }

    /// The LFS objects.
    fn data<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        _: &'a str,
    ) -> Local<'a, Result<(), Error>> {
        Box::pin(self.objects(online, fetch))
    }

    fn finish(self: Box<Self>, report: &mut SyncReport) {
        report.fetched += self.fetched;
        report.unchanged += self.unchanged;
        report.notes.extend(self.notes);
        report.failed.extend(self.failed);
    }

    fn plan(&self, online: &Online, _: &str) -> Result<Built, Error> {
        plan(online, &self.repository.id)
    }
}

/// Plan a `git` repository from its selection: one `.agm-refs` per repo
/// (protocol §3.4).
fn plan(online: &Online, id: &str) -> Result<Built, Error> {
    let Some(selection) = read_selection(online, id)? else {
        return Ok(Built::Skip(format!(
            "{id}: nothing synced yet; run `agm sync`"
        )));
    };
    let mut files = Vec::new();
    for repo in &selection.repos {
        if online.store.size(&repo.refs)? != Some(repo.size) {
            return Err(Error::plan(
                id,
                format!(
                    "the refs of {} are not in the store; run `agm sync`",
                    repo.repo
                ),
            ));
        }
        files.push(SnapshotFile {
            path: refs_path(&repo.repo),
            hash: repo.refs,
            size: repo.size,
        });
        for object in repo.lfs.iter().flat_map(SelectedLfs::carried) {
            if online.store.size(&object.oid)? != Some(object.size) {
                return Err(Error::plan(
                    id,
                    format!(
                        "the LFS object {} of {} is not in the store; run `agm sync`",
                        object.oid, repo.repo
                    ),
                ));
            }
            let server = repo.lfs.as_ref().map(|lfs| lfs.server(&repo.repo));
            files.push(SnapshotFile {
                path: lfs::object_path(&server.unwrap_or_default(), &object.oid),
                hash: object.oid,
                size: object.size,
            });
        }
    }
    // Two repos, a fork and its origin, may share a server.
    files.sort_by(|left, right| left.path.cmp(&right.path));
    files.dedup_by(|left, right| left.path == right.path);
    let text = cjson::to_string(&selection.repos).map_err(|error| Error::plan(id, error))?;
    Ok(Built::Go(Planned {
        files,
        upstream_point: format!("git {}", Hash::of(text.as_bytes())),
        note: format!(" ({} repos)", selection.repos.len()),
        kind: Kind::Git,
        view: Some(View {
            upstream: id.to_string(),
            suites: Vec::new(),
            repositories: selection.repos.into_iter().map(|repo| repo.repo).collect(),
        }),
        instead: None,
        recorded: None,
    }))
}

/// The served path of the ref list of `repo`.
fn refs_path(repo: &str) -> String {
    format!("{repo}{REFS_SUFFIX}")
}

/// What follows a repo's name in the path of its ref list (protocol §3.4).
const REFS_SUFFIX: &str = ".git/.agm-refs";

/// The ref lists of the git snapshot `root`, by repo.
///
/// # Errors
/// Returns an error when the snapshot or a ref list cannot be read.
pub(crate) fn snapshot_refs(online: &Online, root: Hash) -> Result<BTreeMap<String, Refs>, Error> {
    let damaged = |message: String| Error::state(format!("the git snapshot {root}"), message);
    let leaves =
        agm_export::leaves(&online.store, root).map_err(|error| damaged(error.to_string()))?;
    let mut refs = BTreeMap::new();
    for (path, hash, _) in leaves {
        if let Some(repo) = path.strip_suffix(REFS_SUFFIX) {
            refs.insert(repo.to_string(), read_refs(online, &hash)?);
        }
    }
    Ok(refs)
}

/// The ref list in the blob `hash`.
fn read_refs(online: &Online, hash: &Hash) -> Result<Refs, Error> {
    let damaged =
        |message: &dyn std::fmt::Display| Error::state(format!("the refs {hash}"), message);
    let bytes = online
        .store
        .get(hash)?
        .ok_or_else(|| damaged(&"not in the store"))?;
    let text = std::str::from_utf8(&bytes).map_err(|error| damaged(&error))?;
    Refs::from_text(text).map_err(|error| damaged(&error))
}

/// The blobs the selections of the configured `git` repositories name.
///
/// # Errors
/// Returns an error when a selection cannot be read.
pub(crate) fn selected_blobs(online: &Online) -> Result<BTreeSet<Hash>, Error> {
    let mut blobs = BTreeSet::new();
    for repository in online.config.repositories.values() {
        if let Some(git) = repository.git()
            && let Some(selection) = read_selection(online, &git.id)?
        {
            for repo in &selection.repos {
                blobs.insert(repo.refs);
                let objects = repo.lfs.iter().flat_map(SelectedLfs::carried);
                blobs.extend(objects.map(|object| object.oid));
            }
        }
    }
    Ok(blobs)
}

#[cfg(test)]
pub(crate) mod tests {
    use agm_testutil::TestDir;

    use super::*;
    use crate::Config;
    use crate::config::LfsPolicies;
    use crate::gc::gc;
    use crate::git_lfs::LfsPolicy;
    use crate::sync::sync_within;

    /// No test here fetches through agm's own client.
    struct NoFetch;
    impl agm_src_http::Fetcher for NoFetch {
        #[allow(clippy::unused_async_trait_impl, reason = "it never gets to answer")]
        async fn get(
            &self,
            spec: &agm_src_http::FetchSpec,
        ) -> Result<(agm_src_http::Headers, agm_src_http::BoxBody<'_>), agm_src_http::FetchError>
        {
            panic!("fetched {}", spec.url)
        }
    }

    /// Upstream repositories in a directory, which git reaches for
    /// `https://`, and an online directory that mirrors two of them.
    pub(crate) struct Setup {
        pub(crate) dir: TestDir,
        pub(crate) online: Online,
    }

    pub(crate) const ONE: &str = "example.org/team/one";
    pub(crate) const TWO: &str = "example.org/team/two";

    impl Setup {
        pub(crate) fn new(tag: &str) -> Self {
            let dir = TestDir::new(&format!("online-git-{tag}"));
            let root = dir.join("online");
            fs::create_dir_all(&root).unwrap();
            fs::write(
                root.join(crate::config::CONFIG_FILE),
                format!("[repository.g]\nkind = \"git\"\nrepos = [\"{TWO}\", \"{ONE}\"]\n"),
            )
            .unwrap();
            let mut online = Online::open(&root).unwrap();
            let up = dir.join("up");
            online.git_settings = vec![
                (
                    format!("url.file://{}/.insteadOf", up.display()),
                    "https://".to_string(),
                ),
                ("protocol.file.allow".to_string(), "always".to_string()),
            ];
            let setup = Self { dir, online };
            for repo in [ONE, TWO] {
                let at = setup.upstream(repo);
                fs::create_dir_all(&at).unwrap();
                setup.git(repo, &["init", "-q", "--bare", "--initial-branch=main"]);
                setup.commit(repo, "refs/heads/main", "first");
            }
            setup
        }

        pub(crate) fn upstream(&self, repo: &str) -> PathBuf {
            self.dir.join("up").join(format!("{repo}.git"))
        }

        /// Run git in the upstream `repo`, with fixed names and dates.
        pub(crate) fn git(&self, repo: &str, args: &[&str]) -> String {
            let mut command = command(&self.online);
            for who in ["AUTHOR", "COMMITTER"] {
                command
                    .env(format!("GIT_{who}_NAME"), "t")
                    .env(format!("GIT_{who}_EMAIL"), "t@example.org")
                    .env(format!("GIT_{who}_DATE"), "2026-12-01T00:00:00Z");
            }
            command.arg("-C").arg(self.upstream(repo)).args(args);
            let output = run(command, 1 << 20).unwrap().unwrap();
            String::from_utf8(output).unwrap().trim().to_string()
        }

        /// Point `name` at a new commit on `parents` whose one file holds
        /// `text`.
        pub(crate) fn write(&self, repo: &str, name: &str, text: &str, parents: &[&str]) -> String {
            let file = self.dir.join("blob");
            fs::write(&file, text).unwrap();
            let blob = self.git(repo, &["hash-object", "-w", &file.display().to_string()]);
            let mut tree = command(&self.online);
            tree.arg("-C").arg(self.upstream(repo)).arg("mktree");
            let line = format!("100644 blob {blob}\tfile\n");
            let tree = run_with(tree, line.as_bytes(), Out::Read(1 << 10))
                .unwrap()
                .unwrap();
            let tree = String::from_utf8(tree).unwrap();
            let mut args = vec!["commit-tree", tree.trim(), "-m", "write"];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            let id = self.git(repo, &args);
            self.git(repo, &["update-ref", name, &id]);
            id
        }

        /// Point `name` at a new commit without parent.
        pub(crate) fn commit(&self, repo: &str, name: &str, message: &str) -> String {
            let tree = self.git(repo, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
            let id = self.git(repo, &["commit-tree", &tree, "-m", message]);
            self.git(repo, &["update-ref", name, &id]);
            id
        }

        pub(crate) fn sync(&self) -> Result<SyncReport, Error> {
            let engine = agm_fetch::Engine::new(&NoFetch).unwrap();
            let now = "2026-12-19T00:00:00Z".parse().unwrap();
            sync_within(&self.online, now, &engine, |_| Ok(u64::MAX))
        }

        /// The `.agm-refs` text the selection names for `repo`.
        fn refs(&self, repo: &str) -> String {
            let selection = read_selection(&self.online, "g").unwrap().unwrap();
            let selected = selection.repos.iter().find(|s| s.repo == repo).unwrap();
            let bytes = self.online.store.get(&selected.refs).unwrap().unwrap();
            assert_eq!(bytes.len() as u64, selected.size);
            String::from_utf8(bytes).unwrap()
        }

        /// Whether the bare repository of `repo` has `id`.
        pub(crate) fn has(&self, repo: &str, id: &str) -> bool {
            let mut cat = command(&self.online);
            cat.arg("--git-dir")
                .arg(repo_dir(&self.online, repo))
                .args(["cat-file", "-e", id]);
            run(cat, 1).unwrap().is_ok()
        }
    }

    #[test]
    fn a_group_syncs_its_branches_and_tags_only() {
        let setup = Setup::new("group");
        let main = setup.git(ONE, &["rev-parse", "refs/heads/main"]);
        let pull = setup.commit(ONE, "refs/pull/1/head", "not reviewed");
        setup.git(ONE, &["tag", "-a", "-m", "v1", "v1", "main"]);
        let tag = setup.git(ONE, &["rev-parse", "refs/tags/v1"]);
        let report = setup.sync().unwrap();
        assert_eq!((report.fetched, report.unchanged), (2, 0));
        assert_eq!(report.failed, Vec::<String>::new());
        assert_eq!(report.notes, ["g: 2 repos selected"]);
        assert_eq!(
            setup.refs(ONE),
            format!("{main} refs/heads/main\n{tag} refs/tags/v1\n@HEAD refs/heads/main\n")
        );
        assert!(setup.has(ONE, &main) && !setup.has(ONE, &pull));
        // The same upstream again: nothing is fetched, the same selection.
        let path = setup.online.selection_path("g");
        let first = fs::read(&path).unwrap();
        let report = setup.sync().unwrap();
        assert_eq!((report.fetched, report.unchanged), (0, 2));
        assert_eq!(fs::read(&path).unwrap(), first);
        let selection = read_selection(&setup.online, "g").unwrap().unwrap();
        let hashes: Vec<String> = selection.repos.iter().map(|r| r.refs.to_hex()).collect();
        let sizes: Vec<u64> = selection.repos.iter().map(|r| r.size).collect();
        let lfs = r#""lfs":{"policy":"tips","objects":[]}"#;
        assert_eq!(
            String::from_utf8(first).unwrap().trim_end(),
            format!(
                "{{\"agm\":\"git-selection/2\",\"repository\":\"g\",\"repos\":[\
                 {{\"repo\":\"{ONE}\",\"refs\":\"{}\",\"size\":{},{lfs}}},\
                 {{\"repo\":\"{TWO}\",\"refs\":\"{}\",\"size\":{},{lfs}}}]}}",
                hashes[0], sizes[0], hashes[1], sizes[1]
            )
        );
        // The collector keeps the ref lists.
        gc(&setup.online, "2026-12-20T00:00:00Z".parse().unwrap()).unwrap();
        assert!(setup.refs(ONE).contains("refs/tags/v1"));
    }

    #[test]
    fn rewritten_deleted_and_renamed_refs_follow_upstream() {
        let setup = Setup::new("moves");
        let old = setup.git(ONE, &["rev-parse", "refs/heads/main"]);
        setup.commit(ONE, "refs/heads/topic", "a branch");
        setup.sync().unwrap();
        // A force-push, and a branch replaced by one below its name.
        let new = setup.commit(ONE, "refs/heads/main", "rewritten");
        setup.git(ONE, &["update-ref", "-d", "refs/heads/topic"]);
        let below = setup.commit(ONE, "refs/heads/topic/two", "below");
        let report = setup.sync().unwrap();
        assert_eq!(report.failed, Vec::<String>::new());
        assert_eq!((report.fetched, report.unchanged), (1, 1));
        assert_eq!(
            setup.refs(ONE),
            format!("{new} refs/heads/main\n{below} refs/heads/topic/two\n@HEAD refs/heads/main\n")
        );
        assert!(setup.has(ONE, &old), "what an older snapshot names stays");
        // HEAD alone may change, or name a branch that is not there.
        setup.git(ONE, &["symbolic-ref", "HEAD", "refs/heads/gone"]);
        setup.sync().unwrap();
        assert!(!setup.refs(ONE).contains("@HEAD"));
    }

    #[test]
    fn a_failing_repo_keeps_the_selection_of_the_group() {
        let setup = Setup::new("failing");
        setup.sync().unwrap();
        let path = setup.online.selection_path("g");
        let before = fs::read(&path).unwrap();
        let moved = setup.commit(ONE, "refs/heads/main", "moved");
        let away = setup.dir.join("away");
        fs::rename(setup.upstream(TWO), &away).unwrap();
        let report = setup.sync().unwrap();
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert!(report.failed[0].starts_with("g: example.org/team/two: "));
        assert_eq!(fs::read(&path).unwrap(), before);
        // An upstream that lost every branch is a failure too.
        fs::create_dir_all(setup.upstream(TWO)).unwrap();
        setup.git(TWO, &["init", "-q", "--bare"]);
        let report = setup.sync().unwrap();
        assert!(
            report.failed[0].contains("no branch and no tag"),
            "{:?}",
            report.failed
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        // Once it is back, the group moves.
        fs::remove_dir_all(setup.upstream(TWO)).unwrap();
        fs::rename(&away, setup.upstream(TWO)).unwrap();
        assert_eq!(setup.sync().unwrap().failed, Vec::<String>::new());
        assert!(setup.refs(ONE).contains(&moved));
    }

    #[test]
    fn a_local_failure_stops_the_sync() {
        let setup = Setup::new("local");
        // A file where the bare repositories go.
        fs::remove_dir(setup.online.dir.join("git")).unwrap();
        fs::write(setup.online.dir.join("git"), b"in the way").unwrap();
        let error = setup.sync().unwrap_err();
        assert!(error.is_local(), "{error}");
        assert!(read_selection(&setup.online, "g").unwrap().is_none());
        // A git that cannot be run.
        let error = run(Command::new("/nonexistent/git"), 1).unwrap_err();
        assert!(error.is_local() && error.to_string().contains("running git"));
        // The disk's errors, and not a server that quotes one.
    }

    #[test]
    fn a_sha256_repository_syncs() {
        let setup = Setup::new("sha256");
        fs::remove_dir_all(setup.upstream(ONE)).unwrap();
        fs::create_dir_all(setup.upstream(ONE)).unwrap();
        setup.git(
            ONE,
            &[
                "init",
                "-q",
                "--bare",
                "--object-format=sha256",
                "--initial-branch=main",
            ],
        );
        let id = setup.commit(ONE, "refs/heads/main", "first");
        assert_eq!(id.len(), 64);
        assert_eq!(setup.sync().unwrap().failed, Vec::<String>::new());
        assert!(setup.refs(ONE).starts_with(&id));
    }

    #[test]
    fn git_output_is_bounded_and_quoted_safely() {
        let setup = Setup::new("bounded");
        let mut help = command(&setup.online);
        help.args(["help", "-a"]);
        assert_eq!(
            run(help, 10).unwrap().unwrap_err(),
            "more than 10 bytes of output"
        );
        assert!(advertised(b"no tab here").is_err());
        assert!(advertised(b"\xff\tHEAD\n").is_err());
    }

    #[test]
    fn damaged_selections_are_refused() {
        let setup = Setup::new("selection");
        let path = setup.online.selection_path("g");
        let zero = "0".repeat(64);
        let entry = |repo: &str| format!("{{\"repo\":\"{repo}\",\"refs\":\"{zero}\",\"size\":1}}");
        let document = |name: &str, repos: &str| {
            format!("{{\"agm\":\"git-selection/2\",\"repository\":\"{name}\",\"repos\":[{repos}]}}")
        };
        let sorted = format!("{},{}", entry("a/b"), entry("a/c"));
        fs::write(&path, document("g", &sorted)).unwrap();
        assert!(read_selection(&setup.online, "g").unwrap().is_some());
        // The format before Git LFS counts as no sync yet.
        let old = document("g", &sorted).replace("selection/2", "selection/1");
        fs::write(&path, old).unwrap();
        assert_eq!(read_selection(&setup.online, "g").unwrap(), None);
        for bad in [
            document("h", &sorted),
            document("g", &format!("{},{}", entry("a/c"), entry("a/b"))),
            document("g", &sorted).replace("selection/2", "selection/3"),
            document("g", &sorted).replace("\"size\":1}]", "\"size\":1,\"x\":1}]"),
            " ".repeat(64 * 1024 * 1024 + 1),
        ] {
            fs::write(&path, bad).unwrap();
            assert!(read_selection(&setup.online, "g").unwrap_err().is_local());
        }
        // The collector removes nothing then.
        assert!(gc(&setup.online, "2026-12-20T00:00:00Z".parse().unwrap()).is_err());
    }

    #[test]
    fn the_configuration_is_strict() {
        use LfsPolicy::{All, None, Tags, Tips};
        let config = |repos: &str| {
            Config::parse(&format!(
                "[repository.g]\nkind = \"git\"\nrepos = [{repos}]\n"
            ))
        };
        let good =
            config("\"gitlab.com/a/b/c\", \"github.com/rust-lang/.github\", \"git.sr.ht/~u/r\"")
                .unwrap();
        assert_eq!(
            good.repositories["g"].git().unwrap().repos,
            [
                "git.sr.ht/~u/r",
                "github.com/rust-lang/.github",
                "gitlab.com/a/b/c"
            ]
        );
        assert!(good.show().contains("repository g (git), 3 repos"));
        for bad in [
            "",
            "\"https://github.com/o/r\"",
            "\"github.com/o/r.git\"",
            "\"github.com/o.git/r\"",
            "\"github.com\"",
            "\"github.com/\"",
            "\"GitHub.com/o/r\"",
            "\"../o/r\"",
            "\"github.com/../r\"",
            "\"github.com/o//r\"",
            "\"github.com/o/.agm-x\"",
            "\"github.com/o/r x\"",
            "\"github.com/o/r?x\"",
            "\"github.com/o/r\", \"github.com/O/R\"",
        ] {
            assert!(config(bad).is_err(), "{bad}");
        }
        let lfs = |value: &str| {
            Config::parse(&format!(
                "[repository.g]\nkind = \"git\"\nrepos = [\"a.org/b\", \"a.org/c\"]\n{value}\n"
            ))
            .map(|config| {
                let policies = &config.repositories["g"].git().unwrap().lfs;
                [policies.of("a.org/b"), policies.of("a.org/c")]
            })
        };
        assert_eq!(lfs("").unwrap(), [Tips, Tips]);
        assert_eq!(lfs("lfs = \"tags\"").unwrap(), [Tags, Tags]);
        let table = "lfs = { default = \"none\", \"a.org/c\" = \"all\" }";
        assert_eq!(lfs(table).unwrap(), [None, All]);
        assert_eq!(lfs("lfs = { \"a.org/c\" = \"all\" }").unwrap(), [Tips, All]);
        for bad in [
            "\"every\"",
            "true",
            "{ \"a.org/d\" = \"all\" }",
            "{ default = 1 }",
        ] {
            assert!(lfs(&format!("lfs = {bad}")).is_err(), "{bad}");
        }
        assert!(lfs("lfs_servers = [\"lfs.example.org\"]").is_ok());
        for bad in [
            "[\"https://lfs.example.org\"]",
            "[\"lfs.example.org/o\"]",
            "[\"localhost\"]",
            "[\"a.org\", \"a.org\"]",
        ] {
            assert!(lfs(&format!("lfs_servers = {bad}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_policy_says_which_pointers_count() {
        let setup = Setup::new("lfs");
        let file = |text: &str| {
            let oid = Hash::of(text.as_bytes());
            let pointer = format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
                text.len()
            );
            (oid, pointer)
        };
        let main = "refs/heads/main";
        let (old, pointer) = file("old");
        let first = setup.write(ONE, main, &pointer, &[]);
        let (tagged, pointer) = file("tagged");
        let second = setup.write(ONE, main, &pointer, &[&first]);
        setup.git(ONE, &["tag", "-a", "-m", "v1", "v1", &second]);
        let (now, pointer) = file("now");
        setup.write(ONE, main, &pointer, &[&second]);
        // Other small files are none.
        setup.write(ONE, "refs/heads/text", &"prose\n".repeat(30), &[]);
        let mut adapter = Adapter::new(setup.online.config.repositories["g"].git().unwrap());
        let refs = adapter.repo(&setup.online, ONE, None).unwrap().refs;
        let refs = read_refs(&setup.online, &refs).unwrap();
        let select = |policy, previous: Option<&SelectedLfs>| {
            let policies = LfsPolicies {
                default: policy,
                ..LfsPolicies::default()
            };
            git_lfs::select(&setup.online, ONE, &refs, &policies, previous).unwrap()
        };
        let sorted = |mut oids: Vec<Hash>| {
            oids.sort();
            Some(oids)
        };
        for (policy, expected) in [
            (LfsPolicy::None, None),
            (LfsPolicy::Tips, sorted(vec![now])),
            (LfsPolicy::Tags, sorted(vec![now, tagged])),
            (LfsPolicy::All, sorted(vec![now, tagged, old])),
        ] {
            let (selected, note) = select(policy, None);
            assert_eq!(note, None);
            let oids = selected.map(|s| s.objects.iter().map(|o| o.oid).collect::<Vec<_>>());
            assert_eq!(oids, expected, "{policy:?}");
        }
        // The last selection stands while nothing moved, for its policy.
        let last = SelectedLfs {
            policy: LfsPolicy::Tips,
            server: None,
            objects: Vec::new(),
        };
        assert_eq!(select(LfsPolicy::Tips, Some(&last)).0, Some(last.clone()));
        assert_ne!(select(LfsPolicy::All, Some(&last)).0, Some(last));
    }

    #[test]
    fn a_repo_with_another_lfs_server_is_left_out_and_said() {
        let setup = Setup::new("lfsconfig");
        // A commit of `.lfsconfig` on main.
        let config = |text: &str| {
            let file = setup.dir.join("config");
            fs::write(&file, text).unwrap();
            let file = file.display().to_string();
            let blob = setup.git(ONE, &["hash-object", "-w", &file]);
            let mut tree = command(&setup.online);
            tree.arg("-C").arg(setup.upstream(ONE)).arg("mktree");
            let line = format!("100644 blob {blob}\t.lfsconfig\n");
            let tree = run_with(tree, line.as_bytes(), Out::Read(1 << 10))
                .unwrap()
                .unwrap();
            let tree = String::from_utf8(tree).unwrap();
            let id = setup.git(ONE, &["commit-tree", tree.trim(), "-m", "c"]);
            setup.git(ONE, &["update-ref", "refs/heads/main", &id]);
            setup.sync().unwrap()
        };
        let report = config("[lfs]\n\turl = https://lfs.example.net/x?token=secret\n");
        assert_eq!(
            report.notes,
            [
                "g: example.org/team/one: its LFS objects are not mirrored: its .lfsconfig \
                 names https://lfs.example.net/x, and a site serves only plain https:// URLs \
                 without a port",
                "g: 2 repos selected"
            ]
        );
        let report = config("[lfs]\n\turl = https://lfs.example.net/x\n");
        assert_eq!(
            report.notes[0],
            "g: example.org/team/one: its LFS objects are not mirrored: its .lfsconfig names \
             another server, https://lfs.example.net/x; add \"lfs.example.net\" to \
             `lfs_servers` to take them there"
        );
        // One on the repo's own host needs no leave.
        let fork = "[lfs]\n\turl = https://example.org/team/two.git/info/lfs\n";
        assert_eq!(config(fork).notes, ["g: 2 repos selected"]);
        let selection = read_selection(&setup.online, "g").unwrap().unwrap();
        let server = selection.repos[0].lfs.as_ref().unwrap().server.clone();
        assert_eq!(server.unwrap(), "example.org/team/two.git/info/lfs");
        let own = format!("[lfs]\n\turl = https://{ONE}.git/info/lfs\n\tlocksverify = false\n");
        assert_eq!(config(&own).notes, ["g: 2 repos selected"]);
        assert_eq!(config("[lfs\n").notes, ["g: 2 repos selected"]);
    }
}
