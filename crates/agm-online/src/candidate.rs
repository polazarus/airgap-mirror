//! `agm candidate` (J3, protocol §9.5): the fetch host's run, written for
//! the sign hosts as `candidate-<id>/`.
//!
//! A candidate is a recorded sync (J2, `crate::record`), the plan after it,
//! and the transitions an export would write, with the configuration and
//! the state the run started from. It records no transition and no
//! release: those are the sign host's, whose state comes back to the
//! fetch host (J13, decision 71).
//!
//! `candidate.json` is `candidate/1`, CJSON, fields in the order of
//! protocol §9.5; [`read`] takes it back strictly and bounded, for a sign
//! host (J4) and the tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use agm_core::cjson;
use agm_core::store::Hash;
use agm_core::volume::Base;
use agm_fetch::Engine;
use agm_src_http::Fetcher;
use serde::{Deserialize, Serialize};

use crate::dir::Online;
use crate::error::Error;
use crate::record::{CratesDump, Outcome, Record};
use crate::release::ExportKind;
use crate::sync::SyncReport;

/// The format tag of `candidate.json`.
pub const FORMAT: &str = "candidate/1";
/// The name of the document in a candidate directory.
pub const CANDIDATE_FILE: &str = "candidate.json";
/// The most bytes `candidate.json` may have.
pub const MAX_BYTES: u64 = 256 << 20;
/// The most requests a candidate may record.
pub const MAX_REQUESTS: usize = 4_000_000;
/// The longest URL a request may have, in bytes.
pub const MAX_URL: usize = 2048;
/// The longest message of a failed request, in bytes.
pub const MAX_MESSAGE: usize = 4096;

/// What a candidate proposes: which export its transitions are those of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Export {
    /// A seed: every repository from nothing.
    Seed,
    /// A release of this channel.
    Channel(String),
}

/// One file or state entry and the SHA-256 that stands for it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Digest {
    /// Its path or name (protocol §9.5).
    pub name: String,
    /// Its SHA-256.
    pub sha256: Hash,
}

/// One proposed transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proposed {
    /// The repository.
    pub repository: String,
    /// Its bases, `None` for from nothing.
    pub bases: Vec<Option<Base>>,
    /// Its result.
    pub result: Base,
}

/// A candidate: everything `candidate.json` holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// The reference time, RFC 3339 UTC.
    pub at: String,
    /// Which export the transitions are those of.
    pub export: Export,
    /// The configuration the run read, sorted by path.
    pub config: Vec<Digest>,
    /// The state the run started from, sorted by name.
    pub state: Vec<Digest>,
    /// The run's requests.
    pub record: Record,
    /// The proposed transitions, in repository order.
    pub transitions: Vec<Proposed>,
}

/// What [`write`] did.
#[derive(Debug)]
pub struct Written {
    /// The candidate directory.
    pub path: PathBuf,
    /// The recorded sync's report.
    pub report: SyncReport,
    /// The plan's lines.
    pub plan: Vec<String>,
    /// The candidate.
    pub candidate: Candidate,
    /// How many blobs `blobs/` holds, and their bytes.
    pub blobs: (u64, u64),
}

/// The configuration files of `online`, sorted (protocol §9.5, `config`):
/// `agm.toml`, each apt keyring, and each file a lockfile or requirement
/// pattern matches, each with the SHA-256 of its bytes.
///
/// # Errors
/// Returns an error when a file cannot be read or a pattern expanded.
pub fn config_digests(online: &Online) -> Result<Vec<Digest>, Error> {
    let mut paths = BTreeSet::from([PathBuf::from(crate::config::CONFIG_FILE)]);
    for repository in online.config.repositories.values() {
        if let Some(apt) = repository.apt() {
            paths.insert(apt.keyring.clone());
        }
        let patterns: &[String] = match (repository.cargo(), repository.pypi()) {
            (Some(cargo), _) => &cargo.lockfiles,
            (_, Some(pypi)) => &pypi.requirements,
            _ => &[],
        };
        for pattern in patterns {
            for found in crate::cargo::expand(&online.dir, pattern)? {
                let relative = found.strip_prefix(&online.dir).unwrap_or(&found);
                paths.insert(relative.to_path_buf());
            }
        }
    }
    let mut digests = Vec::new();
    for path in paths {
        let full = online.dir.join(&path);
        let bytes = fs::read(&full)
            .map_err(|error| Error::io(format!("reading {}", full.display()), error))?;
        digests.push(Digest {
            name: path.to_string_lossy().into_owned(),
            sha256: Hash::of(&bytes),
        });
    }
    digests.sort();
    Ok(digests)
}

/// The directories of state files, and the single state files (protocol
/// §9.5, `state`).
pub(crate) const STATE_DIRS: [&str; 4] = ["selection", "ages", "names", "releases"];
pub(crate) const STATE_FILES: [&str; 3] = [
    "retired.json",
    "github-api-budget.json",
    "trust-statements.json",
];

/// The state of `online`, sorted by name (protocol §9.5, `state`).
///
/// # Errors
/// Returns an error when a file or the store cannot be read.
pub fn state_digests(online: &Online) -> Result<Vec<Digest>, Error> {
    let mut digests = Vec::new();
    let read = |path: &Path| {
        fs::read(path).map_err(|error| Error::io(format!("reading {}", path.display()), error))
    };
    for dir in STATE_DIRS {
        let Ok(entries) = fs::read_dir(online.dir.join(dir)) else {
            continue;
        };
        for entry in entries {
            let entry = entry.map_err(|error| Error::io(format!("reading {dir}/"), error))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            // agm writes these names in lower case: `selection/x.JSON` is
            // not state, as `agm` never reads it.
            let path = entry.path();
            if path.extension() == Some(std::ffi::OsStr::new("json")) && path.is_file() {
                digests.push(Digest {
                    name: format!("{dir}/{name}"),
                    sha256: Hash::of(&read(&path)?),
                });
            }
        }
    }
    for file in STATE_FILES {
        let path = online.dir.join(file);
        if path.is_file() {
            digests.push(Digest {
                name: file.to_string(),
                sha256: Hash::of(&read(&path)?),
            });
        }
    }
    for repository in online.store.histories()? {
        for (name, record) in [
            ("history", online.store.history(&repository)?),
            ("snapshots", online.store.snapshots(&repository)?),
        ] {
            if let Some(record) = record {
                let text = record
                    .to_cjson()
                    .map_err(|error| Error::state(format!("{name}/{repository}"), error))?;
                digests.push(Digest {
                    name: format!("{name}/{repository}"),
                    sha256: Hash::of(text.as_bytes()),
                });
            }
        }
    }
    let ids: BTreeSet<&String> = online
        .config
        .upstreams
        .keys()
        .chain(online.config.repositories.keys())
        .collect();
    for id in ids {
        let mut hasher = Hash::hasher();
        let mut any = false;
        online.store.fetch_table(id).walk(&mut |url, value| {
            any = true;
            hasher.update(url.as_bytes());
            hasher.update(b"\n");
            hasher.update(value);
            hasher.update(b"\n");
            Ok(())
        })?;
        if any {
            digests.push(Digest {
                name: format!("fetch-index/{id}"),
                sha256: hasher.finish().0,
            });
        }
    }
    digests.sort();
    Ok(digests)
}

/// The blobs a candidate carries (protocol §9.5, `blobs/`): the bodies of
/// its requests but the unchanged ones, and its transitions' payload files.
pub(crate) fn carried(record: &Record, files: impl IntoIterator<Item = Hash>) -> BTreeSet<Hash> {
    let mut blobs: BTreeSet<Hash> = record
        .requests()
        .values()
        .flat_map(|outcome| match outcome {
            Outcome::Body { sha256, .. } => vec![*sha256],
            Outcome::Response { body, .. } => body.iter().map(|(hash, _)| *hash).collect(),
            Outcome::CratesDump(dump) => std::iter::once(dump.names.0)
                .chain(dump.popularity.iter().map(|((hash, _), _)| *hash))
                .collect(),
            Outcome::Unchanged { .. } | Outcome::Status { .. } | Outcome::Failed { .. } => {
                Vec::new()
            }
        })
        .collect();
    blobs.extend(files);
    blobs
}

/// Run the fetch host's part (protocol §9.5): a recorded sync of `online`
/// at `at` through `engine`, its plan, the transitions an `export` would
/// write, and the candidate in a new directory below `to`.
///
/// # Errors
/// Returns an error when the configuration, the state or the store cannot
/// be read, the sync or the plan fails as a whole, or the candidate cannot
/// be written. A failed view is in the report, and in the record.
pub fn write(
    online: &Online,
    export: &Export,
    at: &str,
    engine: &Engine<impl Fetcher>,
    to: &Path,
) -> Result<Written, Error> {
    let now: jiff::Timestamp = at
        .parse()
        .map_err(|error| Error::Config(format!("reference time {at:?}: {error}")))?;
    let config = config_digests(online)?;
    let state = state_digests(online)?;
    let token = crate::sync::github_token_from_environment();
    let (report, record) = crate::sync::sync_recording(online, now, engine, token)?;
    let plan = crate::release::plan(online, at)?;
    let kind = match export {
        Export::Seed => ExportKind::Seed,
        Export::Channel(name) => ExportKind::Channel(name.clone()),
    };
    let current = crate::release::latest_snapshots(online)?;
    let mut declared = BTreeSet::new();
    let (transitions, _) = crate::release::transitions_of(online, &kind, &current, &mut declared)?;
    let blobs = carried(
        &record,
        transitions
            .iter()
            .flat_map(|transition| transition.files.iter().map(|file| file.sha256)),
    );
    let candidate = Candidate {
        at: at.to_string(),
        export: export.clone(),
        config,
        state,
        record,
        transitions: transitions
            .into_iter()
            .map(|transition| Proposed {
                repository: transition.repository,
                bases: transition.bases,
                result: transition.result,
            })
            .collect(),
    };
    let (path, count, bytes) = write_dir(online, &candidate, &blobs, to)?;
    Ok(Written {
        path,
        report,
        plan,
        candidate,
        blobs: (count, bytes),
    })
}

/// Write `candidate` and `blobs` from `online`'s store as
/// `to/candidate-<id>/`, through a temporary directory renamed whole: the
/// path, and how many blobs and bytes.
fn write_dir(
    online: &Online,
    candidate: &Candidate,
    blobs: &BTreeSet<Hash>,
    to: &Path,
) -> Result<(PathBuf, u64, u64), Error> {
    let bytes = to_bytes(candidate)?;
    let id = Hash::of(&bytes).to_hex()[..16].to_string();
    let path = to.join(format!("candidate-{id}"));
    if path.exists() {
        return Err(Error::Export(format!("{} exists", path.display())));
    }
    let partial = to.join(format!(".candidate-{id}.partial"));
    let io_error =
        |what: &Path, error: io::Error| Error::io(format!("writing {}", what.display()), error);
    if partial.exists() {
        fs::remove_dir_all(&partial).map_err(|error| io_error(&partial, error))?;
    }
    let mut total = 0u64;
    for hash in blobs {
        let hex = hash.to_hex();
        let dir = partial.join("blobs").join(&hex[..2]);
        fs::create_dir_all(&dir).map_err(|error| io_error(&dir, error))?;
        let file = dir.join(&hex);
        let mut reader = online
            .store
            .open_blob(hash)?
            .ok_or_else(|| Error::state(hex.clone(), "a carried blob is not in the store"))?;
        let mut out = fs::File::create(&file).map_err(|error| io_error(&file, error))?;
        total += io::copy(&mut reader, &mut out).map_err(|error| io_error(&file, error))?;
        out.sync_all().map_err(|error| io_error(&file, error))?;
    }
    let document = partial.join(CANDIDATE_FILE);
    fs::create_dir_all(&partial).map_err(|error| io_error(&partial, error))?;
    fs::write(&document, &bytes).map_err(|error| io_error(&document, error))?;
    fs::rename(&partial, &path).map_err(|error| io_error(&path, error))?;
    Ok((path, blobs.len() as u64, total))
}

// The document, as serde types in the order of protocol §9.5.

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    agm: String,
    at: String,
    export: ExportDoc,
    config: Vec<ConfigDoc>,
    state: Vec<StateDoc>,
    requests: Vec<RequestDoc>,
    transitions: Vec<TransitionDoc>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum ExportDoc {
    Seed(SeedTag),
    Channel(ChannelDoc),
}

#[derive(Serialize, Deserialize)]
enum SeedTag {
    #[serde(rename = "seed")]
    Seed,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChannelDoc {
    channel: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigDoc {
    path: String,
    sha256: Hash,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateDoc {
    name: String,
    sha256: Hash,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BlobDoc {
    sha256: Hash,
    #[serde(deserialize_with = "cjson::int53")]
    size: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "kebab-case", deny_unknown_fields)]
enum RequestDoc {
    Body {
        url: String,
        sha256: Hash,
        #[serde(deserialize_with = "cjson::int53")]
        size: u64,
        #[serde(
            default,
            deserialize_with = "cjson::some",
            skip_serializing_if = "Option::is_none"
        )]
        etag: Option<String>,
        #[serde(
            default,
            deserialize_with = "cjson::some",
            skip_serializing_if = "Option::is_none"
        )]
        last_modified: Option<String>,
    },
    Unchanged {
        url: String,
        sha256: Hash,
        #[serde(deserialize_with = "cjson::int53")]
        size: u64,
    },
    Status {
        url: String,
        status: u16,
    },
    Failed {
        url: String,
        message: String,
    },
    Response {
        url: String,
        status: u16,
        #[serde(
            default,
            deserialize_with = "cjson::some",
            skip_serializing_if = "Option::is_none"
        )]
        etag: Option<String>,
        #[serde(
            default,
            deserialize_with = "cjson::some",
            skip_serializing_if = "Option::is_none"
        )]
        last_modified: Option<String>,
        headers: BTreeMap<String, String>,
        #[serde(
            default,
            deserialize_with = "cjson::some",
            skip_serializing_if = "Option::is_none"
        )]
        sha256: Option<Hash>,
        #[serde(
            default,
            deserialize_with = "some_int53",
            skip_serializing_if = "Option::is_none"
        )]
        size: Option<u64>,
    },
    CratesDump {
        url: String,
        names: BlobDoc,
        #[serde(
            default,
            deserialize_with = "cjson::some",
            skip_serializing_if = "Option::is_none"
        )]
        popularity: Option<BlobDoc>,
        #[serde(deserialize_with = "cjson::int53")]
        crates: u64,
        #[serde(
            default,
            deserialize_with = "some_int53",
            skip_serializing_if = "Option::is_none"
        )]
        left_out: Option<u64>,
    },
}

/// An optional integer CJSON can hold, present only as a number.
fn some_int53<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    cjson::int53(deserializer).map(Some)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransitionDoc {
    repository: String,
    bases: Vec<Option<BaseDoc>>,
    result: BaseDoc,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BaseDoc {
    #[serde(deserialize_with = "cjson::int53")]
    seq: u64,
    root: Hash,
}

impl From<&Base> for BaseDoc {
    fn from(base: &Base) -> Self {
        Self {
            seq: base.seq,
            root: base.root,
        }
    }
}

impl From<BaseDoc> for Base {
    fn from(base: BaseDoc) -> Self {
        Self {
            seq: base.seq,
            root: base.root,
        }
    }
}

fn request_doc(url: &str, outcome: &Outcome) -> RequestDoc {
    let url = url.to_string();
    match outcome.clone() {
        Outcome::Body {
            sha256,
            size,
            etag,
            last_modified,
        } => RequestDoc::Body {
            url,
            sha256,
            size,
            etag,
            last_modified,
        },
        Outcome::Unchanged { sha256, size } => RequestDoc::Unchanged { url, sha256, size },
        Outcome::Status { status } => RequestDoc::Status { url, status },
        Outcome::Failed { message } => RequestDoc::Failed { url, message },
        Outcome::Response {
            status,
            etag,
            last_modified,
            headers,
            body,
        } => RequestDoc::Response {
            url,
            status,
            etag,
            last_modified,
            headers,
            sha256: body.map(|(hash, _)| hash),
            size: body.map(|(_, size)| size),
        },
        Outcome::CratesDump(dump) => RequestDoc::CratesDump {
            url,
            names: BlobDoc {
                sha256: dump.names.0,
                size: dump.names.1,
            },
            popularity: dump
                .popularity
                .map(|((sha256, size), _)| BlobDoc { sha256, size }),
            crates: dump.crates,
            left_out: dump.popularity.map(|(_, left_out)| left_out),
        },
    }
}

/// The URL and outcome of a request read back, or why it is refused.
fn request_of(doc: RequestDoc) -> Result<(String, Outcome), String> {
    Ok(match doc {
        RequestDoc::Body {
            url,
            sha256,
            size,
            etag,
            last_modified,
        } => (
            url,
            Outcome::Body {
                sha256,
                size,
                etag,
                last_modified,
            },
        ),
        RequestDoc::Unchanged { url, sha256, size } => (url, Outcome::Unchanged { sha256, size }),
        RequestDoc::Status { url, status } => (url, Outcome::Status { status }),
        RequestDoc::Failed { url, message } => {
            if message.len() > MAX_MESSAGE {
                return Err(format!("{url}: a message of more than {MAX_MESSAGE} bytes"));
            }
            (url, Outcome::Failed { message })
        }
        RequestDoc::Response {
            url,
            status,
            etag,
            last_modified,
            headers,
            sha256,
            size,
        } => {
            let body = match (sha256, size) {
                (Some(hash), Some(size)) => Some((hash, size)),
                (None, None) => None,
                _ => return Err(format!("{url}: a body needs both sha256 and size")),
            };
            if headers
                .keys()
                .any(|name| !crate::record::RECORDED_HEADERS.contains(&name.as_str()))
            {
                return Err(format!("{url}: a header that is not recorded"));
            }
            (
                url,
                Outcome::Response {
                    status,
                    etag,
                    last_modified,
                    headers,
                    body,
                },
            )
        }
        RequestDoc::CratesDump {
            url,
            names,
            popularity,
            crates,
            left_out,
        } => {
            let popularity = match (popularity, left_out) {
                (Some(list), Some(left_out)) => Some(((list.sha256, list.size), left_out)),
                (None, None) => None,
                _ => return Err(format!("{url}: popularity and left_out go together")),
            };
            (
                url,
                Outcome::CratesDump(CratesDump {
                    names: (names.sha256, names.size),
                    crates,
                    popularity,
                }),
            )
        }
    })
}

/// `candidate` as `candidate.json`'s bytes.
///
/// # Errors
/// Returns an error when a value cannot be CJSON (an integer of `2^53` or
/// more).
pub fn to_bytes(candidate: &Candidate) -> Result<Vec<u8>, Error> {
    let document = Document {
        agm: FORMAT.to_string(),
        at: candidate.at.clone(),
        export: match &candidate.export {
            Export::Seed => ExportDoc::Seed(SeedTag::Seed),
            Export::Channel(channel) => ExportDoc::Channel(ChannelDoc {
                channel: channel.clone(),
            }),
        },
        config: candidate
            .config
            .iter()
            .map(|digest| ConfigDoc {
                path: digest.name.clone(),
                sha256: digest.sha256,
            })
            .collect(),
        state: candidate
            .state
            .iter()
            .map(|digest| StateDoc {
                name: digest.name.clone(),
                sha256: digest.sha256,
            })
            .collect(),
        requests: candidate
            .record
            .requests()
            .iter()
            .map(|(url, outcome)| request_doc(url, outcome))
            .collect(),
        transitions: candidate
            .transitions
            .iter()
            .map(|proposed| TransitionDoc {
                repository: proposed.repository.clone(),
                bases: proposed
                    .bases
                    .iter()
                    .map(|base| base.as_ref().map(BaseDoc::from))
                    .collect(),
                result: BaseDoc::from(&proposed.result),
            })
            .collect(),
    };
    cjson::to_vec(&document).map_err(|error| Error::Export(format!("candidate.json: {error}")))
}

/// `candidate.json` read back from `reader`, strictly and bounded
/// (protocol §9.5): a proposal to check, not a trusted document.
///
/// # Errors
/// Returns a message when the document is too big, is not `candidate/1`,
/// has an unknown or missing field, or breaks an order or a bound.
pub fn read(reader: impl io::Read) -> Result<Candidate, String> {
    let mut bounded = reader.take(MAX_BYTES + 1);
    let mut bytes = Vec::new();
    bounded
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(format!("more than {MAX_BYTES} bytes"));
    }
    let document: Document =
        cjson::from_reader(bytes.as_slice()).map_err(|error| error.to_string())?;
    if document.agm != FORMAT {
        return Err(format!("not a {FORMAT}"));
    }
    if document.requests.len() > MAX_REQUESTS {
        return Err(format!("more than {MAX_REQUESTS} requests"));
    }
    let config: Vec<Digest> = document
        .config
        .into_iter()
        .map(|doc| Digest {
            name: doc.path,
            sha256: doc.sha256,
        })
        .collect();
    let state: Vec<Digest> = document
        .state
        .into_iter()
        .map(|doc| Digest {
            name: doc.name,
            sha256: doc.sha256,
        })
        .collect();
    for (field, list) in [("config", &config), ("state", &state)] {
        if list.windows(2).any(|pair| pair[0].name >= pair[1].name) {
            return Err(format!("{field} is not sorted, or names one entry twice"));
        }
    }
    let mut requests = BTreeMap::new();
    let mut last: Option<String> = None;
    for doc in document.requests {
        let (url, outcome) = request_of(doc)?;
        if url.len() > MAX_URL {
            return Err(format!("a URL of more than {MAX_URL} bytes"));
        }
        if last.as_ref().is_some_and(|last| *last >= url) {
            return Err("requests are not sorted by URL, or name one twice".to_string());
        }
        last = Some(url.clone());
        requests.insert(url, outcome);
    }
    let transitions = document
        .transitions
        .into_iter()
        .map(|doc| Proposed {
            repository: doc.repository,
            bases: doc
                .bases
                .into_iter()
                .map(|base| base.map(Base::from))
                .collect(),
            result: Base::from(doc.result),
        })
        .collect();
    Ok(Candidate {
        at: document.at,
        export: match document.export {
            ExportDoc::Seed(SeedTag::Seed) => Export::Seed,
            ExportDoc::Channel(ChannelDoc { channel }) => Export::Channel(channel),
        },
        config,
        state,
        record: Record::from_requests(requests),
        transitions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    fn hex(byte: u8) -> String {
        hash(byte).to_hex()
    }

    /// A candidate with every kind of outcome, one config file, one state
    /// entry, and a transition from nothing and one from a base.
    fn sample() -> Candidate {
        let mut requests = BTreeMap::new();
        requests.insert(
            "https://a.example/body".to_string(),
            Outcome::Body {
                sha256: hash(1),
                size: 10,
                etag: Some("\"e\"".to_string()),
                last_modified: None,
            },
        );
        requests.insert(
            "https://a.example/same".to_string(),
            Outcome::Unchanged {
                sha256: hash(2),
                size: 20,
            },
        );
        requests.insert(
            "https://a.example/gone".to_string(),
            Outcome::Status { status: 404 },
        );
        requests.insert(
            "https://a.example/reset".to_string(),
            Outcome::Failed {
                message: "connection reset".to_string(),
            },
        );
        requests.insert(
            "https://api.github.com/repos/o/r/releases".to_string(),
            Outcome::Response {
                status: 200,
                etag: None,
                last_modified: None,
                headers: BTreeMap::from([("x-ratelimit-remaining".to_string(), "59".to_string())]),
                body: Some((hash(3), 30)),
            },
        );
        requests.insert(
            "https://static.crates.io/db-dump.tar.gz".to_string(),
            Outcome::CratesDump(CratesDump {
                names: (hash(4), 40),
                crates: 7,
                popularity: Some(((hash(5), 50), 2)),
            }),
        );
        Candidate {
            at: "2027-01-01T00:00:00Z".to_string(),
            export: Export::Channel("weekly".to_string()),
            config: vec![Digest {
                name: "agm.toml".to_string(),
                sha256: hash(6),
            }],
            state: vec![Digest {
                name: "selection/tools.json".to_string(),
                sha256: hash(7),
            }],
            record: Record::from_requests(requests),
            transitions: vec![
                Proposed {
                    repository: "crates".to_string(),
                    bases: vec![None],
                    result: Base {
                        seq: 1,
                        root: hash(8),
                    },
                },
                Proposed {
                    repository: "tools".to_string(),
                    bases: vec![Some(Base {
                        seq: 3,
                        root: hash(9),
                    })],
                    result: Base {
                        seq: 4,
                        root: hash(10),
                    },
                },
            ],
        }
    }

    fn golden() -> String {
        format!(
            concat!(
                r#"{{"agm":"candidate/1","at":"2027-01-01T00:00:00Z","export":{{"channel":"weekly"}},"#,
                r#""config":[{{"path":"agm.toml","sha256":"{h6}"}}],"#,
                r#""state":[{{"name":"selection/tools.json","sha256":"{h7}"}}],"#,
                r#""requests":["#,
                r#"{{"outcome":"body","url":"https://a.example/body","sha256":"{h1}","size":10,"etag":"\"e\""}},"#,
                r#"{{"outcome":"status","url":"https://a.example/gone","status":404}},"#,
                r#"{{"outcome":"failed","url":"https://a.example/reset","message":"connection reset"}},"#,
                r#"{{"outcome":"unchanged","url":"https://a.example/same","sha256":"{h2}","size":20}},"#,
                r#"{{"outcome":"response","url":"https://api.github.com/repos/o/r/releases","status":200,"#,
                r#""headers":{{"x-ratelimit-remaining":"59"}},"sha256":"{h3}","size":30}},"#,
                r#"{{"outcome":"crates-dump","url":"https://static.crates.io/db-dump.tar.gz","#,
                r#""names":{{"sha256":"{h4}","size":40}},"popularity":{{"sha256":"{h5}","size":50}},"#,
                r#""crates":7,"left_out":2}}],"#,
                r#""transitions":[{{"repository":"crates","bases":[null],"result":{{"seq":1,"root":"{h8}"}}}},"#,
                r#"{{"repository":"tools","bases":[{{"seq":3,"root":"{h9}"}}],"result":{{"seq":4,"root":"{h10}"}}}}]}}"#,
            ),
            h1 = hex(1),
            h2 = hex(2),
            h3 = hex(3),
            h4 = hex(4),
            h5 = hex(5),
            h6 = hex(6),
            h7 = hex(7),
            h8 = hex(8),
            h9 = hex(9),
            h10 = hex(10),
        )
    }

    /// `candidate.json` is protocol §9.5's, field for field, and reads
    /// back to the same candidate.
    #[test]
    fn candidate_json_golden() {
        let bytes = to_bytes(&sample()).unwrap();
        assert_eq!(String::from_utf8(bytes.clone()).unwrap(), golden());
        assert_eq!(read(bytes.as_slice()).unwrap(), sample());
        let mut seed = sample();
        seed.export = Export::Seed;
        let bytes = to_bytes(&seed).unwrap();
        assert!(
            String::from_utf8(bytes.clone())
                .unwrap()
                .contains(r#""export":"seed","#)
        );
        assert_eq!(read(bytes.as_slice()).unwrap(), seed);
    }

    /// What is not `candidate/1`, or breaks a rule of protocol §9.5, is
    /// refused.
    #[test]
    fn a_candidate_that_breaks_a_rule_is_refused() {
        let text = golden();
        let refused = |text: &str, expected: &str| {
            let error = read(text.as_bytes()).map(|_| ()).expect_err(expected);
            assert!(error.contains(expected), "{expected:?} not in {error:?}");
        };
        refused(
            &text.replace("candidate/1", "candidate/2"),
            "not a candidate/1",
        );
        refused(
            &text.replace(r#""at":"#, r#""extra":1,"at":"#),
            "unknown field",
        );
        refused(
            &text.replace(r#""outcome":"status""#, r#""outcome":"moved""#),
            "unknown variant",
        );
        refused(&text.replace(r#","left_out":2"#, ""), "go together");
        refused(&text.replace(r#","size":30"#, ""), "both sha256 and size");
        refused(
            &text.replace("x-ratelimit-remaining", "authorization"),
            "not recorded",
        );
        refused(
            &text.replace("a.example/same", "a.example/aaa"),
            "not sorted",
        );
        refused(
            &text.replace(r#","etag":"\"e\"""#, r#","etag":null"#),
            "invalid type",
        );
        refused(
            &text.replace(r#""size":10"#, r#""size":9007199254740992"#),
            "2^53",
        );
        let long = format!("https://a.example/{}", "x".repeat(MAX_URL));
        refused(
            &text.replace("https://a.example/reset", &long),
            "URL of more than",
        );
        let message = "m".repeat(MAX_MESSAGE + 1);
        refused(
            &text.replace("connection reset", &message),
            "message of more than",
        );
        refused(&format!("{text}{{}}"), "trailing");
        // More bytes than the bound is refused before it is parsed.
        let big = io::repeat(b' ').take(MAX_BYTES + 1);
        assert!(read(big).unwrap_err().contains("more than"));
    }

    /// `blobs/` carries the bodies the requests used and the payload
    /// files, never an unchanged body.
    #[test]
    fn the_blobs_are_the_bodies_and_the_payload() {
        let blobs = carried(&sample().record, [hash(11)]);
        assert_eq!(
            blobs,
            BTreeSet::from([hash(1), hash(3), hash(4), hash(5), hash(11)])
        );
    }
}
