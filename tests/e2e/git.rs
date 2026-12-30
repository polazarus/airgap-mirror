//! Git repositories from an upstream to sites, through the system's `git`
//! on both sides (phase 5, G4): a seed, increments, a force-push, a lost and
//! a damaged bundle, a rollback, a run cut short, and collection.

use std::process::Command;

use super::*;

const ONE: &str = "example.org/team/one";
const TWO: &str = "example.org/team/two";
const MAIN: &str = "refs/heads/main";

/// Two upstream repositories, an online directory that mirrors them as the
/// group `g`, and the volumes exported from it.
struct Setup {
    online: Online,
    dir: agm_testutil::TestDir,
    day: u32,
    /// What its LFS servers have, by oid.
    lfs: BTreeMap<String, Vec<u8>>,
}

/// LFS servers that sign their URLs, as GitHub does: a batch request gives
/// each object a URL of another host, which works with its query only, and
/// `404` for one they do not have.
struct LfsUpstream<'a>(&'a BTreeMap<String, Vec<u8>>);

impl agm_src_http::Fetcher for LfsUpstream<'_> {
    #[allow(clippy::unused_async_trait_impl, reason = "nothing to wait for")]
    async fn get(
        &self,
        spec: &FetchSpec,
    ) -> Result<(agm_src_http::Headers, agm_src_http::BoxBody<'_>), agm_src_http::FetchError> {
        let lfs = spec.lfs.as_ref().expect("only LFS requests");
        let body = if let Some(body) = &lfs.body {
            assert!(spec.url.ends_with("/objects/batch"));
            let request: agm_src_git::lfs::BatchRequest = serde_json::from_slice(body).unwrap();
            let objects: Vec<String> = request
                .objects
                .iter()
                .map(|object| {
                    let (oid, size) = (&object.oid, object.size);
                    if self.0.contains_key(oid) {
                        format!(
                            r#"{{"oid":"{oid}","size":{size},"actions":{{"download":{{"href":"https://storage.example.net/{oid}?signature=secret","header":{{"X-Key":"secret"}}}}}}}}"#
                        )
                    } else {
                        format!(r#"{{"oid":"{oid}","size":{size},"error":{{"code":404}}}}"#)
                    }
                })
                .collect();
            format!(r#"{{"objects":[{}]}}"#, objects.join(",")).into_bytes()
        } else {
            assert_eq!(lfs.headers, [("X-Key".to_string(), "secret".to_string())]);
            let url = spec
                .url
                .strip_prefix("https://storage.example.net/")
                .unwrap();
            self.0[url.strip_suffix("?signature=secret").unwrap()].clone()
        };
        let headers = agm_src_http::Headers {
            etag: None,
            last_modified: None,
            content_length: Some(body.len() as u64),
            range_start: None,
            status: 200,
            extra: BTreeMap::new(),
        };
        let body = agm_src_http::ReadBody(std::io::Cursor::new(body));
        Ok((headers, Box::pin(body)))
    }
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
            lfs: BTreeMap::new(),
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
        self.commit_files(repo, name, &[("file", text)], parents)
    }

    /// Point `name` at a new commit on `parents` of these files.
    fn commit_files(
        &self,
        repo: &str,
        name: &str,
        files: &[(&str, &str)],
        parents: &[&str],
    ) -> String {
        let up = self.up(repo);
        let _ = fs::remove_file(up.join("index"));
        for (path, text) in files {
            let file = self.dir.join("blob");
            fs::write(&file, text).unwrap();
            let blob = git(&up, &["hash-object", "-w", file.to_str().unwrap()]).unwrap();
            let entry = format!("100644,{blob},{path}");
            git(&up, &["update-index", "--add", "--cacheinfo", &entry]).unwrap();
        }
        let tree = git(&up, &["write-tree"]).unwrap();
        let mut args = vec!["commit-tree", &tree, "-m", "a commit"];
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
            &Engine::new(LfsUpstream(&self.lfs)).unwrap(),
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

/// A git client of `site`, which answers for the real names on a port of
/// its own.
struct Client {
    ca: PathBuf,
    dir: PathBuf,
    address: SocketAddr,
    /// Keeps the server running.
    _runtime: tokio::runtime::Runtime,
}

impl Client {
    fn new(setup: &Setup, site: &Site, name: &str) -> Self {
        let (address, _, runtime) = super::setup::serve_site(&site.path);
        let dir = setup.dir.join(name);
        fs::create_dir_all(&dir).unwrap();
        Self {
            ca: site.path.join(agm_site::site::CA_DIR).join("ca.pem"),
            dir,
            address,
            _runtime: runtime,
        }
    }

    fn url(&self, repo: &str) -> String {
        let (host, path) = repo.split_once('/').unwrap();
        format!("https://{host}:{}/{path}", self.address.port())
    }

    fn git(&self, args: &[&str]) -> Result<String, String> {
        let port = self.address.port();
        let resolve = format!("http.curloptResolve=example.org:{port}:127.0.0.1");
        let ca = format!("http.sslCAInfo={}", self.ca.display());
        let mut all = vec!["-c", &resolve, "-c", &ca, "-c", "http.proxy="];
        all.extend(args);
        git(&self.dir, &all)
    }

    /// A request by hand: its status, its headers and its body.
    fn curl(&self, args: &[&str]) -> String {
        let port = self.address.port();
        let output = Command::new("curl")
            .args(["-sS", "-i", "-m", "20", "--noproxy", "*", "--cacert"])
            .arg(&self.ca)
            .args(["--resolve", &format!("example.org:{port}:127.0.0.1")])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}

#[test]
fn git_clients_clone_and_fetch_from_a_site() {
    let mut setup = Setup::new("serve");
    let up = setup.up(ONE);
    let first = git(&up, &["rev-parse", MAIN]).unwrap();
    git(&up, &["tag", "-a", "-m", "v1", "v1", MAIN]).unwrap();
    let lost = setup.commit(ONE, MAIN, "rewritten", &[&first]);
    let site = setup.site("site");
    site.apply(&setup.release());
    let second = setup.commit(ONE, MAIN, "second", &[&first]);
    site.apply(&setup.release());

    let client = Client::new(&setup, &site, "client");
    let url = client.url(ONE);
    // With and without `.git`, whatever the case, and shallow.
    client.git(&["clone", "-q", &url, "plain"]).unwrap();
    client
        .git(&["clone", "-q", &format!("{url}.git"), "dotgit"])
        .unwrap();
    client
        .git(&["clone", "-q", &client.url("example.org/Team/ONE"), "case"])
        .unwrap();
    client
        .git(&["clone", "-q", "--depth=1", &url, "shallow"])
        .unwrap();
    client
        .git(&["clone", "-q", "--filter=blob:none", &url, "partial"])
        .unwrap();
    let head = |name: &str| git(&client.dir.join(name), &["rev-parse", "HEAD"]).unwrap();
    for name in ["plain", "dotgit", "case", "shallow", "partial"] {
        assert_eq!(head(name), second, "{name}");
        assert_eq!(
            fs::read(client.dir.join(name).join("file")).unwrap(),
            b"second"
        );
    }
    let count = git(
        &client.dir.join("shallow"),
        &["rev-list", "--count", "HEAD"],
    );
    assert_eq!(count.unwrap(), "1");
    assert!(git(&client.dir.join("plain"), &["cat-file", "-e", "v1"]).is_ok());

    // The kept refs are never listed, with either protocol; a commit that
    // only they name is given by its id, as GitHub does.
    for version in ["0", "2"] {
        let protocol = format!("protocol.version={version}");
        let listed = client.git(&["-c", &protocol, "ls-remote", &url]).unwrap();
        assert!(listed.contains(&second) && listed.contains("refs/tags/v1^{}"));
        assert!(!listed.contains("refs/agm"), "{listed}");
        let name = format!("by-id-{version}");
        client.git(&["init", "-q", &name]).unwrap();
        let fetch = ["-C", &name, "-c", &protocol, "fetch", "-q", &url, &lost];
        client.git(&fetch).unwrap();
        assert_eq!(
            git(&client.dir.join(&name), &["rev-parse", "FETCH_HEAD"]),
            Ok(lost.clone())
        );
    }

    let work = client.dir.join("plain");
    drop(client);

    // A new release, and the server restarted: clients fetch what is new.
    let third = setup.commit(ONE, MAIN, "third", &[&second]);
    site.apply(&setup.release());
    let client = Client::new(&setup, &site, "client");
    client
        .git(&[
            "-C",
            "plain",
            "remote",
            "set-url",
            "origin",
            &client.url(ONE),
        ])
        .unwrap();
    client.git(&["-C", "plain", "fetch", "-q"]).unwrap();
    assert_eq!(git(&work, &["rev-parse", "origin/main"]), Ok(third));
}

#[test]
fn a_site_refuses_pushes_and_what_is_not_mirrored() {
    let mut setup = Setup::new("refuse");
    let site = setup.site("site");
    site.apply(&setup.release());
    let client = Client::new(&setup, &site, "client");
    let url = client.url(ONE);
    client.git(&["clone", "-q", &url, "plain"]).unwrap();
    let pushed = client.git(&["-C", "plain", "push", "origin", "HEAD:refs/heads/x"]);
    assert!(
        pushed
            .as_ref()
            .is_err_and(|message| message.contains("403")),
        "{pushed:?}"
    );
    let status = |args: &[&str]| {
        let answer = client.curl(args);
        answer.split_whitespace().nth(1).unwrap().to_string()
    };
    let refs_url = format!("{url}/info/refs");
    assert_eq!(
        status(&["-X", "POST", &format!("{url}.git/git-receive-pack")]),
        "403"
    );
    assert_eq!(status(&[&refs_url]), "403");
    assert_eq!(
        status(&["-X", "POST", &format!("{refs_url}?service=git-upload-pack")]),
        "405"
    );
    // Neither the repository's files nor its ref list.
    for path in [
        ".git/HEAD",
        ".git/config",
        ".git/.agm-refs",
        ".git/objects/info/packs",
    ] {
        assert_eq!(status(&[&format!("{url}{path}")]), "404", "{path}");
    }
    let unknown = client.git(&["clone", "-q", &client.url("example.org/team/none"), "none"]);
    assert!(unknown.is_err_and(|message| message.contains("not found")));
    // What is not git's protocol is git's to refuse.
    let bad = format!("{url}.git/git-upload-pack");
    assert_eq!(status(&["--data", "x", &bad]), "415");
    let junk = client.curl(&[
        "-H",
        "Content-Type: application/x-git-upload-pack-request",
        "--data",
        "not a pkt-line",
        &bad,
    ]);
    assert!(junk.starts_with("HTTP/2 200"), "{junk}");
}

/// A client that read the refs before an import asks for them after it: the
/// force-pushed tip is still there, as the fallback root names it.
#[test]
fn a_fetch_that_spans_an_import_gets_the_refs_it_read() {
    let mut setup = Setup::new("span");
    let site = setup.site("site");
    let old = setup.commit(ONE, MAIN, "old", &[]);
    site.apply(&setup.release());
    let client = Client::new(&setup, &site, "client");
    let listed = client.git(&["ls-remote", &client.url(ONE), MAIN]).unwrap();
    assert!(listed.starts_with(&old));
    drop(client);

    let new = setup.commit(ONE, MAIN, "new", &[]);
    site.apply(&setup.release());
    let client = Client::new(&setup, &site, "client");
    client.git(&["init", "-q", "late"]).unwrap();
    for version in ["0", "2"] {
        let protocol = format!("protocol.version={version}");
        let url = client.url(ONE);
        for id in [&old, &new] {
            client
                .git(&["-C", "late", "-c", &protocol, "fetch", "-q", &url, id])
                .unwrap();
        }
    }
}

/// Real cargo takes a git dependency from a site, then its update.
#[test]
fn cargo_builds_a_git_dependency_from_a_site() {
    let Some(cargo) = std::env::var_os("CARGO") else {
        interop_skipped("cargo is not at hand ($CARGO is unset): the git dependency is skipped");
        return;
    };
    // cargo's own git (libgit2) takes the proxy and the CA from cargo's
    // configuration; `git` on the command line, which GitHub's runner
    // images choose through CARGO_NET_GIT_FETCH_WITH_CLI, from git's.
    cargo_git_dependency(&cargo, false);
    cargo_git_dependency(&cargo, true);
}

/// The run of [`cargo_builds_a_git_dependency_from_a_site`] with cargo's
/// own git, or with `git` on the command line when `cli`.
fn cargo_git_dependency(cargo: &std::ffi::OsStr, cli: bool) {
    let mut setup = Setup::new(if cli { "cargo-cli" } else { "cargo" });
    let manifest = "[package]\nname = \"one\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let library = |n: u32| format!("pub fn n() -> u32 {{ {n} }}\n");
    let release = |setup: &mut Setup, site: &Site, n: u32, parents: &[&str]| {
        let files = [("Cargo.toml", manifest), ("src/lib.rs", &library(n))];
        let id = setup.commit_files(ONE, MAIN, &files, parents);
        site.apply(&setup.release());
        id
    };
    let site = setup.site("site");
    let first = release(&mut setup, &site, 1, &[]);

    let work = setup.dir.join("work");
    fs::create_dir_all(work.join("src")).unwrap();
    fs::write(
        work.join("Cargo.toml"),
        format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\none = {{ git = \"https://{ONE}\", branch = \"main\" }}\n\n[workspace]\n"
        ),
    )
    .unwrap();
    fs::write(
        work.join("src/main.rs"),
        "fn main() { println!(\"{}\", one::n()) }\n",
    )
    .unwrap();
    let home = setup.dir.join("cargo-home");
    fs::create_dir_all(&home).unwrap();
    let run = |args: &[&str]| {
        let (address, _, _runtime) = super::setup::serve_site(&site.path);
        let proxy = super::serving::connect_proxy(address);
        fs::write(
            home.join("config.toml"),
            format!(
                "[http]\nproxy = \"http://{proxy}\"\ncainfo = {:?}\n",
                site.path.join(agm_site::site::CA_DIR).join("ca.pem")
            ),
        )
        .unwrap();
        let mut command = Command::new(cargo);
        command
            .args(args)
            .current_dir(&work)
            .env("CARGO_HOME", &home)
            .env("CARGO_NET_GIT_FETCH_WITH_CLI", cli.to_string())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        for name in [
            "CARGO_NET_OFFLINE",
            "CARGO_HTTP_PROXY",
            "CARGO_TARGET_DIR",
            "RUSTFLAGS",
            "GIT_SSL_CAINFO",
        ] {
            command.env_remove(name);
        }
        for name in ["https_proxy", "http_proxy", "all_proxy", "no_proxy"] {
            command.env_remove(name).env_remove(name.to_uppercase());
        }
        if cli {
            command.env("https_proxy", format!("http://{proxy}")).env(
                "GIT_SSL_CAINFO",
                site.path.join(agm_site::site::CA_DIR).join("ca.pem"),
            );
        }
        let output = command.output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{args:?}: {error}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    assert_eq!(run(&["run", "-q"]), "1");
    let locked = || fs::read_to_string(work.join("Cargo.lock")).unwrap();
    assert!(locked().contains(&first));
    let second = release(&mut setup, &site, 2, &[&first]);
    assert_eq!(run(&["run", "-q", "--locked"]), "1", "the lock holds");
    run(&["update", "-q"]);
    assert_eq!(run(&["run", "-q"]), "2");
    assert!(locked().contains(&second));
}

/// A web server over the static tree `current`, as a plain HTTP proxy, so
/// that the names need no certificate; it logs what it answers as
/// `web-config` has nginx log.
fn static_server(current: PathBuf, log: PathBuf) -> SocketAddr {
    use std::io::{BufRead as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut log = fs::File::create(log).unwrap();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut lines = std::io::BufReader::new(stream.try_clone().unwrap()).lines();
            let Some(Ok(request)) = lines.next() else {
                continue;
            };
            while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
            let target = request.split(' ').nth(1).unwrap();
            let (host, path) = target["http://".len()..].split_once('/').unwrap();
            let path = format!("/{}", path.split('?').next().unwrap());
            let (status, body, _) = super::serving::file_server(&current, host, &path);
            writeln!(
                log,
                "{host}:443 127.0.0.1 - - [19/Dec/2026:00:00:00 +0000] \"GET {path} HTTP/1.1\" {status} {} \"-\" \"git\"",
                body.len()
            )
            .unwrap();
            let _ = write!(
                stream,
                "HTTP/1.1 {status} x\r\nContent-Type: application/octet-stream\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
        }
    });
    address
}

/// G7: plain files are enough for git to clone, to follow a force-push and
/// to take a commit by id, and no ref of agm's own is listed.
#[test]
fn git_clones_from_the_static_tree_of_a_site() {
    use agm_site::static_tree::{Link, write};
    let mut setup = Setup::new("static");
    let up = setup.up(ONE);
    let first = git(&up, &["rev-parse", MAIN]).unwrap();
    git(&up, &["tag", "-a", "-m", "v1", "v1", MAIN]).unwrap();
    let lost = setup.commit(ONE, MAIN, "rewritten", &[&first]);
    let site = setup.site("site");
    site.apply(&setup.release());
    let to = setup.dir.join("www");
    write(&site.path, &to, Link::Hardlink, 2).unwrap();

    let work = setup.dir.join("work");
    fs::create_dir_all(&work).unwrap();
    let log = setup.dir.join("access.log");
    let proxy = format!(
        "http.proxy=http://{}",
        static_server(to.join("current"), log.clone())
    );
    let run = |args: &[&str]| {
        let mut all = vec!["-c", &proxy];
        all.extend(args);
        git(&work, &all)
    };
    let url = format!("http://{ONE}");
    for (url, name) in [(url.clone(), "plain"), (format!("{url}.git"), "dotgit")] {
        run(&["clone", "-q", &url, name]).unwrap();
        let clone = work.join(name);
        assert_eq!(git(&clone, &["rev-parse", "HEAD"]).unwrap(), lost);
        assert_eq!(git(&clone, &["symbolic-ref", "HEAD"]).unwrap(), MAIN);
        assert_eq!(git(&clone, &["rev-parse", "v1^{}"]).unwrap(), first);
        git(&clone, &["fsck", "--strict"]).unwrap();
    }
    // What git says upstream, peeled tags included, is what it says here.
    assert_eq!(
        run(&["ls-remote", &url]).unwrap(),
        git(&up, &["ls-remote", "."]).unwrap()
    );

    // The next release rewrites main; a new tag is followed by the fetch.
    let second = setup.commit(ONE, MAIN, "second", &[&first]);
    git(&up, &["tag", "-a", "-m", "v2", "v2", MAIN]).unwrap();
    site.apply(&setup.release());
    write(&site.path, &to, Link::Copy, 1).unwrap();
    run(&["-C", "plain", "fetch", "-q"]).unwrap();
    let clone = work.join("plain");
    assert_eq!(git(&clone, &["rev-parse", "origin/main"]).unwrap(), second);
    assert_eq!(git(&clone, &["rev-parse", "v2^{}"]).unwrap(), second);
    run(&["init", "-q", "late"]).unwrap();
    run(&["-C", "late", "fetch", "-q", &url, &lost]).unwrap();

    // What plain files cannot do, and what is not here.
    let error = run(&["clone", "-q", "--depth=1", &url, "shallow"]).unwrap_err();
    assert!(error.contains("does not support shallow"), "{error}");
    let error = run(&["ls-remote", "http://example.org/team/three"]).unwrap_err();
    assert!(error.contains("not found"), "{error}");
    agm_site::site::wishlist_from_log(&site.path, &log, None).unwrap();
    assert_eq!(
        fs::read_to_string(site.path.join("logs/wishlist.log")).unwrap(),
        "https://example.org/team/three\n"
    );
}

impl Setup {
    /// A file of the LFS servers: its pointer.
    fn lfs_file(&mut self, content: &str) -> String {
        let oid = Hash::of(content.as_bytes()).to_hex();
        self.lfs.insert(oid.clone(), content.into());
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
            content.len()
        )
    }
}

/// A proxy that sends every `CONNECT` to `port` of the loopback.
fn connect_proxy(port: u16) -> SocketAddr {
    use std::io::{Read as _, Write as _};
    use std::net::{Shutdown, TcpListener, TcpStream};
    fn copy(mut from: TcpStream, mut to: TcpStream) {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Write);
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") && client.read_exact(&mut byte).is_ok() {
                head.push(byte[0]);
            }
            if !head.starts_with(b"CONNECT ") {
                continue;
            }
            let site = TcpStream::connect(("127.0.0.1", port)).unwrap();
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .unwrap();
            let (up, down) = (client.try_clone().unwrap(), site.try_clone().unwrap());
            std::thread::spawn(move || copy(up, site));
            std::thread::spawn(move || copy(down, client));
        }
    });
    address
}

/// G8: the objects of the branches' files cross the gap, a real git-lfs
/// takes them, and what is not there is said object by object.
#[test]
fn git_lfs_pulls_from_a_site() {
    let has_lfs = Command::new("git-lfs").arg("version").output();
    if has_lfs.is_err() {
        interop_skipped("git-lfs is not installed: the LFS client test is skipped");
        return;
    }
    let mut setup = Setup::new("lfs");
    let old = setup.lfs_file("the old content");
    let first = setup.commit_files(ONE, MAIN, &[("big.bin", &old)], &[]);
    let up = setup.up(ONE);
    git(&up, &["tag", "v1", MAIN]).unwrap();
    let content = "stopped";
    let pointers = ["kept", content].map(|text| setup.lfs_file(text));
    let nowhere = setup.lfs_file("nobody has it");
    setup.lfs.remove(&Hash::of(b"nobody has it").to_hex());
    let attributes = "*.bin filter=lfs diff=lfs merge=lfs -text\n";
    setup.commit_files(
        ONE,
        MAIN,
        &[
            (".gitattributes", attributes),
            ("kept.bin", &pointers[0]),
            ("stopped.bin", &pointers[1]),
            ("nowhere.bin", &nowhere),
        ],
        &[&first],
    );
    let site = setup.site("site");
    let volume = setup.release();

    // One of them is damaged on the way, so the import leaves it out.
    let stopped = Hash::of(content.as_bytes());
    let mut damaged = 0;
    for path in files_below(&volume) {
        let mut bytes = fs::read(&path).unwrap();
        let at = bytes
            .windows(content.len())
            .position(|part| part == content.as_bytes());
        if let Some(at) = at {
            bytes[at] ^= 1;
            fs::write(&path, bytes).unwrap();
            damaged += 1;
        }
    }
    assert_eq!(damaged, 1, "the object travels as it is");
    let (status, _) = site.import(&volume);
    assert_eq!(status, "applied");
    assert_eq!(site.state().missing, [stopped]);

    // The online store repairs one, and the collector keeps them.
    let kept = Hash::of(b"kept");
    setup.online.store.remove(&kept).unwrap();
    let engine = Engine::new(LfsUpstream(&setup.lfs)).unwrap();
    let report = agm_online::verify::verify(&setup.online, &engine).unwrap();
    assert_eq!((report.repaired, report.problems), (vec![kept], vec![]));
    agm_online::gc::gc(&setup.online, "2027-12-20T00:00:00Z".parse().unwrap()).unwrap();
    assert!(setup.online.store.contains(&kept).unwrap());
    // Neither the signed URLs nor their headers are kept anywhere.
    for path in files_below(&setup.online.dir) {
        let bytes = fs::read(&path).unwrap();
        let leaked = bytes.windows(6).any(|part| part == b"secret");
        assert!(!leaked, "{}", path.display());
    }

    let client = Client::new(&setup, &site, "client");
    // git-lfs takes a proxy, where git has its own way to name an address.
    let proxy = format!("http.proxy=http://{}", connect_proxy(client.address.port()));
    let lfs = |args: &[&str]| {
        let mut all = vec!["-c", &proxy, "-c", "lfs.transfer.maxretries=1"];
        all.extend(args);
        client.git(&all)
    };
    lfs(&["clone", "-q", &client.url(ONE), "work"]).unwrap();
    let file = |name: &str| fs::read_to_string(client.dir.join("work").join(name)).unwrap();
    assert!(file("kept.bin").starts_with("version "));
    lfs(&["-C", "work", "lfs", "install", "--local", "--skip-smudge"]).unwrap();
    lfs(&["-C", "work", "lfs", "pull", "--include=kept.bin"]).unwrap();
    assert_eq!(file("kept.bin"), "kept");
    // The others fail, each with its reason, and do not stop the rest.
    let error = lfs(&["-C", "work", "lfs", "pull"]).unwrap_err();
    assert!(error.contains("blocked in transfer"), "{error}");
    assert!(error.contains("not mirrored"), "{error}");
    // `tips` leaves the history out, the tag here included.
    let old = format!(
        "{}/info/lfs/objects/{}",
        client.url(&format!("{ONE}.git")),
        Hash::of(b"the old content")
    );
    assert!(client.curl(&[&old]).starts_with("HTTP/2 404"));
    let gone = old.replace(&Hash::of(b"the old content").to_hex(), &stopped.to_hex());
    assert!(client.curl(&[&gone]).starts_with("HTTP/2 410"));
    drop(client);
    site.healthy();

    // An intact copy of the volume fills the hole.
    fs::remove_dir_all(&volume).unwrap();
    site.import(&setup.seed());
}

/// G9: the files of a repo, at its forge's raw URLs, by every form of ref.
#[test]
fn raw_files_come_from_the_repositories() {
    let mut setup = Setup::new("raw");
    let pointer = setup.lfs_file("the real content");
    let first = setup.commit_files(
        ONE,
        MAIN,
        &[("docs/a b.txt", "first\n"), ("big.bin", &pointer)],
        &[],
    );
    let up = setup.up(ONE);
    git(&up, &["tag", "-a", "-m", "v1", "v1", MAIN]).unwrap();
    // A tag wins over a branch of its name.
    setup.commit(ONE, "refs/heads/v1", "not this", &[]);
    setup.commit_files(
        ONE,
        "refs/heads/topic/x",
        &[("docs/a b.txt", "topic\n")],
        &[],
    );
    let gone = setup.commit(ONE, "refs/heads/gone", "gone", &[]);
    let site = setup.site("site");
    site.apply(&setup.release());
    let second = [("docs/a b.txt", "second\n"), ("big.bin", &*pointer)];
    setup.commit_files(ONE, MAIN, &second, &[&first]);
    git(&up, &["update-ref", "-d", "refs/heads/gone"]).unwrap();
    site.apply(&setup.release());

    let client = Client::new(&setup, &site, "client");
    let raw = |rest: &str, args: &[&str]| {
        let url = format!("{}/-/raw/{rest}", client.url(ONE));
        let mut all = args.to_vec();
        all.push(&url);
        let answer = client.curl(&all);
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        (head.to_string(), body.to_string())
    };
    let file = "docs/a%20b.txt";
    for (name, expected) in [
        ("main", "second\n"),
        ("HEAD", "second\n"),
        ("refs/heads/main", "second\n"),
        ("v1", "first\n"),
        ("refs/tags/v1", "first\n"),
        ("topic/x", "topic\n"),
        (&first, "first\n"),
        (&first[..9], "first\n"),
    ] {
        let (head, body) = raw(&format!("{name}/{file}"), &[]);
        assert!(head.starts_with("HTTP/2 200"), "{name}: {head}");
        assert_eq!(body, expected, "{name}");
        assert!(head.contains("text/plain; charset=utf-8"), "{head}");
        assert!(head.contains("sandbox"), "{head}");
    }
    // What a pointer names, as GitLab does.
    assert_eq!(raw("v1/big.bin", &[]).1, "the real content");
    // Part of a file, its headers alone, and one that has not changed.
    let main = format!("main/{file}");
    let (head, body) = raw(&main, &["-r", "2-4"]);
    assert!(head.starts_with("HTTP/2 206"), "{head}");
    assert_eq!(body, "con");
    let (head, body) = raw(&main, &["-I"]);
    assert!(head.contains("content-length: 7"), "{head}");
    assert_eq!(body, "");
    let etag = head
        .lines()
        .find_map(|line| line.strip_prefix("etag: "))
        .unwrap();
    let (head, _) = raw(&main, &["-H", &format!("If-None-Match: {etag}")]);
    assert!(head.starts_with("HTTP/2 304"), "{head}");
    // No such file, a directory, a branch upstream deleted, a kept ref, an
    // expression of git's, and a write.
    let kept = git(&site.repo(ONE), &["for-each-ref", "refs/agm/kept"]).unwrap();
    let kept = kept.lines().next().unwrap().split_whitespace().last();
    for path in [
        "main/docs/none",
        "main/docs",
        "gone/file",
        &format!("{}/{file}", kept.unwrap()),
        &format!("main~1/{file}"),
        "main",
    ] {
        let (head, _) = raw(path, &[]);
        assert!(head.starts_with("HTTP/2 404"), "{path}: {head}");
    }
    // But its commit is kept with the last release, as on the forges.
    assert_eq!(raw(&format!("{gone}/file"), &[]).1, "gone");
    let (head, _) = raw(&main, &["-X", "POST"]);
    assert!(head.starts_with("HTTP/2 405"), "{head}");
}

/// G11: the objects of a repo whose `.lfsconfig` names another server come
/// from there, and the site answers in that server's name.
#[test]
fn git_lfs_follows_a_repo_to_its_lfs_server() {
    if Command::new("git-lfs").arg("version").output().is_err() {
        interop_skipped("git-lfs is not installed: the LFS server test is skipped");
        return;
    }
    let mut setup = Setup::new("lfsserver");
    let text = fs::read_to_string(setup.online.dir.join(CONFIG_FILE)).unwrap();
    let allowed = "kind = \"git\"\nlfs_servers = [\"lfs.example.net\"]\n";
    let text = text.replace("kind = \"git\"\n", allowed);
    setup.online.config = agm_online::Config::parse(&text).unwrap();

    let pointer = setup.lfs_file("from elsewhere");
    let files = [
        (
            ".gitattributes",
            "*.bin filter=lfs diff=lfs merge=lfs -text\n",
        ),
        (
            ".lfsconfig",
            "[lfs]\n\turl = https://lfs.example.net/team\n\tlocksverify = false\n",
        ),
        ("a.bin", &*pointer),
    ];
    // Two repos with one server and one object: a fork and its origin.
    for repo in [ONE, TWO] {
        setup.commit_files(repo, MAIN, &files, &[]);
    }
    let site = setup.site("site");
    site.apply(&setup.release());
    let client = Client::new(&setup, &site, "client");
    let proxy = format!("http.proxy=http://{}", connect_proxy(client.address.port()));
    let lfs = |args: &[&str]| {
        let mut all = vec!["-c", &proxy, "-c", "lfs.transfer.maxretries=1"];
        all.extend(args);
        client.git(&all)
    };
    for (repo, work) in [(ONE, "one"), (TWO, "two")] {
        lfs(&["clone", "-q", &client.url(repo), work]).unwrap();
        lfs(&["-C", work, "lfs", "install", "--local", "--skip-smudge"]).unwrap();
        lfs(&["-C", work, "lfs", "pull"]).unwrap();
        let file = client.dir.join(work).join("a.bin");
        assert_eq!(fs::read_to_string(file).unwrap(), "from elsewhere");
    }
    // The raw URL finds it there too.
    let raw = format!("{}/-/raw/main/a.bin", client.url(ONE));
    assert!(client.curl(&[&raw]).ends_with("\r\n\r\nfrom elsewhere"));
}
