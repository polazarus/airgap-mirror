//! The git bundles of an export (protocol §5.3, decision 57), and the bare
//! repositories they are packed from: what `agm gc --online` keeps in them
//! and how `agm verify --online` checks them.
//!
//! A transition of a `git` repository carries one bundle per git repo whose
//! kept roots name objects that some allowed base lacks. Its bytes are a
//! function of those ref lists and of git's version, not of how the mirror
//! happens to be packed ([`PACK`]). It is a blob of the store like any
//! other, so the volume writer, its splitting and its read-back treat it
//! as a payload file. `git-bundles/<key>.json` remembers it: an export of
//! the same objects over the same bases does not pack again.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use agm_core::cjson;
use agm_core::root::Kind;
use agm_core::store::Hash;
use agm_core::volume::{Base, File};
use agm_src_git::{Bundle, bundle_file, bundle_header};
use serde::{Deserialize, Serialize};

use crate::dir::Online;
use crate::error::Error;
use crate::git::{Out, command, read_selection, repo_dir, run_with, snapshot_refs};

/// The options that make a pack a function of its objects
/// (`docs/refs/git.md` §5): one thread, no delta or compressed object taken
/// from the mirror's packs, and git's default window and depth, stated.
const PACK: [&str; 11] = [
    "pack-objects",
    "--quiet",
    "--revs",
    "--thin",
    "--stdout",
    "--delta-base-offset",
    "--threads=1",
    "--no-reuse-delta",
    "--no-reuse-object",
    "--window=10",
    "--depth=50",
];

/// The output of a listing of objects: 40 million of them.
const MAX_LIST_BYTES: u64 = 1 << 31;

/// The refs that keep the objects of the histories' snapshots, each named
/// by the id it points at.
const KEEP_PREFIX: &str = "refs/agm/keep/";

/// The file in a bare repository that says which refs it was collected
/// for.
const COLLECTED: &str = "agm-collected";

/// The format tag of [`Packed`].
const FORMAT: &str = "git-bundle/1";

/// A bundle packed before.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Packed {
    /// Always [`FORMAT`].
    agm: String,
    /// Its blob.
    sha256: Hash,
    /// Its size.
    #[serde(deserialize_with = "cjson::int53")]
    size: u64,
}

/// The directory of the [`Packed`] documents.
fn packed_dir(online: &Online) -> PathBuf {
    online.dir.join("git-bundles")
}

/// A command in the bare repository of `repo`, whose answers do not depend
/// on the indexes git may have built beside its objects.
fn in_repo(online: &Online, repo: &str) -> Command {
    let mut git = command(online);
    git.args(["-c", "pack.useBitmaps=false"])
        .args(["-c", "core.commitGraph=false"])
        .arg("--git-dir")
        .arg(repo_dir(online, repo));
    git
}

/// Run a command that only a damaged bare repository makes fail.
fn must(online: &Online, repo: &str, git: Command, input: &str) -> Result<String, Error> {
    let damaged =
        |message: String| Error::state(repo_dir(online, repo).display().to_string(), message);
    let output = run_with(git, input.as_bytes(), Out::Read(MAX_LIST_BYTES))?.map_err(damaged)?;
    String::from_utf8(output).map_err(|error| damaged(error.to_string()))
}

/// The ids a git snapshot names, by repo.
type Tips = BTreeMap<String, BTreeSet<String>>;

/// Add what the git snapshot `root` names to `tips`.
fn add_tips(online: &Online, root: Hash, tips: &mut Tips) -> Result<(), Error> {
    for (repo, refs) in snapshot_refs(online, root)? {
        let ids = refs.refs.into_iter().map(|(id, _)| id);
        tips.entry(repo).or_default().extend(ids);
    }
    Ok(())
}

/// The bundles of a transition that keeps `keep` from `bases` (protocol
/// §5.1, §5.3), each in the store, as its volume lists them.
///
/// # Errors
/// Returns an error when a ref list or a bare repository cannot be read, or
/// a bundle cannot be written.
pub(crate) fn bundles(
    online: &Online,
    keep: &[Hash],
    bases: &[Option<Base>],
) -> Result<Vec<File>, Error> {
    let mut wanted = Tips::new();
    for root in keep {
        add_tips(online, *root, &mut wanted)?;
    }
    // A base that is nothing, or lacks the repo, has no ids.
    let mut present = Vec::new();
    for base in bases {
        let mut tips = Tips::new();
        if let Some(base) = base {
            add_tips(online, base.root, &mut tips)?;
        }
        present.push(tips);
    }
    let mut files = Vec::new();
    for (repo, wanted) in &wanted {
        let present: Vec<BTreeSet<String>> = present
            .iter_mut()
            .map(|tips| tips.remove(repo).unwrap_or_default())
            .collect();
        let span = Span::of(online, repo, wanted, &present)?;
        if span.tips.is_empty() {
            continue;
        }
        let (sha256, size) = packed(online, repo, &span)?;
        let file = bundle_file(&Bundle {
            repo: repo.clone(),
            path: String::new(),
            sha256: sha256.to_hex(),
            size,
            prerequisites: span.prerequisites,
            tips: span.tips,
        })
        .map_err(|error| Error::Export(format!("{repo}: {error}")))?;
        files.push(file);
    }
    Ok(files)
}

/// What one bundle spans, each list sorted.
struct Span {
    /// The ids some base lacks: what the bundle delivers.
    tips: Vec<String>,
    /// The commits every base has: where its history starts.
    prerequisites: Vec<String>,
    /// The other objects every base names, such as annotated tags.
    others: Vec<String>,
}

impl Span {
    /// The span of `wanted`, for sites that each have one of `bases`.
    ///
    /// A commit counts as present in a base that reaches it, not only in
    /// one that names it: a branch that moved between two bases starts the
    /// bundle at the older one's commit. Any other object counts only where
    /// it is named, which carries a little too much at worst.
    fn of(
        online: &Online,
        repo: &str,
        wanted: &BTreeSet<String>,
        bases: &[BTreeSet<String>],
    ) -> Result<Self, Error> {
        if bases.is_empty() || bases.iter().any(BTreeSet::is_empty) {
            return Ok(Self {
                tips: wanted.iter().cloned().collect(),
                prerequisites: Vec::new(),
                others: Vec::new(),
            });
        }
        let named: BTreeSet<String> = bases.iter().flatten().chain(wanted).cloned().collect();
        let peeled = peel(online, repo, &named)?;
        // The commits of the bases and the wanted tips, less those some
        // base does not reach.
        let commits: BTreeSet<&String> = peeled.values().flatten().collect();
        let mut absent = BTreeSet::new();
        for base in bases {
            let mut input = String::new();
            for id in &commits {
                input.push_str(id);
                input.push('\n');
            }
            for id in base.iter().filter_map(|id| peeled[id].as_ref()) {
                input.push('^');
                input.push_str(id);
                input.push('\n');
            }
            let mut list = in_repo(online, repo);
            list.args(["rev-list", "--stdin"]);
            absent.extend(
                must(online, repo, list, &input)?
                    .lines()
                    .filter(|id| commits.contains(&(*id).to_string()))
                    .map(str::to_string),
            );
        }
        let everywhere = |id: &String| bases.iter().all(|base| base.contains(id));
        let is_commit = |id: &String| peeled[id].as_ref() == Some(id);
        let tips = wanted
            .iter()
            .filter(|id| {
                if is_commit(id) {
                    absent.contains(*id)
                } else {
                    !everywhere(id)
                }
            })
            .cloned()
            .collect();
        let prerequisites: BTreeSet<String> = bases
            .iter()
            .flatten()
            .filter_map(|id| peeled[id].clone())
            .filter(|id| !absent.contains(id))
            .collect();
        let others: BTreeSet<String> = bases[0]
            .iter()
            .filter(|id| !is_commit(id) && everywhere(id))
            .cloned()
            .collect();
        Ok(Self {
            tips,
            prerequisites: prerequisites.into_iter().collect(),
            others: others.into_iter().collect(),
        })
    }
}

/// The commit each of `ids` is or, for an annotated tag, points at; `None`
/// for one that leads to no commit.
fn peel(
    online: &Online,
    repo: &str,
    ids: &BTreeSet<String>,
) -> Result<BTreeMap<String, Option<String>>, Error> {
    let mut check = in_repo(online, repo);
    check.args(["cat-file", "--batch-check=%(objectname)"]);
    let mut input = String::new();
    for id in ids {
        input.push_str(id);
        input.push('\n');
        input.push_str(id);
        input.push_str("^{commit}\n");
    }
    let output = must(online, repo, check, &input)?;
    let damaged =
        |message: String| Error::state(repo_dir(online, repo).display().to_string(), message);
    let lines: Vec<&str> = output.lines().collect();
    if lines.len() != ids.len() * 2 {
        return Err(damaged("git answered for other objects".to_string()));
    }
    let mut peeled = BTreeMap::new();
    for (id, pair) in ids.iter().zip(lines.chunks(2)) {
        if pair[0] != id {
            return Err(damaged(format!("it lacks {id}, which a snapshot names")));
        }
        let commit = agm_core::volume::is_object_id(pair[1]).then(|| pair[1].to_string());
        peeled.insert(id.clone(), commit);
    }
    Ok(peeled)
}

/// The bundle of `span`, packed now or before.
fn packed(online: &Online, repo: &str, span: &Span) -> Result<(Hash, u64), Error> {
    let header = bundle_header(&span.prerequisites, &span.tips);
    let key = Hash::of(format!("{repo}\n{}\n{header}", span.others.join(" ")).as_bytes());
    let record = packed_dir(online).join(format!("{key}.json"));
    if let Some(packed) = read_packed(&record)?
        && online.store.size(&packed.sha256)? == Some(packed.size)
    {
        return Ok((packed.sha256, packed.size));
    }
    let mut input = String::new();
    for (mark, ids) in [
        ("", &span.tips),
        ("^", &span.prerequisites),
        ("^", &span.others),
    ] {
        for id in ids {
            input.push_str(mark);
            input.push_str(id);
            input.push('\n');
        }
    }
    let path = online.tmp().join(format!("{key}.bundle"));
    let io = |error| Error::io(format!("writing {}", path.display()), error);
    let mut file = fs::File::create(&path).map_err(io)?;
    file.write_all(header.as_bytes()).map_err(io)?;
    let mut pack = in_repo(online, repo);
    pack.args(PACK);
    // git writes after the header: the two handles share their position.
    let out = Out::File(file.try_clone().map_err(io)?);
    if let Err(message) = run_with(pack, input.as_bytes(), out)? {
        let _ = fs::remove_file(&path);
        let dir = repo_dir(online, repo).display().to_string();
        return Err(Error::state(dir, format!("packing a bundle: {message}")));
    }
    file.sync_all().map_err(io)?;
    let (sha256, size) = fs::File::open(&path)
        .and_then(Hash::of_reader)
        .map_err(io)?;
    online.store.adopt_file(&sha256, &path)?;
    fs::create_dir_all(packed_dir(online)).map_err(io)?;
    let text = cjson::to_string(&Packed {
        agm: FORMAT.to_string(),
        sha256,
        size,
    })
    .map_err(|error| Error::state(record.display().to_string(), error))?;
    agm_core::fsio::write_atomic(&record, text.as_bytes())
        .map_err(|error| Error::io(format!("writing {}", record.display()), error))?;
    Ok((sha256, size))
}

/// The document at `path`, `None` when there is none.
fn read_packed(path: &Path) -> Result<Option<Packed>, Error> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    let packed: Packed = cjson::from_reader(text.as_bytes())
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    if packed.agm == FORMAT {
        Ok(Some(packed))
    } else {
        Err(Error::state(
            path.display().to_string(),
            "not a packed bundle",
        ))
    }
}

/// Whether `id`'s history is of a git repository, by its latest root.
fn is_git(online: &Online, root: Hash) -> Result<bool, Error> {
    Ok(crate::release::root_of(online, root)?.kind == Kind::Git)
}

/// What the histories and selections need of the bare repositories.
#[derive(Default)]
pub(crate) struct Needed {
    /// The ids they name, by repo.
    tips: Tips,
    /// The bundles recorded transitions list, which a resend sends again.
    pub bundles: BTreeSet<Hash>,
}

/// Read every git history and selection.
///
/// # Errors
/// Returns an error when one of them cannot be read: the caller removes
/// nothing then.
pub(crate) fn needed(online: &Online) -> Result<Needed, Error> {
    let mut needed = Needed::default();
    for id in online.store.histories()? {
        let Some(snapshots) = online.store.snapshots(&id)? else {
            continue;
        };
        match snapshots.latest() {
            Some(latest) if is_git(online, latest.root)? => {}
            _ => continue,
        }
        for snapshot in &snapshots.snapshots {
            add_tips(online, snapshot.root, &mut needed.tips)?;
        }
        // A git transition lists a few bundles: the records are small.
        if let Some(history) = online.store.history(&id)? {
            let files = history.transitions.into_iter().flat_map(|one| one.files);
            needed.bundles.extend(files.map(|file| file.sha256));
        }
    }
    for repository in online.config.repositories.values() {
        let Some(git) = repository.git() else {
            continue;
        };
        for repo in &git.repos {
            needed.tips.entry(repo.clone()).or_default();
        }
        if let Some(selection) = read_selection(online, &git.id)? {
            for (repo, refs) in selection.refs(online)? {
                let ids = refs.refs.into_iter().map(|(id, _)| id);
                needed.tips.entry(repo).or_default().extend(ids);
            }
        }
    }
    Ok(needed)
}

/// Every bare repository below `git/`, by repo name.
fn repositories(online: &Online) -> Result<BTreeSet<String>, Error> {
    let top = online.dir.join("git");
    let mut found = BTreeSet::new();
    let mut stack = vec![(top, String::new())];
    while let Some((dir, name)) = stack.pop() {
        let io = |error| Error::io(format!("reading {}", dir.display()), error);
        for entry in fs::read_dir(&dir).map_err(io)? {
            let entry = entry.map_err(io)?;
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if !entry.file_type().map_err(io)?.is_dir() {
                continue;
            }
            let path = format!("{name}{file_name}");
            match path.strip_suffix(".git") {
                Some(repo) if agm_core::refs::is_repo(repo) => {
                    found.insert(repo.to_string());
                }
                _ => stack.push((entry.path(), format!("{path}/"))),
            }
        }
    }
    Ok(found)
}

/// Collect the bare repositories (DESIGN §8.1): one nothing needs is
/// removed; in the others [`KEEP_PREFIX`] refs hold what the histories and
/// selections name, and git prunes the rest. One whose refs did not change
/// since is left alone, as no object of it can have come or gone.
///
/// # Errors
/// Returns an error when git fails, such as for an id that is not there
/// any more: nothing of that repository is pruned then.
pub(crate) fn collect(online: &Online, needed: &Needed) -> Result<(), Error> {
    for repo in repositories(online)? {
        let dir = repo_dir(online, &repo);
        let Some(ids) = needed.tips.get(&repo) else {
            fs::remove_dir_all(&dir)
                .map_err(|error| Error::io(format!("removing {}", dir.display()), error))?;
            continue;
        };
        let mut list = in_repo(online, &repo);
        list.args(["for-each-ref", "--format=%(refname)", KEEP_PREFIX]);
        let held = must(online, &repo, list, "")?;
        let held: BTreeSet<&str> = held
            .lines()
            .filter_map(|name| name.strip_prefix(KEEP_PREFIX))
            .collect();
        let mut update = String::new();
        for id in ids.iter().filter(|id| !held.contains(id.as_str())) {
            let _ = writeln!(update, "create {KEEP_PREFIX}{id} {id}");
        }
        for id in held.iter().filter(|id| !ids.contains(**id)) {
            let _ = writeln!(update, "delete {KEEP_PREFIX}{id}");
        }
        if !update.is_empty() {
            let mut refs = in_repo(online, &repo);
            refs.args(["update-ref", "--stdin"]);
            must(online, &repo, refs, &update)?;
        }
        let mut list = in_repo(online, &repo);
        list.arg("for-each-ref");
        let state = Hash::of(must(online, &repo, list, "")?.as_bytes()).to_hex();
        let marker = dir.join(COLLECTED);
        if fs::read_to_string(&marker).is_ok_and(|text| text == state) {
            continue;
        }
        let mut gc = in_repo(online, &repo);
        gc.args(["gc", "--quiet", "--prune=now"]);
        must(online, &repo, gc, "")?;
        agm_core::fsio::write_atomic(&marker, state.as_bytes())
            .map_err(|error| Error::io(format!("writing {}", marker.display()), error))?;
    }
    Ok(())
}

/// Forget the packed bundles whose blob is gone.
///
/// # Errors
/// Returns an error when one cannot be read or removed.
pub(crate) fn forget_packed(online: &Online) -> Result<(), Error> {
    let dir = packed_dir(online);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::io(format!("reading {}", dir.display()), error)),
    };
    for entry in entries {
        let path = entry
            .map_err(|error| Error::io(format!("reading {}", dir.display()), error))?
            .path();
        if let Some(packed) = read_packed(&path)?
            && !online.store.contains(&packed.sha256)?
        {
            fs::remove_file(&path)
                .map_err(|error| Error::io(format!("removing {}", path.display()), error))?;
        }
    }
    Ok(())
}

/// What is wrong with the bare repositories, one line each: a pack whose
/// bytes changed, or an object missing below what the histories and
/// selections name.
///
/// # Errors
/// Returns an error when git cannot be run or a history cannot be read.
pub(crate) fn check(online: &Online) -> Result<Vec<String>, Error> {
    let needed = match needed(online) {
        Ok(needed) => needed,
        // A root or a ref list that is damaged: the scrub is not over.
        Err(error @ Error::State { .. }) => {
            return Ok(vec![format!(
                "the git repositories were not checked: {error}"
            )]);
        }
        Err(error) => return Err(error),
    };
    let mut problems = Vec::new();
    for (repo, ids) in &needed.tips {
        if ids.is_empty() {
            continue;
        }
        let packs = repo_dir(online, repo).join("objects/pack");
        let mut checks = Vec::new();
        for entry in fs::read_dir(&packs).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|extension| extension == "idx") {
                let mut verify = in_repo(online, repo);
                verify.arg("verify-pack").arg(path);
                checks.push((verify, String::new()));
            }
        }
        let mut walk = in_repo(online, repo);
        walk.args(["rev-list", "--objects", "--quiet", "--stdin"]);
        let tips = ids.iter().flat_map(|id| [id.as_str(), "\n"]).collect();
        checks.push((walk, tips));
        for (git, input) in checks {
            let output = run_with(git, input.as_bytes(), Out::Read(MAX_LIST_BYTES))?;
            if let Err(message) = output {
                problems.push(format!(
                    "{}: {message}; remove it and run `agm sync`, which brings back what \
                     upstream still has, or restore it from a backup",
                    repo_dir(online, repo).display()
                ));
                break;
            }
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::gc;
    use crate::git::tests::{ONE, Setup, TWO};
    use crate::release::{ExportKind, export, plan};

    const MAIN: &str = "refs/heads/main";

    /// Sync and plan on day `day`: the snapshot it made.
    fn snapshot(setup: &Setup, day: u32) -> Base {
        assert_eq!(setup.sync().unwrap().failed, Vec::<String>::new());
        plan(&setup.online, &format!("2026-12-{day:02}T00:00:00Z")).unwrap();
        let history = setup.online.store.snapshots("g").unwrap().unwrap();
        let latest = history.latest().unwrap();
        Base {
            seq: latest.seq,
            root: latest.root,
        }
    }

    /// The bundles of a transition to `result` from `bases`, by repo.
    fn carried(setup: &Setup, result: Base, bases: &[Option<Base>]) -> BTreeMap<String, File> {
        let mut keep = vec![result.root];
        keep.extend(bases.last().copied().flatten().map(|base| base.root));
        bundles(&setup.online, &keep, bases)
            .unwrap()
            .into_iter()
            .map(|file| (file.repo.clone().unwrap(), file))
            .collect()
    }

    fn bytes(setup: &Setup, file: &File) -> Vec<u8> {
        setup.online.store.get(&file.sha256).unwrap().unwrap()
    }

    /// Fetch `file` with git's own reader into the bare repository `site`,
    /// as an import will: whether it applied with every object there.
    fn applies(setup: &Setup, site: &str, file: &File) -> bool {
        let dir = setup.dir.join(site);
        if !dir.exists() {
            let mut init = command(&setup.online);
            init.args(["init", "--quiet", "--bare"]).arg(&dir);
            run_with(init, b"", Out::Read(0)).unwrap().unwrap();
        }
        let path = setup.dir.join("one.bundle");
        fs::write(&path, bytes(setup, file)).unwrap();
        let step = |args: &[&str]| {
            let mut git = command(&setup.online);
            git.arg("--git-dir").arg(&dir).args(args);
            run_with(git, b"", Out::Read(1 << 20)).unwrap().is_ok()
        };
        let path = path.display().to_string();
        step(&["bundle", "verify", "--quiet", &path])
            && step(&["fetch", "--quiet", &path, "refs/agm/tips/*:refs/in/*"])
            && file
                .tips
                .iter()
                .all(|id| step(&["rev-list", "--objects", "--quiet", id]))
    }

    #[test]
    fn a_seed_does_not_depend_on_how_the_mirror_is_packed() {
        let mut seen = Vec::new();
        for (tag, repack) in [
            ("packed-a", None),
            (
                "packed-b",
                Some(["--depth=1", "--window=2", "--write-bitmap-index"]),
            ),
        ] {
            let setup = Setup::new(tag);
            let mut parent = setup.git(ONE, &["rev-parse", MAIN]);
            let mut lines: Vec<String> = (100..200u32)
                .map(|line| Hash::of(&line.to_be_bytes()).to_hex())
                .collect();
            for n in 0..40u32 {
                // One line of a file that does not compress changes, so each
                // version is worth storing as a delta.
                lines[n as usize] = Hash::of(&n.to_be_bytes()).to_hex();
                let text = lines.join("\n");
                parent = setup.write(ONE, MAIN, &text, &[&parent]);
                if n % 10 == 0 {
                    // Several packs in one mirror, one in the other.
                    setup.git(ONE, &["tag", "-a", "-m", "t", &format!("v{n}"), MAIN]);
                    if repack.is_none() {
                        setup.sync().unwrap();
                    }
                }
            }
            setup.sync().unwrap();
            if let Some(options) = repack {
                let mut git = in_repo(&setup.online, ONE);
                git.args(["repack", "-adfq"]).args(options);
                must(&setup.online, ONE, git, "").unwrap();
                let mut git = in_repo(&setup.online, ONE);
                git.args(["commit-graph", "write", "--reachable"]);
                must(&setup.online, ONE, git, "").unwrap();
            }
            let result = snapshot(&setup, 1);
            let files = carried(&setup, result, &[None]);
            assert_eq!(files.keys().collect::<Vec<_>>(), [ONE, TWO]);
            let one = &files[ONE];
            assert_eq!((one.prerequisites.len(), one.tips.len()), (0, 5));
            assert!(one.path.starts_with("git/") && one.path.ends_with("-one.bundle"));
            assert!(applies(&setup, "site", one));
            seen.push((files.clone(), bytes(&setup, one)));
        }
        assert_eq!(seen[0], seen[1]);
    }

    #[test]
    fn an_increment_starts_where_every_base_is() {
        let setup = Setup::new("increment");
        let first = setup.git(ONE, &["rev-parse", MAIN]);
        setup.git(ONE, &["tag", "-a", "-m", "v1", "v1", MAIN]);
        let one = snapshot(&setup, 1);
        let second = setup.write(ONE, MAIN, "two", &[&first]);
        let two = snapshot(&setup, 2);
        let third = setup.write(ONE, MAIN, "three", &[&second]);
        setup.git(ONE, &["tag", "-a", "-m", "v3", "v3", MAIN]);
        let v3 = setup.git(ONE, &["rev-parse", "refs/tags/v3"]);
        let three = snapshot(&setup, 3);
        // `main` names another commit in each base: the history starts at
        // the older one, and the newer base is kept, so it is carried too.
        let files = carried(&setup, three, &[Some(one), Some(two)]);
        assert_eq!(files.len(), 1, "nothing for the repo that did not move");
        let file = &files[ONE];
        assert_eq!(file.prerequisites, std::slice::from_ref(&first));
        let mut tips = vec![second.clone(), third.clone(), v3];
        tips.sort();
        assert_eq!(file.tips, tips);
        assert!(!applies(&setup, "empty", file), "it needs the base");
        let seed = &carried(&setup, one, &[None])[ONE];
        assert!(applies(&setup, "site", seed) && applies(&setup, "site", file));
        // From the newer base alone, less is carried.
        let last = &carried(&setup, three, &[Some(two)])[ONE];
        assert_eq!(last.prerequisites, [first, second]);
        assert!(last.size < file.size);
    }

    #[test]
    fn a_rewritten_branch_starts_from_what_is_left() {
        let setup = Setup::new("rewritten");
        let base = setup.git(ONE, &["rev-parse", MAIN]);
        let lost = setup.write(ONE, MAIN, "lost", &[&base]);
        let one = snapshot(&setup, 1);
        let new = setup.write(ONE, MAIN, "new", &[&base]);
        let two = snapshot(&setup, 2);
        // The site still has the commit upstream dropped.
        let file = &carried(&setup, two, &[Some(one)])[ONE];
        assert_eq!(
            (&file.prerequisites, &file.tips),
            (&vec![lost], &vec![new.clone()])
        );
        // A site at either base: only the new history is in both.
        let newer = setup.write(ONE, MAIN, "newer", &[&new]);
        let three = snapshot(&setup, 3);
        let file = &carried(&setup, three, &[Some(one), Some(two)])[ONE];
        assert_eq!(file.prerequisites, Vec::<String>::new());
        assert!(file.tips.contains(&newer) && applies(&setup, "site", file));
    }

    #[test]
    fn refs_that_move_within_the_base_need_no_bundle() {
        let setup = Setup::new("within");
        let first = setup.git(ONE, &["rev-parse", MAIN]);
        setup.write(ONE, MAIN, "two", &[&first]);
        let one = snapshot(&setup, 1);
        setup.git(ONE, &["update-ref", "refs/heads/old", &first]);
        let two = snapshot(&setup, 2);
        assert_ne!(one.root, two.root);
        assert_eq!(carried(&setup, two, &[Some(one)]), BTreeMap::new());
        setup.git(ONE, &["update-ref", "-d", "refs/heads/old"]);
        let three = snapshot(&setup, 3);
        assert_eq!(
            carried(&setup, three, &[Some(one), Some(two)]),
            BTreeMap::new()
        );
    }

    #[test]
    fn an_export_carries_records_and_keeps_its_bundles() {
        let setup = Setup::new("export");
        let result = snapshot(&setup, 1);
        let to = setup.dir.join("out");
        let volumes = export(
            &setup.online,
            &ExportKind::Seed,
            &to,
            "2026-12-01T00:00:00Z",
            0,
        )
        .unwrap();
        let files = &volumes[0].manifest.transitions[0].files;
        assert_eq!(files.len(), 2, "the bundles, and the ref lists in meta/");
        assert!(
            files
                .iter()
                .all(|file| file.kind == agm_core::volume::FileKind::Git)
        );
        // A bundle no transition lists goes; the recorded ones stay, and
        // are not packed again.
        setup.write(ONE, MAIN, "two", &[]);
        let newer = snapshot(&setup, 2);
        let unused = carried(&setup, newer, &[Some(result)])[ONE].sha256;
        gc(&setup.online, "2026-12-03T00:00:00Z".parse().unwrap()).unwrap();
        assert!(!setup.online.store.contains(&unused).unwrap());
        assert!(
            files
                .iter()
                .all(|file| setup.online.store.contains(&file.sha256).unwrap())
        );
        assert_eq!(fs::read_dir(packed_dir(&setup.online)).unwrap().count(), 2);
        let again = carried(&setup, result, &[None]);
        assert_eq!(again.len(), 2);
        assert!(
            files
                .iter()
                .all(|file| again.values().any(|other| other == file))
        );
    }

    #[test]
    fn collection_keeps_what_the_histories_name_and_prunes_the_rest() {
        let setup = Setup::new("collect");
        let first = setup.git(ONE, &["rev-parse", MAIN]);
        snapshot(&setup, 1);
        let second = setup.write(ONE, MAIN, "rewritten", &[]);
        snapshot(&setup, 20);
        // Fetched and never in a snapshot.
        let between = setup.write(ONE, MAIN, "between", &[]);
        setup.sync().unwrap();
        let third = setup.write(ONE, MAIN, "third", &[]);
        setup.sync().unwrap();
        let gc = |day: &str| gc(&setup.online, day.parse().unwrap()).unwrap();
        gc("2026-12-21T00:00:00Z");
        for (id, kept) in [
            (&first, true),
            (&second, true),
            (&between, false),
            (&third, true),
        ] {
            assert_eq!(setup.has(ONE, id), kept, "{id}");
        }
        assert_eq!(check(&setup.online).unwrap(), Vec::<String>::new());
        // The first snapshot leaves its history after 180 days.
        gc("2027-06-10T00:00:00Z");
        assert!(!setup.has(ONE, &first) && setup.has(ONE, &second));
        // A repository nothing names any more goes; others' directories
        // are found at any depth.
        let stray = repo_dir(&setup.online, "gitlab.com/a/b/c");
        fs::create_dir_all(&stray).unwrap();
        gc("2027-06-11T00:00:00Z");
        assert!(!stray.exists() && repo_dir(&setup.online, TWO).is_dir());
    }

    #[test]
    fn damage_in_a_bare_repository_is_reported() {
        let setup = Setup::new("damage");
        snapshot(&setup, 1);
        assert_eq!(check(&setup.online).unwrap(), Vec::<String>::new());
        let packs = repo_dir(&setup.online, ONE).join("objects/pack");
        let pack = fs::read_dir(&packs)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "pack")
            })
            .unwrap();
        let mut bytes = fs::read(&pack).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        fs::remove_file(&pack).unwrap();
        fs::write(&pack, bytes).unwrap();
        let problems = check(&setup.online).unwrap();
        assert!(
            problems.len() == 1 && problems[0].contains("team/one.git"),
            "{problems:?}"
        );
        fs::remove_dir_all(packs).unwrap();
        assert_eq!(check(&setup.online).unwrap().len(), 1);
        let root = snapshot_root(&setup);
        let error = bundles(&setup.online, &[root], &[Some(Base { seq: 1, root })]).unwrap_err();
        assert!(error.is_local(), "{error}");
        // Nothing is pruned from a repository that lacks what it must keep.
        assert!(gc(&setup.online, "2026-12-21T00:00:00Z".parse().unwrap()).is_err());
    }

    fn snapshot_root(setup: &Setup) -> Hash {
        let history = setup.online.store.snapshots("g").unwrap().unwrap();
        history.latest().unwrap().root
    }
}
