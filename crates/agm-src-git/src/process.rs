//! Running the system's `git`, for the mirrors of the online side and the
//! bare repositories of a site: isolated from the host's configuration,
//! with bounded output, and with the failures of this machine told from
//! those of a repository.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use agm_core::refs::is_repo;
use agm_core::store::Hash;

/// How much of git's messages is kept.
const MAX_STDERR_BYTES: u64 = 64 << 10;

/// The output of a listing of objects or refs: 40 million ids.
pub const MAX_LIST_BYTES: u64 = 1 << 31;

/// The file in a bare repository that says which refs it was collected
/// for.
const COLLECTED: &str = "agm-collected";

/// A `git` command that reads no configuration but the repository's own
/// and what is given here, speaks no protocol, and asks nobody anything.
/// `home` is its home directory.
#[must_use]
pub fn command(home: &Path) -> Command {
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        // `GIT_DIR`, `GIT_CONFIG_PARAMETERS` and the rest would change what
        // git does; the CA of a fetch host behind a proxy stays.
        let kept = name == "GIT_SSL_CAINFO" || name == "GIT_SSL_CAPATH";
        if name.to_string_lossy().starts_with("GIT_") && !kept {
            command.env_remove(&name);
        }
    }
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        // No `.netrc` and no `$XDG_CONFIG_HOME/git`.
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME");
    for setting in [
        "protocol.allow=never",
        "credential.helper=",
        "core.hooksPath=/dev/null",
        // Objects may have no ref yet: nothing prunes them behind agm.
        "gc.auto=0",
        "maintenance.auto=false",
        // Every fetch leaves a pack, which [`check`] can verify.
        "fetch.unpackLimit=1",
        // The answers do not depend on the indexes git may have built
        // beside its objects (`docs/refs/git.md` §5).
        "pack.useBitmaps=false",
        "core.commitGraph=false",
    ] {
        command.arg("-c").arg(setting);
    }
    command
}

/// Where the standard output of a `git` command goes.
pub enum Out {
    /// Back to the caller, at most this many bytes.
    Read(u64),
    /// To the end of this file.
    File(fs::File),
}

/// Run `command` with `input` on its standard input: its standard output,
/// empty when that goes to a file, or why git failed.
///
/// # Errors
/// Returns an error when git cannot be run at all, when `input` cannot be
/// read, or when git says that this machine's disk failed it.
pub fn run(
    mut command: Command,
    mut input: impl Read + Send,
    out: Out,
) -> io::Result<Result<Vec<u8>, String>> {
    let (stdout, limit) = match out {
        Out::Read(limit) => (Stdio::piped(), limit),
        Out::File(file) => (Stdio::from(file), 0),
    };
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()?;
    let (Some(mut stdin), Some(mut stderr)) = (child.stdin.take(), child.stderr.take()) else {
        return Err(io::Error::other("no pipe"));
    };
    let stdout = child.stdout.take();
    let mut output = Vec::new();
    let (read, message, fed) = std::thread::scope(|scope| {
        let message = scope.spawn(move || {
            let mut kept = Vec::new();
            let _ = stderr
                .by_ref()
                .take(MAX_STDERR_BYTES)
                .read_to_end(&mut kept);
            // git waits for a reader of the rest.
            let _ = io::copy(&mut stderr, &mut io::sink());
            kept
        });
        let fed = scope.spawn(move || feed(&mut input, &mut stdin));
        // Past the limit, git gets a closed pipe and stops.
        let read = stdout.map_or(Ok(0), |stdout| {
            stdout.take(limit + 1).read_to_end(&mut output)
        });
        let fed = fed
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("the writer of git's input panicked")));
        (read, message.join().unwrap_or_default(), fed)
    });
    let status = child.wait()?;
    read?;
    fed?;
    if output.len() as u64 > limit {
        return Ok(Err(format!("more than {limit} bytes of output")));
    }
    if status.success() {
        return Ok(Ok(output));
    }
    let mut message = message_of(&message);
    if message.contains("could not read Username") {
        // What the forges answer for a repository they do not show.
        message.push_str(" (no such public repository: agm signs in nowhere)");
    }
    if is_local(&message) {
        return Err(io::Error::other(message));
    }
    Ok(Err(if message.is_empty() {
        status.to_string()
    } else {
        message
    }))
}

/// Copy `input` to git. A git that stops early closes the pipe, and its
/// exit status says why; only a failure to read `input` is an error.
fn feed(input: &mut impl Read, stdin: &mut impl Write) -> io::Result<()> {
    let mut buffer = vec![0; 64 << 10];
    loop {
        let read = match input.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if stdin.write_all(&buffer[..read]).is_err() {
            return Ok(());
        }
    }
}

/// What `git` itself said, on one line: without the server's own words
/// (`remote: …`) and without control characters.
#[must_use]
pub fn message_of(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("remote:"))
        .map(|line| line.replace(char::is_control, " "))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Whether `message` says that this machine failed, not the upstream: git
/// has one exit status for both. These are the C library's words, in the
/// `C` locale; what a server answered (`remote error: …`) does not count.
fn is_local(message: &str) -> bool {
    let words = [
        "No space left on device",
        "Disk quota exceeded",
        "Read-only file system",
        "Input/output error",
        "Permission denied",
        "Too many open files",
        "Cannot allocate memory",
        "detected dubious ownership",
    ];
    message
        .split("; ")
        .filter(|line| !line.contains("remote error:"))
        .any(|line| words.iter().any(|words| line.contains(words)))
}

/// Create the bare repository `dir` with `git`, a [`command`], unless it is
/// there. An `init` cut short is finished by the next.
///
/// # Errors
/// As [`run`], or when the directory cannot be created.
pub fn init(mut git: Command, dir: &Path, sha256: bool) -> io::Result<Result<(), String>> {
    if dir.join("HEAD").is_file() {
        return Ok(Ok(()));
    }
    fs::create_dir_all(dir)?;
    let format = if sha256 { "sha256" } else { "sha1" };
    git.args(["init", "--quiet", "--bare", "--template="])
        .arg(format!("--object-format={format}"))
        .arg(dir);
    Ok(run(git, io::empty(), Out::Read(MAX_LIST_BYTES))?.map(drop))
}

/// The names, `<host>/<path>`, of the bare repositories below `top`; none
/// when it does not exist.
///
/// # Errors
/// Returns an error when a directory cannot be read.
pub fn repositories(top: &Path) -> io::Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    let mut stack = vec![(top.to_path_buf(), String::new())];
    while let Some((dir, name)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let path = format!("{name}{file_name}");
            match path.strip_suffix(".git") {
                Some(repo) if is_repo(repo) => {
                    found.insert(repo.to_string());
                }
                _ => stack.push((entry.path(), format!("{path}/"))),
            }
        }
    }
    Ok(found)
}

/// Prune what no ref of the bare repository `dir` reaches, unless its refs
/// are those of the last time and `force` is unset. `git` makes a
/// [`command`] on that repository.
///
/// # Errors
/// As [`run`], or when the marker cannot be written.
pub fn collect(
    git: &dyn Fn() -> Command,
    dir: &Path,
    force: bool,
) -> io::Result<Result<(), String>> {
    let mut list = git();
    list.arg("for-each-ref");
    let refs = match run(list, io::empty(), Out::Read(MAX_LIST_BYTES))? {
        Ok(refs) => refs,
        Err(message) => return Ok(Err(message)),
    };
    let state = Hash::of(&refs).to_hex();
    let marker = dir.join(COLLECTED);
    if !force && fs::read_to_string(&marker).is_ok_and(|text| text == state) {
        return Ok(Ok(()));
    }
    let mut gc = git();
    // It writes a commit graph too, which `agm serve` reads.
    gc.args(["-c", "core.commitGraph=true"])
        .args(["gc", "--quiet", "--prune=now"]);
    if let Err(message) = run(gc, io::empty(), Out::Read(MAX_LIST_BYTES))? {
        return Ok(Err(message));
    }
    agm_core::fsio::write_atomic(&marker, state.as_bytes())?;
    Ok(Ok(()))
}

/// What is wrong with the bare repository `dir`: a pack whose bytes
/// changed, or an object missing below one of `ids`. `git` makes a
/// [`command`] on that repository.
///
/// # Errors
/// As [`run`].
pub fn check(
    git: &dyn Fn() -> Command,
    dir: &Path,
    ids: &BTreeSet<String>,
) -> io::Result<Option<String>> {
    for entry in fs::read_dir(dir.join("objects/pack")).into_iter().flatten() {
        let path = entry?.path();
        if path.extension() == Some(OsStr::new("idx")) {
            let mut verify = git();
            verify.arg("verify-pack").arg(path);
            if let Err(message) = run(verify, io::empty(), Out::Read(MAX_LIST_BYTES))? {
                return Ok(Some(message));
            }
        }
    }
    Ok(connected(git, ids, &BTreeSet::new())?.err())
}

/// Whether every object that `ids` reach, and `known` do not, is there:
/// the error says which is not.
///
/// # Errors
/// As [`run`].
pub fn connected(
    git: &dyn Fn() -> Command,
    ids: &BTreeSet<String>,
    known: &BTreeSet<String>,
) -> io::Result<Result<(), String>> {
    if ids.is_empty() {
        return Ok(Ok(()));
    }
    let mut input = String::new();
    for (mark, ids) in [("", ids), ("^", known)] {
        for id in ids {
            input.push_str(mark);
            input.push_str(id);
            input.push('\n');
        }
    }
    let mut walk = git();
    walk.args(["rev-list", "--objects", "--quiet", "--stdin"]);
    Ok(run(walk, input.as_bytes(), Out::Read(MAX_LIST_BYTES))?.map(drop))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_quoted_safely_and_local_ones_told_apart() {
        let message = message_of(b"remote: ignore me\nfatal: \x1b[31mred\n\nerror: two\n");
        assert_eq!(message, "fatal:  [31mred; error: two");
        assert!(is_local("fatal: write error: No space left on device"));
        assert!(!is_local("fatal: remote error: Permission denied"));
        assert!(!is_local(
            "fatal: unable to access 'https://x/': Connection refused"
        ));
    }

    #[test]
    fn a_git_that_reads_no_input_is_not_an_error() {
        let mut git = command(Path::new("/"));
        git.arg("version");
        let input = vec![b'x'; 4 << 20];
        let output = run(git, input.as_slice(), Out::Read(1 << 10))
            .unwrap()
            .unwrap();
        assert!(output.starts_with(b"git version"));
        let mut git = command(Path::new("/"));
        git.arg("version");
        assert!(
            run(git, io::empty(), Out::Read(3)).unwrap().is_err(),
            "bounded"
        );
    }
}
