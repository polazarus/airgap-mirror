//! The online directory: its store, which holds the fetch indexes, channel
//! release lists and retired snapshots (DESIGN §11.3, "The phase 1a
//! commands").

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use agm_core::cjson;
use agm_core::store::{Hash, Store};
use agm_src_http::FetchIndex;
use serde::{Deserialize, Serialize};

use crate::Error;
use crate::config::{CONFIG_FILE, Config};

/// The online directory, opened.
pub struct Online {
    /// The directory.
    pub dir: PathBuf,
    /// Its configuration.
    pub config: Config,
    /// Its blob store.
    pub store: Store,
    /// More settings for the `git` this directory's syncs run (G2), after
    /// their own: none, but for the tests, which point git at a local
    /// upstream.
    pub git_settings: Vec<(String, String)>,
}

/// The directory that held a fetch index document per upstream before
/// store format 3 (R72).
const LEGACY_FETCH_INDEX_DIR: &str = "fetch-index";

/// Move the fetch index documents of a store of format 2 into the store's
/// table, once (R72): each `fetch-index/<upstream>.json` is read with the
/// old format's parser, written in one transaction, then removed, and the
/// directory with the last one. A run stopped between the two reads the
/// file again next time, and writes the same entries.
fn import_fetch_indexes(dir: &Path, store: &Store) -> Result<(), Error> {
    let legacy = dir.join(LEGACY_FETCH_INDEX_DIR);
    let entries = match fs::read_dir(&legacy) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::io(format!("reading {}", legacy.display()), error)),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| Error::io(format!("reading {}", legacy.display()), error))?
            .path();
        if let Some(upstream) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".json"))
        {
            files.push((upstream.to_string(), path));
        }
    }
    files.sort();
    for (upstream, path) in files {
        let text = fs::read_to_string(&path)
            .map_err(|error| Error::io(format!("reading {}", path.display()), error))?;
        FetchIndex::read_legacy(&text, Some(store.fetch_table(&upstream)))
            .and_then(|mut index| index.save().map(drop))
            .map_err(|error| Error::state(path.display().to_string(), error))?;
        fs::remove_file(&path)
            .map_err(|error| Error::io(format!("removing {}", path.display()), error))?;
    }
    // Something else in it is left for the operator, and the directory
    // with it.
    let _ = fs::remove_dir(&legacy);
    Ok(())
}

impl Online {
    /// Open the online directory `dir`, reading its configuration and
    /// creating the store and subdirectories when absent.
    ///
    /// # Errors
    /// Returns an error when the configuration cannot be read
    /// or parsed, or the store cannot be opened.
    pub fn open(dir: &Path) -> Result<Self, Error> {
        let path = dir.join(CONFIG_FILE);
        let text = fs::read_to_string(&path)
            .map_err(|error| Error::io(format!("reading {}", path.display()), error))?;
        let config = Config::parse(&text)
            .map_err(|error| Error::Config(format!("{}: {error}", path.display())))?;
        for sub in ["ages", "git", "names", "releases", "selection", "tmp"] {
            fs::create_dir_all(dir.join(sub)).map_err(|error| {
                Error::io(format!("creating {}", dir.join(sub).display()), error)
            })?;
        }
        let store = Store::open(&dir.join("store"))?;
        import_fetch_indexes(dir, &store)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            config,
            store,
            git_settings: Vec::new(),
        })
    }

    /// The directory for downloads in progress.
    #[must_use]
    pub fn tmp(&self) -> PathBuf {
        self.dir.join("tmp")
    }

    /// The fetch index of `repository`, a table of the store (R72): for
    /// apt and cargo, of an upstream (decision 38); for `http`, of the
    /// repository. Nothing is read until an entry is asked for.
    #[must_use]
    pub fn fetch_index(&self, repository: &str) -> FetchIndex {
        FetchIndex::on(self.store.fetch_table(repository))
    }

    /// Write the entries of `index` that changed since it was last saved.
    ///
    /// # Errors
    /// Returns an error when the store cannot be written.
    pub fn save_fetch_index(&self, index: &mut FetchIndex) -> Result<(), Error> {
        index.save().map(drop).map_err(Error::from)
    }

    /// The path of the ages document of a cargo repository: the age of
    /// every version of its live snapshot (decision 40, E6).
    #[must_use]
    pub(crate) fn ages_path(&self, repository: &str) -> PathBuf {
        self.dir.join("ages").join(format!("{repository}.json"))
    }

    /// The path of the names document of a cargo upstream, with its
    /// popularity list (A7, decision 38, E5).
    #[must_use]
    pub(crate) fn names_path(&self, upstream: &str) -> PathBuf {
        self.dir.join("names").join(format!("{upstream}.json"))
    }

    /// The path of the selection document of a `cargo`, `apt`, `rustup`,
    /// `github-release` or `git` repository (A5, B4, F2, F3, G2): keyed by the view, not
    /// the upstream (decision 38). Rustup's document is authoritative.
    ///
    /// `agm plan` reads it to plan the snapshot (A6); it is online state,
    /// not something that crosses the gap.
    #[must_use]
    pub fn selection_path(&self, repository: &str) -> PathBuf {
        self.dir
            .join("selection")
            .join(format!("{repository}.json"))
    }

    /// The release list of `channel`, empty when there is none yet.
    ///
    /// # Errors
    /// Returns an error when the file cannot be read or parsed.
    pub fn releases(&self, channel: &str) -> Result<ReleaseList, Error> {
        let path = self.releases_path(channel);
        match fs::read_to_string(&path) {
            Ok(text) => {
                let list: ReleaseList = cjson::from_reader(text.as_bytes())
                    .map_err(|error| Error::state(path.display().to_string(), error))?;
                if list.agm != RELEASES_FORMAT || list.channel != channel {
                    return Err(Error::state(
                        path.display().to_string(),
                        format!("not the release list of {channel}"),
                    ));
                }
                Ok(list)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ReleaseList {
                agm: RELEASES_FORMAT.to_string(),
                channel: channel.to_string(),
                releases: Vec::new(),
            }),
            Err(error) => Err(Error::io(format!("reading {}", path.display()), error)),
        }
    }

    /// Replace the release list of its channel.
    ///
    /// # Errors
    /// Returns an error when the file cannot be written.
    pub fn save_releases(&self, list: &ReleaseList) -> Result<(), Error> {
        let path = self.releases_path(&list.channel);
        let text = cjson::to_string(list)
            .map_err(|error| Error::state(path.display().to_string(), error))?;
        agm_core::fsio::write_atomic(&path, text.as_bytes())
            .map_err(|error| Error::io(format!("writing {}", path.display()), error))
    }

    /// The snapshots that left their history, whose structural blobs stay
    /// for `metadata_retention` (DESIGN §3.5).
    ///
    /// # Errors
    /// Returns an error when the file cannot be read or parsed.
    pub fn retired(&self) -> Result<Retired, Error> {
        let path = self.dir.join(RETIRED_FILE);
        match fs::read_to_string(&path) {
            Ok(text) => {
                let retired: Retired = cjson::from_reader(text.as_bytes())
                    .map_err(|error| Error::state(path.display().to_string(), error))?;
                if retired.agm != RETIRED_FORMAT {
                    return Err(Error::state(
                        path.display().to_string(),
                        "not a list of retired snapshots",
                    ));
                }
                Ok(retired)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Retired {
                agm: RETIRED_FORMAT.to_string(),
                snapshots: Vec::new(),
            }),
            Err(error) => Err(Error::io(format!("reading {}", path.display()), error)),
        }
    }

    /// Replace the list of retired snapshots.
    ///
    /// # Errors
    /// Returns an error when the file cannot be written.
    pub fn save_retired(&self, retired: &Retired) -> Result<(), Error> {
        let path = self.dir.join(RETIRED_FILE);
        let text = cjson::to_string(retired)
            .map_err(|error| Error::state(path.display().to_string(), error))?;
        agm_core::fsio::write_atomic(&path, text.as_bytes())
            .map_err(|error| Error::io(format!("writing {}", path.display()), error))
    }

    fn releases_path(&self, channel: &str) -> PathBuf {
        self.dir.join("releases").join(format!("{channel}.json"))
    }
}

/// The file of retired snapshots in the online directory.
const RETIRED_FILE: &str = "retired.json";

/// The format tag of [`Retired`].
pub(crate) const RETIRED_FORMAT: &str = "retired/1";

/// The snapshots that left their history (DESIGN §3.5), oldest first.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Retired {
    /// Always [`RETIRED_FORMAT`].
    pub agm: String,
    /// The retired snapshots.
    pub snapshots: Vec<RetiredSnapshot>,
}

/// One snapshot that left its history.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RetiredSnapshot {
    /// Its repository.
    pub repository: String,
    /// Its sequence number.
    #[serde(deserialize_with = "cjson::int53")]
    pub seq: u64,
    /// Its root id, as hex.
    pub root: Hash,
    /// Its creation time, RFC 3339 UTC.
    pub created: String,
}

/// The format tag of a release list.
pub(crate) const RELEASES_FORMAT: &str = "releases/1";

/// A channel's releases, oldest first (protocol §5.6, "Online memory").
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseList {
    /// Always [`RELEASES_FORMAT`].
    pub agm: String,
    /// The channel name.
    pub channel: String,
    /// The releases, `n` = 1, 2, ….
    pub releases: Vec<Release>,
}

/// One release `R_n`: the snapshot of every repository at that point.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Release {
    /// The release number.
    #[serde(deserialize_with = "cjson::int53")]
    pub n: u64,
    /// The reference time of the export, RFC 3339 UTC.
    pub created: String,
    /// The bundle id of the volume that carried it.
    pub bundle: String,
    /// The snapshot of each repository, by id: a map.
    #[serde(deserialize_with = "cjson::unique_map")]
    pub snapshots: BTreeMap<String, ReleaseSnapshot>,
}

/// A repository's snapshot in a release.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseSnapshot {
    /// The snapshot's sequence number.
    #[serde(deserialize_with = "cjson::int53")]
    pub seq: u64,
    /// Its root id, as hex.
    pub root: Hash,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `fetch-index/1` document beside a store of format 2 goes into the
    /// store's table when the directory opens, once (R72): the file and its
    /// directory are gone after, and the entries read back.
    #[test]
    fn a_fetch_index_document_is_moved_into_the_store() {
        let dir = agm_testutil::TestDir::new("online-fetch-migration");
        fs::write(
            dir.join(CONFIG_FILE),
            "[repository.tools]\nkind = \"http\"\nurls = [\"https://example.test/a\"]\n",
        )
        .unwrap();
        drop(Online::open(&dir).unwrap());
        let hash = Hash::of(b"body").to_hex();
        fs::create_dir_all(dir.join(LEGACY_FETCH_INDEX_DIR)).unwrap();
        fs::write(
            dir.join(LEGACY_FETCH_INDEX_DIR).join("tools.json"),
            format!(
                "{{\"agm\":\"fetch-index/1\",\"entries\":[{{\"etag\":\"\\\"1\\\"\",\"last_modified\":null,\"sha256\":\"{hash}\",\"size\":4,\"url\":\"https://example.test/a\"}}]}}"
            ),
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        assert!(!dir.join(LEGACY_FETCH_INDEX_DIR).exists());
        let entry = online
            .fetch_index("tools")
            .get("https://example.test/a")
            .unwrap()
            .unwrap();
        assert_eq!((entry.size, entry.etag.as_deref()), (4, Some("\"1\"")));
        drop(online);
        // A damaged document stops the open and stays for the operator.
        fs::create_dir_all(dir.join(LEGACY_FETCH_INDEX_DIR)).unwrap();
        fs::write(dir.join(LEGACY_FETCH_INDEX_DIR).join("tools.json"), "{}").unwrap();
        assert!(Online::open(&dir).is_err());
        assert!(dir.join(LEGACY_FETCH_INDEX_DIR).join("tools.json").exists());
    }

    #[test]
    fn a_release_list_roundtrips() {
        let list = ReleaseList {
            agm: RELEASES_FORMAT.to_string(),
            channel: "weekly".to_string(),
            releases: vec![Release {
                n: 1,
                created: "2026-12-08T19:47:50Z".to_string(),
                bundle: "20261208T1947Z-3f2a9c1e".to_string(),
                snapshots: BTreeMap::from([(
                    "misc".to_string(),
                    ReleaseSnapshot {
                        seq: 1,
                        root: Hash::of(b"root"),
                    },
                )]),
            }],
        };
        let text = cjson::to_string(&list).unwrap();
        // The bytes, in the order DESIGN §3.3 declares.
        assert_eq!(
            text,
            format!(
                concat!(
                    r#"{{"agm":"releases/1","channel":"weekly","releases":[{{"n":1,"#,
                    r#""created":"2026-12-08T19:47:50Z","bundle":"20261208T1947Z-3f2a9c1e","#,
                    r#""snapshots":{{"misc":{{"seq":1,"root":"{root}"}}}}}}]}}"#
                ),
                root = Hash::of(b"root")
            )
        );
        let parse = |text: &str| cjson::from_reader::<_, ReleaseList>(text.as_bytes());
        assert_eq!(parse(&text).unwrap(), list);
        assert!(parse(&text.replace("\"n\"", "\"m\"")).is_err());
        let retired = Retired {
            agm: RETIRED_FORMAT.to_string(),
            snapshots: vec![RetiredSnapshot {
                repository: "misc".to_string(),
                seq: 1,
                root: Hash::of(b"root"),
                created: "2026-12-08T19:47:50Z".to_string(),
            }],
        };
        assert_eq!(
            cjson::to_string(&retired).unwrap(),
            format!(
                concat!(
                    r#"{{"agm":"retired/1","snapshots":[{{"repository":"misc","seq":1,"#,
                    r#""root":"{root}","created":"2026-12-08T19:47:50Z"}}]}}"#
                ),
                root = Hash::of(b"root")
            )
        );
    }
}
