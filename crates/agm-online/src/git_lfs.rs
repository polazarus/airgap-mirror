//! The Git LFS objects of a `git` repository, online (G8, DESIGN §8.3):
//! which ones a policy wants, and their download through the batch API.
//!
//! An object's URL may be signed: it is used once, and neither logged nor
//! stored (`docs/refs/git.md` §2). In messages and partial files an object
//! goes by its repo and oid.

use std::collections::{BTreeMap, BTreeSet};

use agm_core::cjson;
use agm_core::refs::Refs;
use agm_core::store::Hash;
use agm_fetch::Engine;
use agm_src_git::lfs::{self, BatchObject, BatchRequest, BatchResponse, Object, Server};
use agm_src_http::{FetchSpec, Fetcher, LfsRequest, read_body};
use serde::{Deserialize, Serialize};

use crate::config::{LfsPolicies, Repository};
use crate::dir::Online;
use crate::error::Error;
use crate::git::{command, failed, read_selection, repo_dir};
use crate::sync::{Fetch, SignedUrl, UrlJob, session};

/// How many objects one batch names, as git-lfs does, and how many bytes
/// they may add up to beyond the first: their URLs expire, in an hour on
/// GitHub.
const MAX_BATCH: usize = 100;
const MAX_BATCH_BYTES: u64 = 4 << 30;

/// The bytes of an answer: a signed URL takes under 2 KiB.
const MAX_ANSWER_BYTES: usize = 4 << 20;

/// Which LFS objects of a repo are mirrored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LfsPolicy {
    /// Those of the files at the tip of each branch.
    #[default]
    Tips,
    /// Those, and those of the files of each tag.
    Tags,
    /// Those of every commit of the history.
    All,
    /// None.
    None,
}

impl LfsPolicy {
    /// Its name in `agm.toml`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tips => "tips",
            Self::Tags => "tags",
            Self::All => "all",
            Self::None => "none",
        }
    }
}

/// The LFS objects selected for one repo.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectedLfs {
    /// The policy that chose them.
    pub policy: LfsPolicy,
    /// The LFS server, `<host>[/<path>]`, when the repo names another than
    /// its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// What the repo's pointers name, by oid.
    pub objects: Vec<SelectedObject>,
}

/// One object of a [`SelectedLfs`].
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectedObject {
    pub oid: Hash,
    #[serde(deserialize_with = "cjson::int53")]
    pub size: u64,
    /// Whether upstream does not have it either: it is left out, and asked
    /// again at each sync.
    pub absent: bool,
}

impl SelectedLfs {
    /// The LFS server of these objects of `repo`.
    pub(crate) fn server(&self, repo: &str) -> String {
        self.server
            .clone()
            .unwrap_or_else(|| lfs::default_server(repo))
    }

    /// The objects that are mirrored.
    pub(crate) fn carried(&self) -> impl Iterator<Item = &SelectedObject> {
        self.objects.iter().filter(|object| !object.absent)
    }
}

/// What the policy of `policies` selects in the bare repository of `repo`, whose refs are
/// `refs`; `previous` is the last selection when those are its refs too. The
/// message says why a repo that names another LFS server gets nothing.
///
/// # Errors
/// Returns an error when git fails.
pub(crate) fn select(
    online: &Online,
    repo: &str,
    refs: &Refs,
    policies: &LfsPolicies,
    previous: Option<&SelectedLfs>,
) -> Result<(Option<SelectedLfs>, Option<String>), Error> {
    let policy = policies.of(repo);
    if policy == LfsPolicy::None {
        return Ok((None, None));
    }
    let dir = repo_dir(online, repo);
    let git = || {
        let mut git = command(online);
        git.arg("--git-dir").arg(&dir);
        git
    };
    let damaged = |message: String| Error::state(dir.display().to_string(), message);
    let head = refs.head.as_ref().and_then(|head| {
        let found = refs.refs.iter().find(|(_, name)| name == head);
        found.map(|(id, _)| id)
    });
    let named = match head {
        Some(head) => lfs::server(&git, head, repo).map_err(failed)?,
        None => Server::Default,
    };
    let server = match named {
        Server::Default => None,
        Server::Other(server) => {
            let host = server.split('/').next().unwrap_or_default();
            // Whoever writes to the repo chose it: the host is asked, and
            // served by the sites, only if the operator knows of it.
            if repo.split('/').next() != Some(host) && !policies.servers.contains(host) {
                let note = format!(
                    "{repo}: its LFS objects are not mirrored: its .lfsconfig names another \
                     server, https://{server}; add {host:?} to `lfs_servers` to take them there"
                );
                return Ok((None, Some(note)));
            }
            Some(server)
        }
        Server::Unfit(url) => {
            let note = format!(
                "{repo}: its LFS objects are not mirrored: its .lfsconfig names {url}, and \
                 a site serves only plain https:// URLs without a port"
            );
            return Ok((None, Some(note)));
        }
    };
    if let Some(previous) = previous
        && previous.policy == policy
    {
        let selected = SelectedLfs {
            server,
            ..previous.clone()
        };
        return Ok((Some(selected), None));
    }
    let tips: BTreeSet<String> = refs
        .refs
        .iter()
        .filter(|(_, name)| policy != LfsPolicy::Tips || name.starts_with("refs/heads/"))
        .map(|(id, _)| id.clone())
        .collect();
    let objects = lfs::objects(&git, &tips, policy == LfsPolicy::All)
        .map_err(failed)?
        .map_err(damaged)?;
    let objects = objects
        .into_iter()
        // Beyond what the formats carry, it is no size of a file.
        .filter(|object| object.size < 1 << 53)
        .map(|Object { oid, size }| SelectedObject {
            oid,
            size,
            absent: false,
        })
        .collect();
    let selected = SelectedLfs {
        policy,
        server,
        objects,
    };
    Ok((Some(selected), None))
}

/// Download what `selected` names and the store lacks, and mark what
/// upstream does not have; the number of objects downloaded.
///
/// # Errors
/// Returns an error when upstream refuses a batch or an object for another
/// reason, or a download fails.
pub(crate) async fn download(
    online: &Online,
    fetch: &Fetch<'_>,
    repo: &str,
    selected: &mut SelectedLfs,
) -> Result<u64, Error> {
    let mut wanted = Vec::new();
    for object in &mut selected.objects {
        object.absent = false;
        match online.store.size(&object.oid)? {
            None => wanted.push(Object {
                oid: object.oid,
                size: object.size,
            }),
            // A pointer that is wrong about its size names no object.
            Some(size) => object.absent = size != object.size,
        }
    }
    let server = selected.server(repo);
    let mut absent = BTreeSet::new();
    let mut fetched = 0;
    for batch in batches(&wanted) {
        let mut left: Vec<Object> = batch.to_vec();
        // A URL may expire while the others are read: asked for once more.
        for last in [false, true] {
            let hrefs = ask(fetch, &server, &left).await?;
            left.retain(|object| {
                let here = hrefs.contains_key(&object.oid);
                if !here {
                    absent.insert(object.oid);
                }
                here
            });
            let jobs: Vec<UrlJob> = left
                .iter()
                .map(|object| job(&server, *object, &hrefs))
                .collect();
            let mut again = Vec::new();
            for (object, result) in left.iter().zip(fetch.urls(&jobs).await) {
                match result {
                    Ok(_) => fetched += 1,
                    Err(error) if last || error.is_local() => return Err(error),
                    Err(_) => again.push(*object),
                }
            }
            left = again;
            if left.is_empty() {
                break;
            }
        }
    }
    for object in &mut selected.objects {
        object.absent |= absent.contains(&object.oid);
    }
    Ok(fetched)
}

/// Download the object `oid` again when a repo's selection names it: `None`
/// when none does, and the message when upstream does not give it.
///
/// # Errors
/// Returns an error when the store or a selection is unusable.
pub(crate) fn repair(
    online: &Online,
    engine: &Engine<impl Fetcher>,
    oid: Hash,
) -> Result<Option<Result<(), String>>, Error> {
    for group in online
        .config
        .repositories
        .values()
        .filter_map(Repository::git)
    {
        let Some(selection) = read_selection(online, &group.id)? else {
            continue;
        };
        for repo in &selection.repos {
            let mut selected = repo.lfs.iter().flat_map(SelectedLfs::carried);
            let Some(object) = selected.find(|object| object.oid == oid) else {
                continue;
            };
            let mut one = SelectedLfs {
                policy: LfsPolicy::All,
                server: repo.lfs.as_ref().and_then(|lfs| lfs.server.clone()),
                objects: vec![object.clone()],
            };
            // The damaged copy must go first: the store does not replace it.
            online.store.remove(&oid)?;
            let result = session(online, engine, None, async |fetch| {
                download(online, fetch, &repo.repo, &mut one).await
            });
            return match result {
                Ok(_) if one.carried().next().is_some() => Ok(Some(Ok(()))),
                Ok(_) => Ok(Some(Err(format!("{} no longer has it", repo.repo)))),
                Err(error) if error.is_local() => Err(error),
                Err(error) => Ok(Some(Err(error.to_string()))),
            };
        }
    }
    Ok(None)
}

/// `objects` in the batches they are asked for in.
fn batches(objects: &[Object]) -> Vec<&[Object]> {
    let mut batches = Vec::new();
    let (mut start, mut bytes) = (0, 0_u64);
    for (at, object) in objects.iter().enumerate() {
        bytes = bytes.saturating_add(object.size);
        if at > start && (at - start == MAX_BATCH || bytes > MAX_BATCH_BYTES) {
            batches.push(&objects[start..at]);
            (start, bytes) = (at, object.size);
        }
    }
    if start < objects.len() {
        batches.push(&objects[start..]);
    }
    batches
}

/// The URL of an object, and the headers to send with it.
type Href = (String, Vec<(String, String)>);

/// The job that downloads `object` from its URL.
fn job(server: &str, object: Object, hrefs: &BTreeMap<Hash, Href>) -> UrlJob {
    let (url, headers) = hrefs.get(&object.oid).cloned().unwrap_or_default();
    UrlJob {
        url,
        previous: None,
        expected: Some(object.oid),
        expected_size: Some(object.size),
        signed: Some(SignedUrl {
            name: format!("https://{}", lfs::object_path(server, &object.oid)),
            headers,
        }),
    }
}

/// Ask the LFS server `server` for `objects`: where each is, without those
/// it does not have.
async fn ask(
    fetch: &Fetch<'_>,
    server: &str,
    objects: &[Object],
) -> Result<BTreeMap<Hash, Href>, Error> {
    let url = format!("https://{server}/objects/batch");
    let refused = |message: String| Error::upstream(&url, message);
    let request = BatchRequest {
        operation: "download".to_string(),
        transfers: vec!["basic".to_string()],
        hash_algo: Some("sha256".to_string()),
        objects: objects
            .iter()
            .map(|object| BatchObject {
                oid: object.oid.to_hex(),
                size: object.size,
            })
            .collect(),
    };
    let body = serde_json::to_vec(&request).map_err(|error| refused(error.to_string()))?;
    let spec = FetchSpec {
        url: url.clone(),
        lfs: Some(LfsRequest {
            body: Some(body),
            headers: Vec::new(),
        }),
        ..FetchSpec::default()
    };
    let (headers, mut body) = fetch
        .get(&spec)
        .await
        .map_err(|error| refused(error.to_string()))?;
    let mut answer = Vec::new();
    let mut buffer = vec![0; 64 << 10];
    loop {
        let read = read_body(&mut body, &mut buffer)
            .await
            .map_err(|error| refused(error.to_string()))?;
        if read == 0 {
            break;
        }
        answer.extend_from_slice(&buffer[..read]);
        if answer.len() > MAX_ANSWER_BYTES {
            return Err(refused(format!("more than {MAX_ANSWER_BYTES} bytes")));
        }
    }
    match headers.status {
        200 => {}
        // No LFS here: what looks like pointers is nobody's.
        404 | 501 => return Ok(BTreeMap::new()),
        status => return Err(refused(format!("HTTP status {status}"))),
    }
    // serde's message may quote the answer, which holds signed URLs.
    let answer: BatchResponse = serde_json::from_slice(&answer)
        .map_err(|_| refused("not an answer of the LFS batch API".to_string()))?;
    located(objects, answer).map_err(refused)
}

/// Where `answer` says each of `objects` is.
fn located(objects: &[Object], answer: BatchResponse) -> Result<BTreeMap<Hash, Href>, String> {
    if answer.transfer.is_some_and(|transfer| transfer != "basic") {
        return Err("a transfer agm did not offer".to_string());
    }
    let mut answers = BTreeMap::new();
    for object in answer.objects {
        answers.insert(object.oid.clone(), object);
    }
    let mut hrefs = BTreeMap::new();
    for object in objects {
        let oid = object.oid.to_hex();
        let answer = answers
            .remove(&oid)
            .ok_or_else(|| format!("no answer for the object {oid}"))?;
        match answer.error {
            // Not there, removed, or not what its pointer says.
            Some(error) if matches!(error.code, 404 | 410 | 422) => continue,
            Some(error) => {
                return Err(format!(
                    "the object {oid}: {} {}",
                    error.code,
                    error.message.escape_debug()
                ));
            }
            None => {}
        }
        let action = answer
            .actions
            .and_then(|actions| actions.download)
            .ok_or_else(|| format!("no download for the object {oid}"))?;
        let headers = action.header.unwrap_or_default().into_iter().collect();
        hrefs.insert(object.oid, (action.href, headers));
    }
    Ok(hrefs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(n: u8, size: u64) -> Object {
        Object {
            oid: Hash::of(&[n]),
            size,
        }
    }

    #[test]
    fn batches_are_bounded_in_number_and_bytes() {
        let many: Vec<Object> = (0..=200).map(|n| object(n, 1)).collect();
        let sizes =
            |objects: &[Object]| batches(objects).iter().map(|b| b.len()).collect::<Vec<_>>();
        assert_eq!(sizes(&many), [100, 100, 1]);
        assert_eq!(sizes(&[]), [0; 0]);
        let big = MAX_BATCH_BYTES;
        assert_eq!(
            sizes(&[
                object(0, big * 2),
                object(1, 1),
                object(2, big - 1),
                object(3, 1)
            ]),
            [1, 2, 1]
        );
    }

    #[test]
    fn an_answer_gives_locations_absences_or_a_refusal() {
        let (one, two) = (object(1, 10), object(2, 20));
        let answer = |text: &str| {
            let text = text
                .replace("ONE", &one.oid.to_hex())
                .replace("TWO", &two.oid.to_hex());
            located(&[one, two], serde_json::from_str(&text).unwrap())
        };
        let here = r#"{"oid":"ONE","size":10,"actions":{"download":{"href":"https://x/?s","header":{"A":"b"}}}}"#;
        let found = answer(&format!(
            r#"{{"objects":[{{"oid":"TWO","error":{{"code":404,"message":"no"}}}},{here}]}}"#
        ))
        .unwrap();
        assert_eq!(
            found.into_iter().collect::<Vec<_>>(),
            [(
                one.oid,
                (
                    "https://x/?s".to_string(),
                    vec![("A".to_string(), "b".to_string())]
                )
            )]
        );
        for (text, message) in [
            (format!(r#"{{"objects":[{here}]}}"#), "no answer for"),
            (
                format!(r#"{{"objects":[{here},{{"oid":"TWO"}}]}}"#),
                "no download for",
            ),
            (
                format!(
                    r#"{{"objects":[{here},{{"oid":"TWO","error":{{"code":403,"message":"quota"}}}}]}}"#
                ),
                "403 quota",
            ),
            (
                r#"{"transfer":"tus","objects":[]}"#.to_string(),
                "did not offer",
            ),
        ] {
            let error = answer(&text).unwrap_err();
            assert!(error.contains(message), "{error}");
            assert!(!error.contains("https://x"), "{error}");
        }
    }
}
