//! Git repositories from an upstream to sites, through the system's `git`
//! on both sides (phase 5, G4): a seed, increments, a force-push, a lost and
//! a damaged bundle, a rollback, a run cut short, and collection.

use std::process::Command;

use super::*;

const ONE: &str = "example.org/team/one";
const TWO: &str = "example.org/team/two";
const MAIN: &str = "refs/heads/main";

/// `agm`'s own client is not asked for anything: git fetches.
struct NoFetch;

impl agm_src_http::Fetcher for NoFetch {
    #[allow(clippy::unused_async_trait_impl, reason = "it never gets to answer")]
    async fn get(
        &self,
        spec: &FetchSpec,
    ) -> Result<(agm_src_http::Headers, agm_src_http::BoxBody<'_>), agm_src_http::FetchError> {
        panic!("fetched {}", spec.url)
    }
}

/// Two upstream repositories, an online directory that mirrors them as the
/// group `g`, and the volumes exported from it.
struct Setup {
    online: Online,
    dir: agm_testutil::TestDir,
    day: u32,
}

/// Run git in the bare repository `dir`: its output, or its message.
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for who in ["AUTHOR", "COMMITTER"] {
        command
            .env(format!("GIT_{who}_NAME"), "t")
            .env(format!("GIT_{who}_EMAIL"), "t@example.org")
            .env(format!("GIT_{who}_DATE"), "2026-12-01T00:00:00Z");
    }
    let output = command.arg("-C").arg(dir).args(args).output().unwrap();
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).unwrap().trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

impl Setup {
    fn new(tag: &str) -> Self {
        let dir = agm_testutil::TestDir::new(&format!("e2e-git-{tag}"));
        let root = dir.join("online");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join(CONFIG_FILE),
            format!(
                "[repository.g]\nkind = \"git\"\nrepos = [\"{ONE}\", \"{TWO}\"]\n\n\
                 [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n"
            ),
        )
        .unwrap();
        let mut online = Online::open(&root).unwrap();
        online.git_settings = vec![
            (
                format!("url.file://{}/.insteadOf", dir.join("up").display()),
                "https://".to_string(),
            ),
            ("protocol.file.allow".to_string(), "always".to_string()),
        ];
        let setup = Self {
            online,
            dir,
            day: 0,
        };
        for repo in [ONE, TWO] {
            let up = setup.up(repo);
            fs::create_dir_all(&up).unwrap();
            git(&up, &["init", "-q", "--bare", "--initial-branch=main"]).unwrap();
            setup.commit(repo, MAIN, "first", &[]);
        }
        setup
    }

    fn up(&self, repo: &str) -> PathBuf {
        self.dir.join("up").join(format!("{repo}.git"))
    }

    /// Point `name` at a new commit on `parents`, whose file is its own.
    fn commit(&self, repo: &str, name: &str, text: &str, parents: &[&str]) -> String {
        let up = self.up(repo);
        let file = self.dir.join("blob");
        fs::write(&file, text).unwrap();
        let blob = git(&up, &["hash-object", "-w", file.to_str().unwrap()]).unwrap();
        let index = format!("100644,{blob},file");
        let _ = fs::remove_file(up.join("index"));
        git(&up, &["update-index", "--add", "--cacheinfo", &index]).unwrap();
        let tree = git(&up, &["write-tree"]).unwrap();
        let mut args = vec!["commit-tree", &tree, "-m", text];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        let id = git(&up, &args).unwrap();
        git(&up, &["update-ref", name, &id]).unwrap();
        id
    }

    /// Sync, plan and release the day's state: the signed volume.
    fn release(&mut self) -> PathBuf {
        self.day += 1;
        let report = sync(
            &self.online,
            SYNC_TIME.parse().unwrap(),
            &Engine::new(NoFetch).unwrap(),
        )
        .unwrap();
        assert_eq!(report.failed, Vec::<String>::new());
        let time = format!("2026-12-{:02}T00:00:00Z", self.day);
        plan(&self.online, &time).unwrap();
        release(&self.online, &self.dir, self.day, &time)
    }

    /// A seed of the latest snapshot, signed.
    fn seed(&mut self) -> PathBuf {
        self.day += 1;
        let time = format!("2026-12-{:02}T00:00:00Z", self.day);
        let to = self.dir.join(format!("seed-{}", self.day));
        let built = export(&self.online, &ExportKind::Seed, &to, &time, 0).unwrap();
        agm_site::testing::sign(&built[0].path);
        built[0].path.clone()
    }

    /// A site that trusts the volumes and has nothing yet.
    fn site(&self, name: &str) -> Site {
        let path = self.dir.join(name);
        agm_site::site::init(&path, name).unwrap();
        agm_site::testing::trust(&path);
        Site { path }
    }
}

struct Site {
    path: PathBuf,
}

impl Site {
    /// Import `volume` as `agm import` does: the report's lines and notes.
    fn import(&self, volume: &Path) -> (String, String) {
        let run = agm_site::import::run_all(
            &[volume.to_path_buf()],
            &self.path,
            true,
            jiff::SignedDuration::from_hours(90 * 24),
            None,
            agm_site::DEFAULT_MAX_MANIFEST,
            jiff::Timestamp::now(),
        )
        .unwrap();
        run.ended.unwrap();
        let report = run.volumes[0].1.as_ref().unwrap();
        let status = report.lines[0].rsplit(' ').next().unwrap().to_string();
        (status, report.notes.join("\n"))
    }

    /// Import `volume`, which applies cleanly.
    fn apply(&self, volume: &Path) {
        assert_eq!(self.import(volume), ("applied".into(), String::new()));
        self.healthy();
    }

    fn healthy(&self) {
        let problems = self.open().verify().unwrap().problems;
        assert_eq!(problems, Vec::<String>::new());
    }

    fn open(&self) -> ImportStore {
        ImportStore::open(&self.path).unwrap()
    }

    fn state(&self) -> agm_import::RepoState {
        self.open().state("g").unwrap().unwrap()
    }

    fn repo(&self, repo: &str) -> PathBuf {
        self.path.join("git").join(format!("{repo}.git"))
    }

    /// The branches and tags of `repo`, as `<id> <name>` lines.
    fn refs(&self, repo: &str) -> String {
        refs(&self.repo(repo))
    }

    fn has(&self, repo: &str, id: &str) -> bool {
        git(&self.repo(repo), &["cat-file", "-e", id]).is_ok()
    }
}

fn refs(dir: &Path) -> String {
    let format = "--format=%(objectname) %(refname)";
    git(dir, &["for-each-ref", format, "refs/heads", "refs/tags"]).unwrap()
}

/// The payload files of `volume`, which hold its bundles.
fn payload(volume: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![volume.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.to_string_lossy().contains("payload")
                || path.extension().is_some_and(|e| e == "bundle")
            {
                found.push(path);
            }
        }
    }
    assert!(!found.is_empty(), "no payload in {}", volume.display());
    found
}

/// A copy of `volume` without its payload.
fn without_payload(volume: &Path, to: &Path) -> PathBuf {
    copy_dir(volume, to);
    for path in payload(to) {
        fs::remove_file(path).unwrap();
    }
    to.to_path_buf()
}

#[test]
fn a_site_follows_its_upstream_through_increments_and_force_pushes() {
    let mut setup = Setup::new("follow");
    let first = git(&setup.up(ONE), &["rev-parse", MAIN]).unwrap();
    git(&setup.up(ONE), &["tag", "-a", "-m", "v1", "v1", MAIN]).unwrap();
    git(&setup.up(ONE), &["update-ref", "refs/heads/topic", &first]).unwrap();
    setup.release();
    let site = setup.site("a");
    site.apply(&setup.seed());
    for repo in [ONE, TWO] {
        assert_eq!(site.refs(repo), refs(&setup.up(repo)));
    }
    assert_eq!(
        git(&site.repo(ONE), &["symbolic-ref", "HEAD"]).unwrap(),
        MAIN
    );

    // An increment; a branch that becomes a directory of branches, which
    // git refuses in one transaction; and a repo that does not move.
    let second = setup.commit(ONE, MAIN, "second", &[&first]);
    git(&setup.up(ONE), &["update-ref", "-d", "refs/heads/topic"]).unwrap();
    git(
        &setup.up(ONE),
        &["update-ref", "refs/heads/topic/a", &first],
    )
    .unwrap();
    site.apply(&setup.release());
    assert_eq!(site.refs(ONE), refs(&setup.up(ONE)));

    // A force-push: the site drops the commit with the last root that
    // names it, and not before.
    let third = setup.commit(ONE, MAIN, "third", &[&first]);
    site.apply(&setup.release());
    assert_eq!(site.refs(ONE), refs(&setup.up(ONE)));
    assert!(site.has(ONE, &second), "the fallback root names it");
    setup.commit(ONE, MAIN, "fourth", &[&third]);
    site.apply(&setup.release());
    assert!(!site.has(ONE, &second) && site.has(ONE, &third));
    assert_eq!(site.state().missing, Vec::new());

    // A backup holds the bare repositories, and is checked like the site.
    let backup = setup.dir.join("backup");
    agm_site::backup::run(&site.path, &backup).unwrap();
    assert_eq!(
        refs(&backup.join("git").join(format!("{ONE}.git"))),
        site.refs(ONE)
    );

    // Unsubscribed, the repositories go.
    agm_site::state::unsubscribe(&site.path, "g").unwrap();
    site.open().gc().unwrap();
    assert!(!site.repo(ONE).exists() && !site.repo(TWO).exists());
}

#[test]
fn a_lost_or_damaged_bundle_leaves_the_site_where_it_was() {
    let mut setup = Setup::new("lost");
    let first = git(&setup.up(ONE), &["rev-parse", MAIN]).unwrap();
    let start = setup.release();
    let start = without_payload(&start, &setup.dir.join("empty"))
        .parent()
        .map(|_| start)
        .unwrap();
    let site = setup.site("a");
    // A seed without its bundles starts nothing.
    let (status, notes) = site.import(&setup.dir.join("empty"));
    assert_eq!(status, "waiting");
    assert!(
        notes.contains("payload-missing") && notes.contains(".bundle"),
        "{notes}"
    );
    assert!(site.open().state("g").unwrap().is_none());
    site.apply(&start);
    let before = (site.state(), site.refs(ONE));

    let second = setup.commit(ONE, MAIN, "second", &[&first]);
    let volume = setup.release();
    let lost = without_payload(&volume, &setup.dir.join("lost"));
    let damaged = setup.dir.join("damaged");
    copy_dir(&volume, &damaged);
    for path in payload(&damaged) {
        let mut bytes = fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x10;
        fs::write(path, bytes).unwrap();
    }
    for copy in [&lost, &damaged] {
        let (status, notes) = site.import(copy);
        assert_eq!(status, "waiting", "{notes}");
        assert!(notes.contains("payload-missing"), "{notes}");
        assert_eq!((site.state(), site.refs(ONE)), before);
        site.healthy();
    }
    // An intact copy applies.
    let other = setup.site("b");
    other.apply(&start);
    site.apply(&volume);
    assert!(site.has(ONE, &second));

    // Without one, the next release does: it allows the state the site
    // stayed at.
    setup.commit(ONE, MAIN, "third", &[&second]);
    assert_eq!(other.import(&lost).0, "waiting");
    other.apply(&setup.release());
    assert_eq!(other.refs(ONE), refs(&setup.up(ONE)));
}

#[test]
fn a_rollback_and_a_run_cut_short_leave_the_refs_of_the_live_root() {
    let mut setup = Setup::new("rollback");
    let first = git(&setup.up(ONE), &["rev-parse", MAIN]).unwrap();
    let site = setup.site("a");
    site.apply(&setup.release());
    let (old, old_refs) = (site.state(), site.refs(ONE));
    let state_file = site.path.join("state/g.json");
    let saved = fs::read(&state_file).unwrap();

    setup.commit(ONE, MAIN, "second", &[]);
    git(&setup.up(ONE), &["update-ref", "refs/heads/new", &first]).unwrap();
    let volume = setup.release();
    site.apply(&volume);
    let new_refs = site.refs(ONE);
    assert_ne!(old_refs, new_refs);

    // A rollback, and back.
    let root = old.root.unwrap().to_hex();
    agm_site::state::activate(&site.path, "g", &root).unwrap();
    assert_eq!(site.refs(ONE), old_refs);
    site.open().gc().unwrap();
    assert_eq!(site.refs(ONE), old_refs, "a collection keeps the rollback");
    let root = site.state().root.unwrap().to_hex();
    agm_site::state::activate(&site.path, "g", &root).unwrap();
    assert_eq!(site.refs(ONE), new_refs);

    // Cut short between the refs and the state: the refs are the new ones
    // and the state is the old one. A collection puts the refs back, and
    // the volume applies again.
    fs::write(&state_file, &saved).unwrap();
    site.open().gc().unwrap();
    assert_eq!((site.state().seq, site.refs(ONE)), (old.seq, old_refs));
    site.healthy();
    site.apply(&volume);
    assert_eq!(site.refs(ONE), new_refs);
}

#[test]
fn a_damaged_bare_repository_is_reported_and_repaired_by_a_seed() {
    let mut setup = Setup::new("damaged");
    setup.commit(ONE, "refs/heads/gone", "not in the seed", &[]);
    let site = setup.site("a");
    site.apply(&setup.release());
    fs::remove_dir_all(site.repo(ONE)).unwrap();
    let problems = site.open().verify().unwrap().problems;
    assert!(
        problems.len() == 1 && problems[0].contains("team/one.git"),
        "{problems:?}"
    );

    // An increment needs what is gone; a newer seed does not.
    git(&setup.up(ONE), &["update-ref", "-d", "refs/heads/gone"]).unwrap();
    let first = git(&setup.up(ONE), &["rev-parse", MAIN]).unwrap();
    setup.commit(ONE, MAIN, "second", &[&first]);
    let volume = setup.release();
    let run = agm_site::import::run(&volume, &site.path, true).unwrap();
    assert!(
        !run.ok() && run.notes[0].contains("missing-prerequisites"),
        "{:?}",
        run.notes
    );
    assert_eq!(site.state().seq, 1);
    let seed = setup.seed();
    site.apply(&seed);
    assert_eq!(
        (site.state().seq, site.refs(ONE)),
        (2, refs(&setup.up(ONE)))
    );
}
