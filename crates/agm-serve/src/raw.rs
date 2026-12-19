//! Single files of the git repos, at the forges' raw URLs (G9, protocol
//! §12, DESIGN §8.1):
//!
//! - `raw.githubusercontent.com/<owner>/<repo>/<ref>/<path>`;
//! - `media.githubusercontent.com/media/<owner>/<repo>/<ref>/<path>`, the
//!   Git LFS object that the pointer there names;
//! - `github.com/<owner>/<repo>/raw/<ref>/<path>`, a redirect to one of them;
//! - `<host>/<repo>/-/raw/<ref>/<path>`, GitLab's, which gives either.
//!
//! A `<ref>` may hold `/`, so nothing in the URL says where the path starts:
//! git is asked for every split at once, and the first ref there is wins.
//! What the headers say of a file, its type included, is what the forges
//! say (`docs/refs/git.md` §2).

use std::fmt::Write as _;
use std::io::{self, Read};
use std::process::{Child, ChildStdout, Command, Stdio};

use agm_src_git::lfs;
use agm_src_git::process::{Out, run};
use tokio::sync::OwnedSemaphorePermit;

/// The hosts of GitHub's files, and where its repos are.
const GITHUB: &str = "github.com";
const RAW_HOST: &str = "raw.githubusercontent.com";
const MEDIA_HOST: &str = "media.githubusercontent.com";
const GITHUB_FILES: [&str; 2] = [RAW_HOST, MEDIA_HOST];

/// The hosts of the single files of `repos`.
pub(crate) fn file_hosts<'a>(
    repos: impl IntoIterator<Item = &'a String>,
) -> impl Iterator<Item = &'static str> {
    let on_github = repos
        .into_iter()
        .any(|repo| repo.split('/').next() == Some(GITHUB));
    GITHUB_FILES.into_iter().filter(move |_| on_github)
}

/// The most names of a path that may belong to a ref: a longer one is only
/// found in its first names.
const MAX_REF_NAMES: usize = 32;

/// The bytes of a file that tell its type.
const SNIFFED: usize = 8 << 10;

/// Which URL asked for a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Form {
    /// GitHub's raw host: a pointer is a file like any other.
    Raw,
    /// GitHub's LFS host: only what a pointer names.
    Media,
    /// A `raw` page of github.com: a redirect to one of the two hosts.
    Redirect,
    /// GitLab's: what a pointer names, or the file itself.
    Either,
}

/// A file asked for by its URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Wanted {
    /// The repo, as the client wrote it: `<host>/<path>`.
    pub(crate) repo: String,
    /// The ref and the path of the file, in one.
    pub(crate) names: Vec<String>,
    pub(crate) form: Form,
}

/// A repo of GitHub by the first two of `names`, and the others.
fn on_github(names: &[String]) -> Option<(String, &[String])> {
    match names {
        [owner, name, rest @ ..] => Some((format!("{GITHUB}/{owner}/{name}"), rest)),
        _ => None,
    }
}

impl Wanted {
    /// What the URL path `names` (decoded) of `host` asks for, if it has one
    /// of the forms.
    pub(crate) fn parse(host: &str, names: &[String]) -> Option<Self> {
        let host = host.to_ascii_lowercase();
        let ((repo, rest), form) = match (host.as_str(), names) {
            (RAW_HOST, names) => (on_github(names)?, Form::Raw),
            (MEDIA_HOST, [media, names @ ..]) if media == "media" => {
                (on_github(names)?, Form::Media)
            }
            (GITHUB, [owner, name, raw, rest @ ..]) if raw == "raw" => {
                ((format!("{GITHUB}/{owner}/{name}"), rest), Form::Redirect)
            }
            (_, names) => {
                let at = names.windows(2).position(|pair| pair == ["-", "raw"])?;
                let repo = format!("{host}/{}", names[..at].join("/"));
                ((repo, &names[at + 2..]), Form::Either)
            }
        };
        // A ref and a file at least, and nothing that git reads otherwise.
        let plain = |name: &String| name != "." && !name.contains(char::is_control);
        (rest.len() >= 2 && rest.iter().all(plain)).then(|| Self {
            repo,
            names: rest.to_vec(),
            form,
        })
    }
}

/// What a [`Wanted`] is.
pub(crate) enum Found {
    /// A blob of the repository.
    Blob(Blob),
    /// The LFS object that a pointer there names: its path, host included.
    Object(String),
    /// A file, whose URL is on this host.
    At(&'static str),
    /// No such ref, or no file there.
    Nothing,
}

/// A blob of a repository, to be streamed.
pub(crate) struct Blob {
    /// Its object id.
    pub(crate) id: String,
    pub(crate) size: u64,
    pub(crate) content_type: &'static str,
    pub(crate) bytes: Pipe,
}

/// What a `git cat-file` writes. Dropping it ends git, then gives its slot
/// back.
pub(crate) struct Pipe {
    /// What was read ahead.
    head: io::Cursor<Vec<u8>>,
    stdout: ChildStdout,
    child: Child,
    _slot: OwnedSemaphorePermit,
}

impl Read for Pipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.head.read(buffer)? {
            0 => self.stdout.read(buffer),
            read => Ok(read),
        }
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Find `wanted` in the repository on which `git` makes a command, and open
/// it as its form wants. It blocks.
///
/// # Errors
/// Returns why git could not answer.
pub(crate) fn find(
    git: &dyn Fn() -> Command,
    wanted: &Wanted,
    slot: OwnedSemaphorePermit,
) -> Result<Found, String> {
    let form = wanted.form;
    let text = |error: io::Error| error.to_string();
    let candidates = candidates(&wanted.names);
    let mut input = String::new();
    for (commit, path) in &candidates {
        let _ = writeln!(input, "{commit}^{{commit}}\n{commit}^{{commit}}:{path}");
    }
    let mut check = git();
    check.args(["cat-file", "--batch-check", "--buffer"]);
    // A line is an id, a type and a size, or repeats what it did not find.
    let limit = input.len() as u64 * 2 + 4096;
    let output = run(check, input.as_bytes(), Out::Read(limit)).map_err(text)??;
    let output = String::from_utf8_lossy(&output);
    let Some((id, size)) = chosen(&output) else {
        return Ok(Found::Nothing);
    };
    let mut blob = open(git, id, size, slot).map_err(text)?;
    if form == Form::Raw {
        return Ok(Found::Blob(blob));
    }
    // A pointer is smaller than what is read ahead.
    let pointer = (size <= SNIFFED as u64)
        .then(|| lfs::pointer(blob.bytes.head.get_mut()))
        .flatten();
    Ok(match (form, pointer) {
        (Form::Redirect, Some(_)) => Found::At(MEDIA_HOST),
        (Form::Redirect, None) => Found::At(RAW_HOST),
        (_, Some(object)) => {
            let server = match lfs::server(git, "HEAD", &wanted.repo).map_err(text)? {
                lfs::Server::Other(server) => server,
                // Its objects are then not here.
                lfs::Server::Default | lfs::Server::Unfit(_) => lfs::default_server(&wanted.repo),
            };
            Found::Object(lfs::object_path(&server, &object.oid))
        }
        (Form::Media, None) => Found::Nothing,
        (_, None) => Found::Blob(blob),
    })
}

/// The commits that the start of `names` may name, each with the path that
/// is left: in the order git and GitLab look, a whole id, then tags, then
/// branches, and a short id.
fn candidates(names: &[String]) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let Some((first, rest)) = names.split_first() else {
        return found;
    };
    let after = rest.join("/");
    let hex = first.len() <= 64 && first.bytes().all(|byte| byte.is_ascii_hexdigit());
    let whole = hex && matches!(first.len(), 40 | 64);
    if first == "HEAD" || whole {
        found.push((first.clone(), after.clone()));
    }
    // What git would not read as a plain name is no ref's either.
    let is_ref = |name: &str| {
        !name.contains("@{") && !name.contains([' ', '~', '^', ':', '?', '*', '[', '\\'])
    };
    let splits = || {
        (1..names.len().min(MAX_REF_NAMES + 1))
            .map(|at| (names[..at].join("/"), names[at..].join("/")))
            .take_while(|(name, _)| is_ref(name))
    };
    for (name, path) in splits() {
        if name.starts_with("refs/heads/") || name.starts_with("refs/tags/") {
            found.push((name, path));
        }
    }
    for kind in ["tags", "heads"] {
        for (name, path) in splits() {
            found.push((format!("refs/{kind}/{name}"), path));
        }
    }
    if hex && !whole && first.len() >= 4 {
        found.push((first.clone(), after));
    }
    found
}

/// The blob id and size of the first candidate whose commit there is, from
/// what `cat-file --batch-check` says of each: two lines, its commit and
/// its file.
fn chosen(output: &str) -> Option<(&str, u64)> {
    let lines: Vec<&str> = output.lines().collect();
    let (pairs, _) = lines.as_chunks();
    let [_, file] = pairs
        .iter()
        .find(|[commit, _]| commit.split(' ').nth(1) == Some("commit"))?;
    let (id, rest) = file.split_once(' ')?;
    Some((id, rest.strip_prefix("blob ")?.parse().ok()?))
}

/// Start reading the blob `id`.
fn open(
    git: &dyn Fn() -> Command,
    id: &str,
    size: u64,
    slot: OwnedSemaphorePermit,
) -> io::Result<Blob> {
    let mut command = git();
    let mut child = command
        .args(["cat-file", "blob", id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let Some(stdout) = child.stdout.take() else {
        return Err(io::Error::other("no pipe"));
    };
    let mut bytes = Pipe {
        head: io::Cursor::new(Vec::new()),
        stdout,
        child,
        _slot: slot,
    };
    let mut head = Vec::new();
    (&mut bytes.stdout)
        .take(SNIFFED as u64)
        .read_to_end(&mut head)?;
    let content_type = content_type(&head);
    bytes.head = io::Cursor::new(head);
    Ok(Blob {
        id: id.to_string(),
        size,
        content_type,
        bytes,
    })
}

/// The type of a file that starts with `head`, as GitHub tells it: by the
/// content alone, so a page or a script is plain text.
fn content_type(head: &[u8]) -> &'static str {
    for (magic, name) in [
        (&b"\x89PNG\r\n\x1a\n"[..], "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF8", "image/gif"),
        (b"PK\x03\x04", "application/zip"),
    ] {
        if head.starts_with(magic) {
            return name;
        }
    }
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return "image/webp";
    }
    let text = match std::str::from_utf8(head) {
        Ok(text) => text,
        // The last character may be cut.
        Err(error) if error.error_len().is_none() => {
            std::str::from_utf8(&head[..error.valid_up_to()]).unwrap_or_default()
        }
        Err(_) => return "application/octet-stream",
    };
    if text.contains(|c: char| c < ' ' && !"\t\n\r\x0c\x1b".contains(c)) {
        "application/octet-stream"
    } else if is_svg(text) {
        "image/svg+xml"
    } else {
        "text/plain; charset=utf-8"
    }
}

/// Whether `text` is an SVG image, after an XML declaration or comments.
fn is_svg(text: &str) -> bool {
    let mut text = text.trim_start();
    loop {
        let end = match text {
            _ if text.starts_with("<?xml") => "?>",
            _ if text.starts_with("<!--") => "-->",
            _ if text.starts_with("<!DOCTYPE svg") => ">",
            _ => return text.starts_with("<svg"),
        };
        let Some(at) = text.find(end) else {
            return false;
        };
        text = text[at + end.len()..].trim_start();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(path: &str) -> Vec<String> {
        path.split('/').map(str::to_string).collect()
    }

    #[test]
    fn the_forges_urls_are_told_from_others() {
        let parse = |host: &str, path: &str| {
            Wanted::parse(host, &names(path))
                .map(|wanted| (wanted.repo, wanted.names.join("/"), wanted.form))
        };
        let some = |repo: &str, names: &str, form| Some((repo.into(), names.into(), form));
        assert_eq!(
            parse("Raw.githubusercontent.com", "o/r/main/a/b"),
            some("github.com/o/r", "main/a/b", Form::Raw)
        );
        assert_eq!(
            parse("media.githubusercontent.com", "media/o/r/main/a"),
            some("github.com/o/r", "main/a", Form::Media)
        );
        assert_eq!(
            parse("github.com", "o/r/raw/main/a"),
            some("github.com/o/r", "main/a", Form::Redirect)
        );
        assert_eq!(
            parse("gitlab.com", "a/b/c/-/raw/main/d/e"),
            some("gitlab.com/a/b/c", "main/d/e", Form::Either)
        );
        for (host, path) in [
            ("raw.githubusercontent.com", "o/r/main"),
            ("raw.githubusercontent.com", "o/r/main/./a"),
            ("raw.githubusercontent.com", "o/r/main/a\nb"),
            ("media.githubusercontent.com", "o/r/main/a"),
            ("github.com", "o/r/releases/download/v1/a"),
            ("github.com", "o/r/blob/main/a"),
            ("gitlab.com", "a/b/-/blob/main/d"),
        ] {
            assert_eq!(parse(host, path), None, "{host} {path}");
        }
    }

    #[test]
    fn every_split_of_a_ref_is_a_candidate() {
        let of = |path: &str| {
            candidates(&names(path))
                .into_iter()
                .map(|(commit, path)| format!("{commit}:{path}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            of("a/b/c"),
            [
                "refs/tags/a:b/c",
                "refs/tags/a/b:c",
                "refs/heads/a:b/c",
                "refs/heads/a/b:c"
            ]
        );
        assert_eq!(of("HEAD/c")[0], "HEAD:c");
        assert_eq!(of("refs/heads/a/c")[0], "refs/heads/a:c");
        assert_eq!(of("4649aa9/c").last().unwrap(), "4649aa9:c");
        let id = "4649aa9700619f94cf9c66876e9549d83420e16c";
        assert_eq!(of(&format!("{id}/c"))[0], format!("{id}:c"));
        // No hidden ref, and no expression of git's.
        assert!(!of("refs/agm/kept/x/c").contains(&"refs/agm/kept/x:c".to_string()));
        for path in ["main~1/c", "main^/c", "main@{1}/c", "a:b/c"] {
            assert_eq!(of(path), [""; 0], "{path}");
        }
        // Such a name may still be in the path.
        assert_eq!(of("a/b:c"), ["refs/tags/a:b:c", "refs/heads/a:b:c"]);
    }

    #[test]
    fn the_first_commit_decides() {
        let id = "1".repeat(40);
        let missing = "refs/tags/a^{commit} missing\nrefs/tags/a^{commit}:b missing\n";
        let file = format!("{id} commit 200\n{id} blob 12\n");
        assert_eq!(chosen(&format!("{missing}{file}")), Some((&*id, 12)));
        // Not there: a later ref that has the file does not count.
        let other = format!("{id} commit 200\nrefs/tags/a^{{commit}}:b missing\n");
        assert_eq!(chosen(&format!("{other}{file}")), None);
        let tree = format!("{id} commit 200\n{id} tree 30\n");
        assert_eq!(chosen(&tree), None);
        assert_eq!(chosen(missing), None);
    }

    #[test]
    fn types_come_from_the_content() {
        let text = "text/plain; charset=utf-8";
        let binary = "application/octet-stream";
        for (head, expected) in [
            (&b"\x89PNG\r\n\x1a\n.."[..], "image/png"),
            (b"<!DOCTYPE html>\n<html>", text),
            (b"", text),
            ("h\u{e9}".as_bytes(), text),
            // Cut in a character, and Latin-1.
            (b"h\xc3", text),
            (b"h\xe9llo", binary),
            (b"a\0b", binary),
            (b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n", binary),
            (b"PK\x03\x04..", "application/zip"),
            (b"<svg xmlns=\"\"/>", "image/svg+xml"),
            (
                b"<?xml version=\"1.0\"?>\n<!-- x -->\n<svg>",
                "image/svg+xml",
            ),
            (b"<?xml version=\"1.0\"?>\n<html>", text),
        ] {
            assert_eq!(content_type(head), expected, "{head:?}");
        }
    }
}
