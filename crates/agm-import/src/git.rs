//! The bare repositories of a site's `git` snapshots (protocol §3.4, §6.3,
//! §7.3, §7.4).
//!
//! `git/<host>/<path>.git` holds a git repo's objects. Its branches and tags
//! are those of the live root, and `refs/agm/kept/<root>/` holds those of
//! every kept root, the live one included, so that git never prunes what a
//! rollback or a later bundle needs.
//!
//! The state documents are the authority: the refs follow from them
//! ([`ImportStore::settle`]). A transition brings its objects and kept refs
//! in before its state is saved, so a run cut short leaves a repository that
//! the next import or collection settles again.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::PathBuf;
use std::process::Command;

use agm_core::refs::Refs;
use agm_core::root::{Kind, Root};
use agm_core::store::Hash;
use agm_core::tree::{EntryKind, Node};
use agm_core::volume::{File, FileKind, Transition};
use agm_src_git::bundle_header;
use agm_src_git::process::{self, MAX_LIST_BYTES, Out};

use crate::error::Error;
use crate::import::{ImportStore, STATE_DIR};
use crate::state::{self, Document};

/// The directory of the bare repositories below the site root.
pub const GIT_DIR: &str = "git";

/// The refs of the kept roots: this, the root id, `/` and the refname.
const KEPT_PREFIX: &str = "refs/agm/kept/";

/// What follows a repo's name in the path of its ref list (protocol §3.4).
const REFS_SUFFIX: &str = ".git/.agm-refs";

/// One file of a repository that a plain web server serves to git clients
/// ("dumb" HTTP).
#[derive(Debug)]
pub enum StaticFile {
    /// Made from the snapshot.
    Bytes(Vec<u8>),
    /// A pack or its index, in the bare repository.
    Path(PathBuf),
}

/// The ref lists of one git snapshot, by repo.
type Snapshot = BTreeMap<String, Refs>;

/// What one bare repository must have.
#[derive(Default)]
struct Wanted {
    /// Every ref, by name.
    refs: BTreeMap<String, String>,
    /// The branch its HEAD names.
    head: Option<String>,
}

impl ImportStore {
    /// The directory of the bare repository of `repo`, `<host>/<path>`.
    #[must_use]
    pub fn git_repository(&self, repo: &str) -> PathBuf {
        self.root.join(GIT_DIR).join(format!("{repo}.git"))
    }

    /// A git command in the bare repository of `repo`.
    fn git(&self, repo: &str) -> Command {
        let mut git = process::command(&self.root.join(GIT_DIR));
        git.arg("--git-dir").arg(self.git_repository(repo));
        git
    }

    /// Run `git`, which fails only for a damaged repository.
    fn must(&self, repo: &str, git: Command, input: impl Read + Send) -> Result<String, Error> {
        let output = process::run(git, input, Out::Read(MAX_LIST_BYTES))
            .map_err(running)?
            .map_err(|message| self.damaged(repo, &message))?;
        String::from_utf8(output).map_err(|error| self.damaged(repo, &error.to_string()))
    }

    fn damaged(&self, repo: &str, message: &str) -> Error {
        Error::Git(format!(
            "{}: {message}",
            self.git_repository(repo).display()
        ))
    }

    /// The ref lists of the snapshot `root`, or `None` when it is not in
    /// the store or not a git one.
    fn snapshot_refs(&self, root: &Hash) -> Result<Option<Snapshot>, Error> {
        let invalid = |message: String| Error::Git(format!("the git snapshot {root}: {message}"));
        let Some(bytes) = self.store().get(root)? else {
            return Ok(None);
        };
        let document = std::str::from_utf8(&bytes)
            .map_err(|error| invalid(error.to_string()))
            .and_then(|text| Root::from_cjson(text).map_err(|error| invalid(error.to_string())))?;
        if document.kind != Kind::Git {
            return Ok(None);
        }
        let read = |hash: &Hash| {
            self.store()
                .get(hash)?
                .ok_or_else(|| invalid(format!("{hash} is not in the store")))
        };
        let mut found = Snapshot::new();
        let mut stack = vec![(document.tree, String::new())];
        while let Some((hash, prefix)) = stack.pop() {
            let node = Node::decode(&read(&hash)?).map_err(|error| invalid(error.to_string()))?;
            let entries = match node {
                Node::Directory(entries) => entries,
                Node::Bucket { children, .. } => {
                    stack.extend(children.iter().map(|child| (child.hash, prefix.clone())));
                    continue;
                }
            };
            for entry in entries {
                let path = format!("{prefix}{}", entry.name);
                if entry.kind == EntryKind::Tree {
                    stack.push((entry.hash, format!("{path}/")));
                } else if let Some(repo) = path.strip_suffix(REFS_SUFFIX) {
                    // The name becomes a directory.
                    if !agm_core::refs::is_repo(repo) {
                        return Err(invalid(format!("{repo:?} is not a repo")));
                    }
                    let text = String::from_utf8(read(&entry.hash)?)
                        .map_err(|error| invalid(error.to_string()))?;
                    let refs =
                        Refs::from_text(&text).map_err(|error| invalid(error.to_string()))?;
                    let served = |name: &str| {
                        name.starts_with("refs/heads/") || name.starts_with("refs/tags/")
                    };
                    if !refs.refs.iter().all(|(_, name)| served(name)) {
                        return Err(invalid(format!("{repo} has refs agm does not mirror")));
                    }
                    found.insert(repo.to_string(), refs);
                }
            }
        }
        Ok(Some(found))
    }

    /// Bring the git objects of `transition` into the bare repositories
    /// (protocol §6.3 step 1), for a site whose state is `document`, and
    /// check that every object of its kept roots is there. Nothing but
    /// unreferenced objects is written: what fails here changes nothing.
    /// `false` when the result is not a git snapshot.
    ///
    /// # Errors
    /// Returns [`Error::BundleMissing`] when a bundle did not arrive and
    /// something is missing without it, [`Error::MissingPrerequisites`] for
    /// a repository that lacks what the site's state says it has, and
    /// [`Error::Git`] when git fails.
    pub(crate) fn receive_git(
        &self,
        document: &Document,
        transition: &Transition,
    ) -> Result<bool, Error> {
        let is_git = self
            .read_root(&transition.result.root)?
            .is_some_and(|root| root.kind == Kind::Git);
        if !is_git {
            return Ok(false);
        }
        let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for root in &transition.keep {
            for (repo, refs) in self.snapshot_refs(root)?.unwrap_or_default() {
                let ids = refs.refs.into_iter().map(|(id, _)| id);
                wanted.entry(repo).or_default().extend(ids);
            }
        }
        let mut lost: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for file in &transition.files {
            if file.kind != FileKind::Git {
                continue;
            }
            let repo = file.repo.as_deref().unwrap_or_default();
            let Some(ids) = wanted.get(repo) else {
                return Err(Error::InvalidTransition(format!(
                    "{}: no kept root has the repo {repo:?}",
                    file.path
                )));
            };
            if !self.receive_bundle(repo, ids, file)? {
                lost.entry(repo).or_default().push(file.path.clone());
            }
        }
        // What the kept roots reach was checked when they came in.
        let mut known: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for root in &document.keep {
            for (repo, refs) in self.snapshot_refs(root)?.unwrap_or_default() {
                let ids = refs.refs.into_iter().map(|(id, _)| id);
                known.entry(repo).or_default().extend(ids);
            }
        }
        for (repo, ids) in &wanted {
            let known = known.remove(repo).unwrap_or_default();
            let check = |known| process::connected(&|| self.git(repo), ids, known).map_err(running);
            let mut connected = if ids.is_empty() || self.git_repository(repo).is_dir() {
                check(&known)?
            } else {
                Err("no object of it is here".to_string())
            };
            if connected.is_err() && !known.is_empty() && self.git_repository(repo).is_dir() {
                // A seed repairs a repository that lost what it knew.
                connected = check(&BTreeSet::new())?;
            }
            if let Err(message) = connected {
                return Err(match lost.remove(repo.as_str()) {
                    Some(paths) => Error::BundleMissing {
                        repo: repo.clone(),
                        paths,
                    },
                    None => self.damaged(repo, &format!("incomplete-snapshot: {message}")),
                });
            }
        }
        Ok(true)
    }

    /// Bring in the bundle `file` of `repo`, or return `false` when it is
    /// not staged.
    ///
    /// Its header must be the one that the signed manifest implies
    /// (protocol §5.3), so `git` is given the pack alone, as a stream, and
    /// no ref of the bundle is used.
    fn receive_bundle(
        &self,
        repo: &str,
        ids: &BTreeSet<String>,
        file: &File,
    ) -> Result<bool, Error> {
        let Some(mut bundle) = self.open_staged(&file.sha256)? else {
            return Ok(false);
        };
        let header = bundle_header(&file.prerequisites, &file.tips);
        let mut actual = Vec::new();
        (&mut bundle)
            .take(header.len() as u64)
            .read_to_end(&mut actual)?;
        if actual != header.as_bytes() {
            return Err(Error::InvalidTransition(format!(
                "{}: its header is not the one of its prerequisites and tips",
                file.path
            )));
        }
        let dir = self.git_repository(repo);
        let sha256 = ids.iter().any(|id| id.len() == 64);
        process::init(process::command(&self.root.join(GIT_DIR)), &dir, sha256)
            .map_err(running)?
            .map_err(|message| self.damaged(repo, &message))?;
        let mut check = self.git(repo);
        check.args(["cat-file", "--batch-check=%(objecttype)"]);
        let mut input = file.prerequisites.join("\n");
        input.push('\n');
        if !file.prerequisites.is_empty()
            && self
                .must(repo, check, input.as_bytes())?
                .lines()
                .any(|kind| kind != "commit")
        {
            return Err(Error::MissingPrerequisites(dir.display().to_string()));
        }
        let mut index = self.git(repo);
        index.args(["index-pack", "--stdin", "--fix-thin"]);
        self.must(repo, index, bundle)?;
        Ok(true)
    }

    /// Set the refs of the bare repositories to what the states say
    /// (protocol §3.4, §7.3 step 2), with `next` in the place of its
    /// repository's saved document, when given.
    ///
    /// Branches and tags are made exactly those of the live roots. Kept
    /// refs are added, and removed only by a collection (`collect`), which
    /// also prunes the objects and removes the repositories no kept root
    /// names.
    ///
    /// # Errors
    /// Returns an error when a state or a kept root cannot be read, or git
    /// fails.
    pub(crate) fn settle(&self, next: Option<&Document>, collect: bool) -> Result<(), Error> {
        let directory = self.root.join(STATE_DIR);
        let mut wanted: BTreeMap<String, Wanted> = BTreeMap::new();
        let mut ids = state::repositories(&directory)?;
        ids.extend(next.map(|next| next.repository.clone()));
        ids.sort();
        ids.dedup();
        for id in ids {
            let saved;
            let document = match next {
                Some(next) if next.repository == id => next,
                _ => match state::load(&directory, &id)? {
                    Some(document) => {
                        saved = document;
                        &saved
                    }
                    None => continue,
                },
            };
            for root in document.keep.iter().chain(&document.live) {
                // Not git: none of this repository's roots is.
                let Some(snapshot) = self.snapshot_refs(root)? else {
                    break;
                };
                for (repo, refs) in snapshot {
                    let wanted = wanted.entry(repo).or_default();
                    for (id, name) in refs.refs {
                        if document.live.as_ref() == Some(root) {
                            wanted.refs.insert(name.clone(), id.clone());
                        }
                        wanted
                            .refs
                            .insert(format!("{KEPT_PREFIX}{root}/{name}"), id);
                    }
                    if document.live.as_ref() == Some(root) {
                        wanted.head = refs.head;
                    }
                }
            }
        }
        let top = self.root.join(GIT_DIR);
        for repo in process::repositories(&top)? {
            match wanted.remove(&repo) {
                Some(wanted) => self.settle_repository(&repo, &wanted, collect)?,
                None if collect => std::fs::remove_dir_all(self.git_repository(&repo))?,
                // Nobody's any more, but a run that has not collected yet
                // may still need its objects.
                None => {}
            }
        }
        // A group may hold a repo without a single ref, which came without
        // a bundle.
        match wanted.iter().find(|(_, wanted)| !wanted.refs.is_empty()) {
            Some((repo, _)) => Err(self.damaged(repo, "the repository is gone; run `agm verify`")),
            None => Ok(()),
        }
    }

    /// Set the refs of one bare repository.
    fn settle_repository(&self, repo: &str, wanted: &Wanted, collect: bool) -> Result<(), Error> {
        let mut list = self.git(repo);
        list.args(["for-each-ref", "--format=%(objectname) %(refname)"]);
        let current = self.must(repo, list, std::io::empty())?;
        let current: BTreeMap<&str, &str> = current
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(id, name)| (name, id))
            .collect();
        let deleted: Vec<&str> = current
            .keys()
            .copied()
            .filter(|name| {
                !wanted.refs.contains_key(*name) && (collect || !name.starts_with(KEPT_PREFIX))
            })
            .collect();
        let mut update = String::from("start\n");
        for name in &deleted {
            let _ = writeln!(update, "delete {name}");
        }
        // git refuses to make `a/b` in the transaction that removes `a`.
        let below = |outer: &str, inner: &str| {
            inner
                .strip_prefix(outer)
                .is_some_and(|rest| rest.starts_with('/'))
        };
        let conflicts = deleted.iter().any(|old| {
            let mut created = wanted
                .refs
                .keys()
                .filter(|name| !current.contains_key(name.as_str()));
            created.any(|new| below(old, new) || below(new, old))
        });
        if conflicts {
            update.push_str("commit\nstart\n");
        }
        for (name, id) in &wanted.refs {
            if current.get(name.as_str()) != Some(&id.as_str()) {
                let _ = writeln!(update, "update {name} {id}");
            }
        }
        update.push_str("commit\n");
        let mut refs = self.git(repo);
        refs.args(["update-ref", "--stdin"]);
        self.must(repo, refs, update.as_bytes())?;
        if let Some(head) = &wanted.head {
            let mut set = self.git(repo);
            set.args(["symbolic-ref", "HEAD", head]);
            self.must(repo, set, std::io::empty())?;
        }
        if collect {
            process::collect(&|| self.git(repo), &self.git_repository(repo), false)
                .map_err(running)?
                .map_err(|message| self.damaged(repo, &message))?;
        }
        Ok(())
    }

    /// The files that let a plain web server answer git clients for the
    /// snapshot `root`, by repo and then by path below the repo's URL;
    /// empty when it is not a git one.
    ///
    /// The refs are those of the snapshot, so `refs/agm/` is not among
    /// them, as it is in the list `git update-server-info` writes. The
    /// packs hold every kept root's objects.
    ///
    /// # Errors
    /// Returns an error when the snapshot or a repository cannot be read,
    /// or git fails.
    pub fn static_git(
        &self,
        root: &Hash,
    ) -> Result<BTreeMap<String, BTreeMap<String, StaticFile>>, Error> {
        let mut found = BTreeMap::new();
        for (repo, refs) in self.snapshot_refs(root)?.unwrap_or_default() {
            let mut files = BTreeMap::new();
            let mut packs = String::new();
            let dir = self.git_repository(&repo).join("objects/pack");
            let mut paths = Vec::new();
            match std::fs::read_dir(&dir) {
                Ok(entries) => {
                    for entry in entries {
                        paths.push(entry?.path());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            paths.sort();
            for index in paths {
                if index.extension().is_none_or(|extension| extension != "idx") {
                    continue;
                }
                let Some(name) = index.file_stem().and_then(|name| name.to_str()) else {
                    continue;
                };
                let _ = writeln!(packs, "P {name}.pack");
                let pack = index.with_extension("pack");
                for (extension, path) in [("pack", pack), ("idx", index.clone())] {
                    files.insert(
                        format!("objects/pack/{name}.{extension}"),
                        StaticFile::Path(path),
                    );
                }
            }
            if packs.is_empty() && !refs.refs.is_empty() {
                return Err(self.damaged(&repo, "it has no pack; run `agm verify`"));
            }
            packs.push('\n');
            let list = self.info_refs(&repo, &refs)?;
            let head = refs.head.as_deref().unwrap_or("refs/heads/main");
            for (path, text) in [
                ("HEAD", format!("ref: {head}\n")),
                ("info/refs", list),
                ("objects/info/packs", packs),
            ] {
                files.insert(path.to_string(), StaticFile::Bytes(text.into_bytes()));
            }
            found.insert(repo, files);
        }
        Ok(found)
    }

    /// The `info/refs` of `refs`: each ref, and what an annotated tag
    /// points at, without which a fetch does not follow tags.
    fn info_refs(&self, repo: &str, refs: &Refs) -> Result<String, Error> {
        if refs.refs.is_empty() {
            return Ok(String::new());
        }
        let mut ask = String::new();
        for (id, _) in &refs.refs {
            let _ = writeln!(ask, "{id}^{{}}");
        }
        let mut peel = self.git(repo);
        peel.args(["cat-file", "--batch-check=%(objectname)"]);
        let peeled = self.must(repo, peel, ask.as_bytes())?;
        let peeled: Vec<&str> = peeled.lines().collect();
        if peeled.len() != refs.refs.len() || peeled.iter().any(|line| line.contains(' ')) {
            return Err(self.damaged(repo, "an object of a ref is missing; run `agm verify`"));
        }
        let mut text = String::new();
        for ((id, name), peeled) in refs.refs.iter().zip(peeled) {
            let _ = writeln!(text, "{id}\t{name}");
            if id != peeled {
                let _ = writeln!(text, "{peeled}\t{name}^{{}}");
            }
        }
        Ok(text)
    }

    /// What is wrong with the bare repositories, one line each: an object
    /// of a kept root that is missing or damaged.
    ///
    /// # Errors
    /// Returns an error when a state cannot be read or git cannot be run.
    pub(crate) fn check_git(&self) -> Result<Vec<String>, Error> {
        let mut problems = Vec::new();
        for id in self.repositories()? {
            let Some(state) = self.state(&id)? else {
                continue;
            };
            let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for root in &state.keep {
                match self.snapshot_refs(root) {
                    Ok(None) => break,
                    Ok(Some(snapshot)) => {
                        for (repo, refs) in snapshot {
                            let ids = refs.refs.into_iter().map(|(id, _)| id);
                            wanted.entry(repo).or_default().extend(ids);
                        }
                    }
                    // The walk of the kept roots reports the blob as well.
                    Err(Error::Git(message)) => problems.push(format!("{id}: {message}")),
                    Err(error) => return Err(error),
                }
            }
            for (repo, ids) in wanted {
                let dir = self.git_repository(&repo);
                let found = if ids.is_empty() || dir.is_dir() {
                    process::check(&|| self.git(&repo), &dir, &ids).map_err(running)?
                } else {
                    Some("the repository is gone".to_string())
                };
                if let Some(message) = found {
                    problems.push(format!("{id}: {}: {message}", dir.display()));
                }
            }
        }
        Ok(problems)
    }
}

/// An error of this machine while running git.
#[allow(clippy::needless_pass_by_value, reason = "for `map_err`")]
fn running(error: std::io::Error) -> Error {
    Error::Git(format!(
        "running git, which `git` repositories need: {error}"
    ))
}
