//! Git smart HTTP, read-only, through the system's `git http-backend`
//! (protocol §12, DESIGN §8.1).
//!
//! A [`GitBackend`] knows the git repos of the live snapshots and where
//! their bare repositories are. The server asks it first: a request that has
//! the form of a git client's, `…/info/refs?service=…` or
//! `…/git-upload-pack`, is answered here, any other by the snapshots.
//!
//! `git http-backend` is a CGI program: it gets the request in its
//! environment and on its input, and writes headers and a body. Its settings
//! are given on its command line, so that nothing in a bare repository
//! decides what is served.
//!
//! **Bounds:** at most [`MAX_RUNNING`] requests run `git` at a time, and
//! others wait [`WAIT_FOR_SLOT`] for their turn; a request body is at most
//! [`MAX_BODY`] bytes and may not stall for [`STALL`]; nor may a client that
//! reads an answer. Dropping git's pipes is what ends it: it dies at its
//! next read or write, and it writes a keep-alive every few seconds.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use agm_src_git::process;
use bytes::Bytes;
use hyper::body::{Body as _, Incoming};
use hyper::{Request, StatusCode};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use crate::RequestedPath;
use crate::lfs::Servers;
use crate::raw::{self, Found, Wanted};

/// How many requests run `git` at once: one clone of a large repository
/// takes a core and up to a few GB of memory.
const MAX_RUNNING: usize = 16;

/// How long a request waits for its turn before `503`.
const WAIT_FOR_SLOT: Duration = Duration::from_secs(30);

/// How long a client may send or take nothing.
pub(crate) const STALL: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 120 });

/// The largest request body: what a client wants and has, about 50 bytes a
/// commit, compressed by git beyond 1 KiB.
const MAX_BODY: u64 = 64 << 20;

/// The headers of a CGI answer: git writes under ten short ones.
const MAX_HEADERS: u64 = 16 << 10;

/// How much of git's messages is reported.
const MAX_MESSAGE: u64 = 4 << 10;

/// The size of one chunk of an answer, and how many may wait.
const CHUNK: usize = 64 << 10;
const CHUNKS: usize = 4;

/// The git repos a site serves.
#[derive(Debug)]
pub struct GitBackend {
    /// The directory of the bare repositories, `<host>/<path>.git`.
    top: PathBuf,
    /// The repos of the live snapshots: the name a client may write, in
    /// lower case, to the repo's own. GitHub and GitLab ignore case
    /// (`docs/refs/git.md` §2).
    repos: BTreeMap<String, String>,
    /// The hosts of those repos.
    hosts: BTreeSet<String>,
    slots: Arc<Semaphore>,
}

/// What a git client asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Call {
    /// The refs of this repo, or, with protocol v2, what the server can do.
    Refs(String),
    /// Objects of this repo.
    Pack(String),
    /// A push, or a fetch over dumb HTTP: `403`.
    Refused,
    /// The LFS objects of one of these servers (G8, G11): the batch API.
    Batch(Servers),
    /// What the batch API does not do, such as locks: `404`, which tells
    /// git-lfs that the server has no such thing.
    NoSuchApi,
    /// A git client's request with another method: `405`, allowing this one.
    Method(&'static str),
    /// A repo of a mirrored host that is not mirrored: the path to put on
    /// the wishlist.
    Unknown(String),
}

/// What [`GitBackend::run`] answers.
pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) headers: Vec<(String, String)>,
    /// The body, until the sender is dropped.
    pub(crate) body: mpsc::Receiver<io::Result<Bytes>>,
}

/// Why `git` gave no answer.
#[derive(Debug)]
pub(crate) enum Failure {
    /// Every slot stayed taken: `503`.
    Busy,
    /// It could not be run, or wrote no answer: `500`.
    Broken(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => write!(f, "{MAX_RUNNING} git requests are running"),
            Self::Broken(message) => write!(f, "git: {message}"),
        }
    }
}

impl GitBackend {
    /// A backend for `repos`, `<host>/<path>`, whose bare repositories are
    /// below `top`.
    pub fn new(top: PathBuf, repos: impl IntoIterator<Item = String>) -> Self {
        let repos: BTreeMap<String, String> = repos
            .into_iter()
            .map(|repo| (repo.to_ascii_lowercase(), repo))
            .collect();
        let hosts = repos
            .keys()
            .filter_map(|repo| repo.split_once('/'))
            .map(|(host, _)| host.to_string())
            .collect();
        Self {
            top,
            repos,
            hosts,
            slots: Arc::new(Semaphore::new(MAX_RUNNING)),
        }
    }

    /// The hosts of GitHub's single files, when a repo of GitHub is here.
    pub(crate) fn file_hosts(&self) -> impl Iterator<Item = &'static str> {
        raw::file_hosts(self.repos.values())
    }

    /// The single file of a mirrored repo that the URL asks for, if it has
    /// the form of one (G9).
    pub(crate) fn file(&self, host: &str, path: &str) -> Option<Wanted> {
        let names = RequestedPath::parse(path).filter(|path| !path.directory_url)?;
        let mut wanted = Wanted::parse(host, &names.segments)?;
        let repo = self.repos.get(&wanted.repo.to_ascii_lowercase())?;
        wanted.repo.clone_from(repo);
        Some(wanted)
    }

    /// Find and open `wanted`.
    pub(crate) async fn open(&self, wanted: Wanted) -> Result<Found, Failure> {
        let slot = self.slot().await?;
        let top = self.top.clone();
        let found = tokio::task::spawn_blocking(move || {
            let dir = top.join(format!("{}.git", wanted.repo));
            let git = || {
                let mut git = process::command(&top);
                git.args(["-c", "safe.directory=*", "--git-dir"]).arg(&dir);
                git
            };
            raw::find(&git, &wanted, slot)
        });
        found
            .await
            .map_err(|error| Failure::Broken(error.to_string()))?
            .map_err(Failure::Broken)
    }

    /// A turn to run git.
    async fn slot(&self) -> Result<OwnedSemaphorePermit, Failure> {
        let slots = Arc::clone(&self.slots);
        tokio::time::timeout(WAIT_FOR_SLOT, slots.acquire_owned())
            .await
            .map_err(|_| Failure::Busy)?
            .map_err(|_| Failure::Busy)
    }

    /// What a request asks of git, or `None` when it is not a git client's
    /// or is for a host without git repos.
    #[must_use]
    pub fn call(&self, method: &str, host: &str, path: &str, query: Option<&str>) -> Option<Call> {
        let host = host.to_ascii_lowercase();
        // An LFS server may be on any host, and is no repo's (G11).
        if method == "POST"
            && let Some(server) = path.strip_suffix("/objects/batch")
        {
            return Some(Call::Batch(self.servers(&host, server)));
        }
        if !self.hosts.contains(&host) {
            return None;
        }
        // A mirrored name has no character to escape (protocol §3.4).
        let path = path.strip_prefix('/')?;
        if let Some((repo, api)) = path.split_once("/info/lfs/") {
            // An object is a file of the snapshot.
            if api.starts_with("objects/") && api != "objects/batch" {
                return None;
            }
            return Some(match self.known(&host, repo) {
                Err(unknown) => unknown,
                Ok(_) if api != "objects/batch" => Call::NoSuchApi,
                Ok(_) => Call::Method("POST"),
            });
        }
        let (repo, wanted) = if let Some(repo) = path.strip_suffix("/info/refs") {
            let service = query
                .unwrap_or_default()
                .split('&')
                .find_map(|pair| pair.strip_prefix("service="));
            (repo, service == Some("git-upload-pack"))
        } else if let Some(repo) = path.strip_suffix("/git-upload-pack") {
            (repo, true)
        } else {
            (path.strip_suffix("/git-receive-pack")?, false)
        };
        let found = match self.known(&host, repo) {
            Ok(found) => found,
            Err(unknown) => return Some(unknown),
        };
        let refs = path.ends_with("/info/refs");
        let allowed = if refs { "GET" } else { "POST" };
        Some(if !wanted {
            Call::Refused
        } else if method != allowed {
            Call::Method(allowed)
        } else if refs {
            Call::Refs(found)
        } else {
            Call::Pack(found)
        })
    }

    /// The LFS server whose URL path on `host` is `path`.
    fn servers(&self, host: &str, path: &str) -> Servers {
        let asked = format!("{host}{path}");
        let repo = path.strip_suffix("/info/lfs");
        match repo.map(|repo| self.known(host, repo.trim_start_matches('/'))) {
            Some(Ok(repo)) => {
                let mut names = vec![agm_src_git::lfs::default_server(&repo)];
                // Another repo may name it in another form.
                if names[0] != asked {
                    names.push(asked);
                }
                Servers {
                    names,
                    unknown: None,
                }
            }
            Some(Err(Call::Unknown(repo))) => Servers {
                names: vec![asked],
                unknown: Some(repo),
            },
            _ => Servers {
                names: vec![asked],
                unknown: Some(format!("{path}/objects/batch")),
            },
        }
    }

    /// The mirrored repo that a client calls `repo`, with or without `.git`,
    /// or the answer when there is none.
    fn known(&self, host: &str, repo: &str) -> Result<String, Call> {
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        self.repos
            .get(&format!("{host}/{repo}").to_ascii_lowercase())
            .cloned()
            .ok_or_else(|| Call::Unknown(format!("/{repo}")))
    }

    /// What a `404` of a static tree for `path` says is not mirrored: the
    /// repo for a git client's first request, nothing for a request below a
    /// mirrored repo, which over "dumb" HTTP asks for loose objects before
    /// packs, and otherwise the path itself.
    #[must_use]
    pub fn missed(&self, host: &str, path: &str) -> Option<String> {
        match self.call("GET", host, path, Some("service=git-upload-pack")) {
            Some(Call::Unknown(repo)) => return Some(repo),
            Some(_) => return None,
            None => {}
        }
        let inside = path.match_indices("/objects/").any(|(at, _)| {
            let repo = path[..at].strip_suffix(".git").unwrap_or(&path[..at]);
            self.repos
                .contains_key(&format!("{host}{repo}").to_ascii_lowercase())
        });
        (!inside).then(|| path.to_string())
    }

    /// The `git http-backend` process for `request` on `repo`: its refs, or
    /// its objects when `pack`.
    fn command(&self, repo: &str, pack: bool, request: &Request<Incoming>) -> Command {
        let header = |name: &str| {
            let value = request.headers().get(name)?.to_str().ok()?;
            (!value.is_empty()).then(|| value.to_string())
        };
        let mut git = process::command(&self.top);
        for setting in [
            // The kept refs are for `git gc`, not for clients.
            "transfer.hideRefs=refs/agm",
            "http.getanyfile=false",
            "http.receivepack=false",
            // As GitHub does (`docs/refs/git.md` §3).
            "uploadpack.allowAnySHA1InWant=true",
            "uploadpack.allowFilter=true",
            // Reading may use the indexes a collection wrote.
            "pack.useBitmaps=true",
            "core.commitGraph=true",
            // The directory is agm's, whoever runs the server.
            "safe.directory=*",
        ] {
            git.arg("-c").arg(setting);
        }
        git.arg("http-backend")
            .env("GIT_PROJECT_ROOT", &self.top)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("SERVER_PROTOCOL", "HTTP/1.1");
        for name in [
            "REMOTE_USER",
            "REMOTE_ADDR",
            "CONTENT_LENGTH",
            "PATH_TRANSLATED",
        ] {
            git.env_remove(name);
        }
        if pack {
            git.env("REQUEST_METHOD", "POST")
                .env("PATH_INFO", format!("/{repo}.git/git-upload-pack"))
                .env("QUERY_STRING", "")
                .env("CONTENT_TYPE", header("content-type").unwrap_or_default());
            match header("content-encoding") {
                Some(encoding) => git.env("HTTP_CONTENT_ENCODING", encoding),
                None => git.env_remove("HTTP_CONTENT_ENCODING"),
            };
        } else {
            git.env("REQUEST_METHOD", "GET")
                .env("PATH_INFO", format!("/{repo}.git/info/refs"))
                .env("QUERY_STRING", "service=git-upload-pack")
                .env_remove("CONTENT_TYPE")
                .env_remove("HTTP_CONTENT_ENCODING");
        }
        // `version=2`, and nothing that is not such a list.
        if let Some(protocol) = header("git-protocol")
            && protocol.len() <= 64
            && protocol
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"=:.-".contains(&byte))
        {
            git.env("GIT_PROTOCOL", protocol);
        }
        git
    }

    /// Answer a fetch of `repo`.
    pub(crate) async fn run(
        &self,
        repo: &str,
        pack: bool,
        request: Request<Incoming>,
    ) -> Result<Answer, Failure> {
        let slot = self.slot().await?;
        let mut child = self
            .command(repo, pack, &request)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| Failure::Broken(error.to_string()))?;
        let stdin = child.stdin.take();
        let (input, received) = mpsc::channel(CHUNKS);
        tokio::task::spawn_blocking(move || feed(stdin, received));
        tokio::spawn(receive(request, input));
        let (head, answered) = oneshot::channel();
        let (output, body) = mpsc::channel(CHUNKS);
        let name = repo.to_string();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || relay(child, &name, head, &output, &runtime, slot));
        match answered.await {
            Ok(Ok((status, headers))) => Ok(Answer {
                status,
                headers,
                body,
            }),
            Ok(Err(message)) => Err(Failure::Broken(message)),
            Err(_) => Err(Failure::Broken("no answer".to_string())),
        }
    }
}

/// Pass the body of `request` to `input`. One that fails, stalls or is too
/// large ends early, and git then refuses what it got.
async fn receive(request: Request<Incoming>, input: mpsc::Sender<Bytes>) {
    let mut body = request.into_body();
    let mut total = 0u64;
    loop {
        let next = std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx));
        let Ok(Some(Ok(frame))) = tokio::time::timeout(STALL, next).await else {
            return;
        };
        let Ok(bytes) = frame.into_data() else {
            continue;
        };
        total += bytes.len() as u64;
        if total > MAX_BODY || input.send(bytes).await.is_err() {
            return;
        }
    }
}

/// Write what `input` gives to git, and close its input at the end. A git
/// that stopped reading says why by its answer.
fn feed(stdin: Option<impl Write>, mut input: mpsc::Receiver<Bytes>) {
    let Some(mut stdin) = stdin else { return };
    while let Some(bytes) = input.blocking_recv() {
        if stdin.write_all(&bytes).is_err() {
            return;
        }
    }
}

/// The status and headers of an answer, or why there is none.
type Head = Result<(StatusCode, Vec<(String, String)>), String>;

/// Pass what `child` writes to `head` and `output`, then wait for it. It
/// holds its slot until it has ended.
fn relay(
    mut child: Child,
    repo: &str,
    head: oneshot::Sender<Head>,
    output: &mpsc::Sender<io::Result<Bytes>>,
    runtime: &tokio::runtime::Handle,
    slot: OwnedSemaphorePermit,
) {
    let messages = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            let _ = (&mut stderr).take(MAX_MESSAGE).read_to_end(&mut kept);
            let _ = io::copy(&mut stderr, &mut io::sink());
            process::message_of(&kept)
        })
    });
    // Whether nobody takes the rest.
    let mut left = false;
    if let Some(stdout) = child.stdout.take() {
        let mut stdout = BufReader::with_capacity(CHUNK, stdout);
        let parsed = read_head(&mut stdout);
        left = parsed.is_err();
        let _ = head.send(parsed);
        while !left {
            let chunk = match stdout.fill_buf() {
                Ok([]) => break,
                Ok(bytes) => Ok(Bytes::copy_from_slice(bytes)),
                Err(error) => Err(error),
            };
            let size = chunk.as_ref().map_or(0, Bytes::len);
            let sent = runtime.block_on(output.send_timeout(chunk, STALL));
            if sent.is_err() || size == 0 {
                // The client is gone, or takes nothing.
                left = true;
            }
            stdout.consume(size);
        }
        // `stdout` closes here: what still writes to it ends.
    }
    if left {
        let _ = child.kill();
    }
    let status = child.wait();
    let message = messages
        .and_then(|thread| thread.join().ok())
        .unwrap_or_default();
    // A client that leaves is not a failure, and git tells the client of
    // its own errors within the answer.
    if !left && !status.as_ref().is_ok_and(std::process::ExitStatus::success) {
        eprintln!("agm-serve: git http-backend for {repo}: {message}");
    }
    drop(slot);
}

/// The status and headers at the start of a CGI answer (RFC 3875 §6).
fn read_head(stdout: &mut impl BufRead) -> Head {
    let mut status = StatusCode::OK;
    let mut headers = Vec::new();
    let mut lines = stdout.take(MAX_HEADERS);
    loop {
        let mut line = String::new();
        lines
            .read_line(&mut line)
            .map_err(|error| error.to_string())?;
        let Some(text) = line.strip_suffix('\n') else {
            return Err("no complete headers".to_string());
        };
        let text = text.strip_suffix('\r').unwrap_or(text);
        if text.is_empty() {
            return Ok((status, headers));
        }
        let Some((name, value)) = text.split_once(':') else {
            return Err("a header without a name".to_string());
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("status") {
            status = value
                .get(..3)
                .and_then(|code| code.parse().ok())
                .ok_or("an invalid status")?;
        } else {
            headers.push((name.to_ascii_lowercase(), value.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_of_git_clients_are_told_from_others() {
        let backend = GitBackend::new(
            PathBuf::from("/nowhere"),
            ["github.com/BurntSushi/memchr", "gitlab.com/a/b/c"].map(str::to_string),
        );
        let refs = Some("service=git-upload-pack");
        let memchr = || "github.com/BurntSushi/memchr".to_string();
        let get = |host: &str, path: &str, query| backend.call("GET", host, path, query);
        for path in [
            "/BurntSushi/memchr/info/refs",
            "/BurntSushi/memchr.git/info/refs",
            "/burntsushi/MEMCHR.git/info/refs",
        ] {
            assert_eq!(get("github.com", path, refs), Some(Call::Refs(memchr())));
        }
        assert_eq!(
            get("gitlab.com", "/a/b/c.git/info/refs", refs),
            Some(Call::Refs("gitlab.com/a/b/c".to_string()))
        );
        let pack = "/BurntSushi/memchr.git/git-upload-pack";
        let post = |path: &str| backend.call("POST", "github.com", path, None);
        assert_eq!(post(pack), Some(Call::Pack(memchr())));
        assert_eq!(get("github.com", pack, None), Some(Call::Method("POST")));
        assert_eq!(
            backend.call("HEAD", "github.com", "/BurntSushi/memchr/info/refs", refs),
            Some(Call::Method("GET"))
        );
        // A push, and dumb HTTP.
        let path = "/BurntSushi/memchr/info/refs";
        for query in [Some("service=git-receive-pack"), Some("x=1"), None] {
            assert_eq!(get("github.com", path, query), Some(Call::Refused));
        }
        assert_eq!(
            post("/BurntSushi/memchr/git-receive-pack"),
            Some(Call::Refused)
        );
        // Git LFS: an object is a file, not a call.
        let batch = "/burntsushi/MEMCHR/info/lfs/objects/batch";
        let servers = |names: &[&str], unknown: Option<&str>| {
            Some(Call::Batch(Servers {
                names: names.iter().map(ToString::to_string).collect(),
                unknown: unknown.map(str::to_string),
            }))
        };
        let own = "github.com/BurntSushi/memchr.git/info/lfs";
        assert_eq!(
            post(batch),
            servers(&[own, "github.com/burntsushi/MEMCHR/info/lfs"], None)
        );
        assert_eq!(
            post("/BurntSushi/memchr.git/info/lfs/objects/batch"),
            servers(&[own], None)
        );
        // A server that no repo here has: its objects may be.
        let elsewhere = |path: &str| backend.call("POST", "lfs.example.org", path, None);
        assert_eq!(
            elsewhere("/team/objects/batch"),
            servers(&["lfs.example.org/team"], Some("/team/objects/batch"))
        );
        assert_eq!(
            elsewhere("/objects/batch"),
            servers(&["lfs.example.org"], Some("/objects/batch"))
        );
        assert_eq!(elsewhere("/team/locks/verify"), None);
        assert_eq!(
            post("/BurntSushi/memchr.git/info/lfs/locks/verify"),
            Some(Call::NoSuchApi)
        );
        assert_eq!(
            post("/o/r.git/info/lfs/objects/batch"),
            servers(&["github.com/o/r.git/info/lfs"], Some("/o/r"))
        );
        assert_eq!(get("github.com", batch, refs), Some(Call::Method("POST")));
        let object = "/BurntSushi/memchr.git/info/lfs/objects/00";
        assert_eq!(get("github.com", object, refs), None);
        // Not mirrored, wherever the name leads.
        for (path, wish) in [
            ("/o/r.git/info/refs", "/o/r"),
            ("/../../etc/info/refs", "/../../etc"),
            ("/BurntSushi/memchr/x/info/refs", "/BurntSushi/memchr/x"),
        ] {
            assert_eq!(
                get("github.com", path, refs),
                Some(Call::Unknown(wish.to_string()))
            );
        }
        // Not git's.
        assert_eq!(get("github.com", "/o/r/releases/download/v1/x", None), None);
        assert_eq!(get("static.crates.io", path, refs), None);
    }

    /// A client that takes nothing more costs its process and its slot only
    /// for a while.
    #[tokio::test]
    async fn a_client_that_stops_reading_ends_the_process() {
        let child = Command::new("sh")
            .args(["-c", "printf 'A: b\\r\\n\\r\\n'; exec yes"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let slots = Arc::new(Semaphore::new(1));
        let slot = Arc::clone(&slots).try_acquire_owned().unwrap();
        let (head, answered) = oneshot::channel();
        let (output, mut body) = mpsc::channel(CHUNKS);
        let runtime = tokio::runtime::Handle::current();
        let relayed = tokio::task::spawn_blocking(move || {
            relay(child, "r", head, &output, &runtime, slot);
        });
        assert!(answered.await.unwrap().is_ok());
        assert!(body.recv().await.unwrap().is_ok());
        assert_eq!(slots.available_permits(), 0);
        tokio::time::timeout(STALL * 20, relayed)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn a_static_trees_404_names_the_repo_that_is_missing() {
        let git = GitBackend::new(PathBuf::from("/git"), ["github.com/o/r".to_string()]);
        for (path, missed) in [
            ("/o/other.git/info/refs", Some("/o/other")),
            ("/o/r/info/refs", None),
            ("/o/r/objects/ab/cd", None),
            ("/O/r.git/objects/info/http-alternates", None),
            ("/o/other/objects/ab/cd", Some("/o/other/objects/ab/cd")),
            (
                "/o/r/releases/download/1/x",
                Some("/o/r/releases/download/1/x"),
            ),
        ] {
            assert_eq!(git.missed("github.com", path).as_deref(), missed, "{path}");
        }
        assert_eq!(
            git.missed("other.org", "/a/info/refs").as_deref(),
            Some("/a/info/refs")
        );
    }

    #[test]
    fn cgi_answers_are_split_strictly() {
        let mut answer: &[u8] = b"Status: 404 Not Found\r\nContent-Type: a/b\r\n\r\nbody";
        let (status, headers) = read_head(&mut answer).unwrap();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(headers, [("content-type".to_string(), "a/b".to_string())]);
        assert_eq!(answer, b"body");
        for bad in ["", "A: b\r\n", "nothing\r\n\r\n", "Status: x\r\n\r\n"] {
            assert!(read_head(&mut bad.as_bytes()).is_err(), "{bad:?}");
        }
        let long = format!("A: {}\r\n\r\n", "x".repeat(20 << 10));
        assert!(read_head(&mut long.as_bytes()).is_err());
    }
}
