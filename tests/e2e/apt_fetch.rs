//! Offline loopback boundary tests for the pinned apt fixture fetch helper.
//! No snapshot host is contacted: a local HTTP server supplies failures,
//! redirects and small bodies, and a shell harness sources `fetch-lib.sh`.

use std::io::{Read as _, Write as _};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;

/// A small sequential HTTP server that can be stopped without an external
/// process. `hits` counts request lines, including both legs of a redirect.
struct Loopback {
    address: SocketAddr,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Loopback {
    fn new() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let hits = Arc::clone(&hits);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        // `Drop`'s wake-up connection is not a request.
                        Ok(_) if stop.load(Ordering::Relaxed) => break,
                        Ok((mut stream, _)) => {
                            hits.fetch_add(1, Ordering::Relaxed);
                            // A client that closed first (curl after a
                            // redirect or a failure) is not the server's
                            // failure (R96).
                            let _ = answer(&mut stream);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            address,
            hits,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

/// Answer one request and close the connection, as curl's direct loopback
/// requests expect. Paths are deliberately tiny and fixed by the test.
fn answer(stream: &mut std::net::TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") && request.len() < 8192 {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => request.extend_from_slice(&buffer[..read]),
        }
    }
    let request = String::from_utf8_lossy(&request);
    let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let (status, headers, body) = match path {
        "/fail" => ("404 Not Found", "", &b"no\n"[..]),
        "/redirect" => ("302 Found", "Location: /final\r\n", &b""[..]),
        "/final" => ("200 OK", "", &b"abc"[..]),
        _ => ("500 Unexpected Path", "", &b"bad path\n"[..]),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

/// A shell harness and its metadata log, in a directory removed on drop.
struct Harness {
    dir: agm_testutil::TestDir,
    script: PathBuf,
    library: PathBuf,
    log: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let dir = agm_testutil::TestDir::new("e2e-apt-fetch-lib");
        let script = dir.path().join("harness.sh");
        let library = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("crates/agm-src-apt/tests/fixtures/fetch-lib.sh");
        let log = dir.path().join("fetch.log");
        fs::write(
            &script,
            "#!/bin/sh\nset -eu\nlog=$1\nmax_bytes=$2\nmax_requests=$3\nmode=$4\n\
             . \"$FETCH_LIB\"\nshift 4\n\"$mode\" \"$@\"\n",
        )
        .unwrap();
        Self {
            dir,
            script,
            library,
            log,
        }
    }

    fn reset_log(&self) {
        fs::write(&self.log, "").unwrap();
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "shell arguments mirror the helper interface"
    )]
    fn run(
        &self,
        mode: &str,
        max_bytes: u64,
        max_requests: u64,
        args: &[&str],
    ) -> std::process::Output {
        let mut command = std::process::Command::new("sh");
        command
            .arg(&self.script)
            .arg(&self.log)
            .arg(max_bytes.to_string())
            .arg(max_requests.to_string())
            .arg(mode)
            .args(args)
            .env("FETCH_LIB", &self.library)
            .current_dir(self.dir.path());
        for name in [
            "http_proxy",
            "https_proxy",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "all_proxy",
            "ALL_PROXY",
            "no_proxy",
            "NO_PROXY",
        ] {
            command.env_remove(name);
        }
        command.output().unwrap()
    }

    fn rows(&self) -> Vec<Vec<String>> {
        fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .map(|line| {
                line.split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

/// Both streams of a shell result, for assertion failures.
fn said(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The L3 byte report must use the full cache path; the basename is only for
/// parsing the version. This static check needs no network or live L3 run.
#[test]
fn refcheck_apt_counts_the_full_hello_deb_path() {
    let script =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/refcheck-apt.sh"))
            .unwrap();
    assert!(script.contains("HELLO_DEB=${HELLO_DEBS[0]##*/}"));
    assert!(script.contains("HELLO_BYTES=$(wc -c < \"${HELLO_DEBS[0]}\""));
    assert!(!script.contains("HELLO_BYTES=$(wc -c < \"$HELLO_DEB\""));
}

#[test]
fn fetch_script_records_failure_redirect_tripwire_and_warm_cache() {
    for tool in ["sh", "curl"] {
        if std::process::Command::new(tool)
            .arg("--version")
            .output()
            .is_err()
        {
            interop_skipped(&format!(
                "{tool} is not installed: the offline fetch-helper test is skipped"
            ));
            return;
        }
    }
    let server = Loopback::new();
    let harness = Harness::new();
    let base = format!("http://{}", server.address);
    let destination = |name: &str| harness.dir.path().join(name);

    // An HTTP failure still writes its status and request metadata before
    // returning curl's status to the caller.
    harness.reset_log();
    let failed = destination("failed");
    let url = format!("{base}/fail");
    let output = harness.run(
        "fetch",
        1000,
        1000,
        &[failed.to_str().unwrap(), url.as_str()],
    );
    assert_eq!(output.status.code(), Some(22), "{}", said(&output));
    let rows = harness.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][1], "1", "{rows:?}");
    assert_eq!(rows[0][2], "22", "{rows:?}");
    assert_eq!(rows[0][3], url, "{rows:?}");

    // A successful redirect records both requests and the final body bytes.
    harness.reset_log();
    let redirected = destination("redirected");
    let output = harness.run(
        "fetch",
        1000,
        1000,
        &[redirected.to_str().unwrap(), &format!("{base}/redirect")],
    );
    assert!(output.status.success(), "{}", said(&output));
    let rows = harness.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (
            rows[0][0].as_str(),
            rows[0][1].as_str(),
            rows[0][2].as_str()
        ),
        ("3", "2", "0"),
        "{rows:?}"
    );

    // The byte guard is explicitly after the fact: the three-byte response
    // crosses a two-byte tripwire before the helper returns 1.
    harness.reset_log();
    let large = destination("large");
    let output = harness.run(
        "fetch",
        2,
        1000,
        &[large.to_str().unwrap(), &format!("{base}/final")],
    );
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert!(
        said(&output).contains("AFTER-THE-FACT TRIPWIRE"),
        "{}",
        said(&output)
    );
    assert_eq!(harness.rows()[0][0], "3");

    // Likewise, a two-request redirect chain can cross a one-request
    // tripwire; its complete metadata remains in the log.
    harness.reset_log();
    let limited = destination("limited");
    let output = harness.run(
        "fetch",
        1000,
        1,
        &[limited.to_str().unwrap(), &format!("{base}/redirect")],
    );
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert_eq!(harness.rows()[0][1], "2");

    // A local file with the expected size and hash is a true warm skip: no
    // request reaches the server and no metadata row is added.
    harness.reset_log();
    let warm = destination("warm");
    fs::write(&warm, b"abc").unwrap();
    let hash = Hash::of(b"abc").to_hex();
    let before = server.hits.load(Ordering::Relaxed);
    let output = harness.run(
        "fetch_if_current",
        1000,
        1000,
        &[
            warm.to_str().unwrap(),
            &format!("{base}/fail"),
            "3",
            hash.as_str(),
        ],
    );
    assert!(output.status.success(), "{}", said(&output));
    assert_eq!(server.hits.load(Ordering::Relaxed), before);
    assert_eq!(harness.rows(), [] as [Vec<String>; 0]);
}
