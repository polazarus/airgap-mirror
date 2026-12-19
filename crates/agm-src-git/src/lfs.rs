//! Git LFS (DESIGN §8.3, protocol §3.4, §12): the pointers of a repository,
//! and the messages of the batch API, which `agm` speaks on both sides.
//!
//! A pointer is a small blob that stands for a file kept elsewhere. Its
//! `oid` is the SHA-256 of that file, so an object is a blob of the store
//! like any other.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::process::Command;

use agm_core::store::Hash;
use serde::{Deserialize, Serialize};

use crate::process::{MAX_LIST_BYTES, Out, run};

/// The media type of the batch API.
pub const MEDIA_TYPE: &str = "application/vnd.git-lfs+json";

/// What follows a repo's URL, `.git` included, in that of an object; its
/// oid comes next.
pub const OBJECTS: &str = "/info/lfs/objects/";

/// The size a pointer stays below: git-lfs reads no larger blob as one.
const POINTER_LIMIT: u64 = 1024;

/// The size of the shortest pointer: its version, oid and size lines.
const POINTER_LEAST: u64 = 100;

/// How many blobs one `cat-file` reads: they are held in memory.
const CHUNK: usize = 20_000;

/// An LFS object, as a pointer names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Object {
    /// The SHA-256 of its content.
    pub oid: Hash,
    /// Its size in bytes.
    pub size: u64,
}

/// The object the blob `text` points at; `None` when it is not a pointer,
/// or points at an empty file, which nobody downloads.
///
/// Like git-lfs, it takes the keys in any order and ignores those it does
/// not know (extensions).
#[must_use]
pub fn pointer(text: &[u8]) -> Option<Object> {
    let text = std::str::from_utf8(text).ok()?;
    let mut lines = text.lines();
    let version = lines.next()?.strip_prefix("version ")?;
    if !matches!(
        version,
        "https://git-lfs.github.com/spec/v1"
            // Before its first release.
            | "https://hawser.github.com/spec/v1"
    ) {
        return None;
    }
    let mut fields = BTreeMap::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let (key, value) = line.split_once(' ')?;
        if fields.insert(key, value).is_some() {
            return None;
        }
    }
    let oid = Hash::from_hex(fields.get("oid")?.strip_prefix("sha256:")?).ok()?;
    let size = fields.get("size")?.parse().ok()?;
    (size > 0).then_some(Object { oid, size })
}

/// The LFS objects that the files of the commits `tips` point at, or, with
/// `history`, those of every commit they reach too. `git` makes a command
/// of [`crate::process::command`] on the repository. The result is sorted
/// by oid, one size for each.
///
/// # Errors
/// As [`run`].
pub fn objects(
    git: &dyn Fn() -> Command,
    tips: &BTreeSet<String>,
    history: bool,
) -> io::Result<Result<Vec<Object>, String>> {
    if tips.is_empty() {
        return Ok(Ok(Vec::new()));
    }
    let mut list = git();
    list.args(["rev-list", "--objects", "--no-object-names", "--stdin"])
        .arg(format!("--filter=blob:limit={POINTER_LIMIT}"));
    if !history {
        list.arg("--no-walk");
    }
    let mut input = String::new();
    for tip in tips {
        input.push_str(tip);
        input.push('\n');
    }
    let listed = match run(list, input.as_bytes(), Out::Read(MAX_LIST_BYTES))? {
        Ok(listed) => listed,
        Err(message) => return Ok(Err(message)),
    };
    let mut check = git();
    check.args(["cat-file", "--batch-check", "--buffer"]);
    let checked = match run(check, listed.as_slice(), Out::Read(MAX_LIST_BYTES))? {
        Ok(checked) => checked,
        Err(message) => return Ok(Err(message)),
    };
    drop(listed);
    let blobs: Vec<&str> = std::str::from_utf8(&checked)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (id, rest) = line.split_once(' ')?;
            let size: u64 = rest.strip_prefix("blob ")?.parse().ok()?;
            (POINTER_LEAST..POINTER_LIMIT).contains(&size).then_some(id)
        })
        .collect();
    let mut found = BTreeMap::new();
    for ids in blobs.chunks(CHUNK) {
        let mut read = git();
        read.args(["cat-file", "--batch", "--buffer"]);
        let mut input = ids.join("\n");
        input.push('\n');
        let output = match run(read, input.as_bytes(), Out::Read(MAX_LIST_BYTES))? {
            Ok(output) => output,
            Err(message) => return Ok(Err(message)),
        };
        for object in contents(&output).filter_map(pointer) {
            found.entry(object.oid).or_insert(object.size);
        }
    }
    Ok(Ok(found
        .into_iter()
        .map(|(oid, size)| Object { oid, size })
        .collect()))
}

/// The contents in the output of `git cat-file --batch`: a line
/// `<id> <type> <size>`, the bytes, and a line feed, for each object.
fn contents(mut output: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let end = output.iter().position(|byte| *byte == b'\n')?;
        let head = std::str::from_utf8(&output[..end]).ok()?;
        let size: usize = head.rsplit_once(' ')?.1.parse().ok()?;
        let body = output.get(end + 1..)?.get(..size)?;
        output = output.get(end + 1 + size + 1..)?;
        Some(body)
    })
}

/// The LFS server that the `.lfsconfig` of the commit `head` names, when it
/// names one. `git` is as for [`objects`].
///
/// # Errors
/// As [`run`]. A file git cannot read is the error inside.
pub fn configured_url(
    git: &dyn Fn() -> Command,
    head: &str,
) -> io::Result<Result<Option<String>, String>> {
    let blob = format!("{head}:.lfsconfig");
    let mut check = git();
    check.args(["cat-file", "--batch-check=%(objecttype)"]);
    let input = format!("{blob}\n");
    match run(check, input.as_bytes(), Out::Read(POINTER_LIMIT))? {
        Ok(kind) if kind == b"blob\n" => {}
        Ok(_) => return Ok(Ok(None)),
        Err(message) => return Ok(Err(message)),
    }
    let mut list = git();
    list.args(["config", "--blob", &blob, "--no-includes", "--list", "-z"]);
    let listed = match run(list, io::empty(), Out::Read(1 << 20))? {
        Ok(listed) => listed,
        Err(message) => return Ok(Err(message)),
    };
    let text = String::from_utf8_lossy(&listed);
    let value = |name: &str| {
        text.split('\0')
            .filter_map(|entry| entry.split_once('\n'))
            .rfind(|(key, _)| *key == name)
            .map(|(_, value)| value.to_string())
    };
    // git-lfs looks at `lfs.url` first.
    Ok(Ok(
        value("lfs.url").or_else(|| value("remote.origin.lfsurl"))
    ))
}

/// A request of the batch API.
#[derive(Debug, Serialize, Deserialize)]
pub struct BatchRequest {
    /// `download` or `upload`.
    pub operation: String,
    /// The transfers the client knows; none means `basic`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transfers: Vec<String>,
    /// What an oid is; `sha256` unless it says otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_algo: Option<String>,
    /// The objects wanted.
    pub objects: Vec<BatchObject>,
}

/// One object of a [`BatchRequest`].
#[derive(Debug, Serialize, Deserialize)]
pub struct BatchObject {
    pub oid: String,
    #[serde(default)]
    pub size: u64,
}

/// An answer of the batch API. What else a server says is ignored.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct BatchResponse {
    /// The transfer to use; none means `basic`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<String>,
    pub objects: Vec<BatchAnswer>,
}

/// The answer for one object: how to get it, or why not.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct BatchAnswer {
    pub oid: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions: Option<Actions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ObjectError>,
}

/// What a client may do with an object.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Actions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<Action>,
}

/// One request a client may make. Both fields may hold credentials.
#[derive(Serialize, Deserialize)]
pub struct Action {
    pub href: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<BTreeMap<String, String>>,
}

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Action(<redacted>)")
    }
}

/// Why an object cannot be had, with a status of HTTP.
#[derive(Debug, Serialize, Deserialize)]
pub struct ObjectError {
    pub code: u16,
    #[serde(default)]
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: &str = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";

    #[test]
    fn pointers_are_told_from_other_small_files() {
        let good =
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{OID}\nsize 12\n");
        let object = Object {
            oid: Hash::from_hex(OID).unwrap(),
            size: 12,
        };
        assert!(good.len() as u64 >= POINTER_LEAST);
        assert_eq!(pointer(good.as_bytes()), Some(object));
        // An extension, the older name, and the line ends of Windows.
        for text in [
            good.replace("oid ", &format!("ext-0-foo sha256:{OID}\noid ")),
            good.replace("git-lfs", "hawser"),
            good.replace('\n', "\r\n"),
        ] {
            assert_eq!(pointer(text.as_bytes()), Some(object), "{text:?}");
        }
        for text in [
            String::new(),
            good.replace("size 12", "size 0"),
            good.replace("size 12", "size -1"),
            good.replace("spec/v1", "spec/v2"),
            good.replace("sha256:", "md5:"),
            good.replace("sha256:4", "sha256:"),
            format!("{good}size 13\n"),
            format!("\n{good}"),
            format!("{good}prose"),
        ] {
            assert_eq!(pointer(text.as_bytes()), None, "{text:?}");
        }
        assert_eq!(pointer(b"version \xff"), None);
    }

    #[test]
    fn batched_contents_are_split_by_their_sizes() {
        let output = b"aa blob 3\na\nb\nbb blob 0\n\ncc blob 1\nx\n";
        let parts: Vec<&[u8]> = contents(output).collect();
        assert_eq!(parts, [&b"a\nb"[..], b"", b"x"]);
        assert_eq!(contents(b"aa missing\n").count(), 0);
        assert_eq!(contents(b"aa blob 30\nshort").count(), 0);
    }

    #[test]
    fn batch_messages_have_the_shape_of_the_api() {
        let request = BatchRequest {
            operation: "download".to_string(),
            transfers: vec!["basic".to_string()],
            hash_algo: None,
            objects: vec![BatchObject {
                oid: OID.to_string(),
                size: 12,
            }],
        };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            format!(
                r#"{{"operation":"download","transfers":["basic"],"objects":[{{"oid":"{OID}","size":12}}]}}"#
            )
        );
        // As GitLab and GitHub answer (docs/refs/git.md §2).
        let response: BatchResponse = serde_json::from_str(&format!(
            r#"{{"objects":[{{"oid":"{OID}","size":12,"authenticated":true,"actions":{{"download":
               {{"href":"https://x.org/?secret","header":{{}},"expires_in":3600}}}}}},
               {{"oid":"{OID}","size":3,"error":{{"code":404,"message":"gone"}}}}]}}"#
        ))
        .unwrap();
        let action = response.objects[0].actions.as_ref().unwrap();
        assert_eq!(
            action.download.as_ref().unwrap().href,
            "https://x.org/?secret"
        );
        assert!(!format!("{response:?}").contains("secret"));
        assert_eq!(response.objects[1].error.as_ref().unwrap().code, 404);
    }
}
