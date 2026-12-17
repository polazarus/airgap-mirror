//! The online directory: its store, fetch indexes, channel release lists
//! and retired snapshots (DESIGN §11.3, "The phase 1a commands").

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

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
        for sub in [
            "ages",
            "fetch-index",
            "names",
            "releases",
            "selection",
            "tmp",
        ] {
            fs::create_dir_all(dir.join(sub)).map_err(|error| {
                Error::io(format!("creating {}", dir.join(sub).display()), error)
            })?;
        }
        let store = Store::open(&dir.join("store"))?;
        Ok(Self {
            dir: dir.to_path_buf(),
            config,
            store,
        })
    }

    /// The directory for downloads in progress.
    #[must_use]
    pub fn tmp(&self) -> PathBuf {
        self.dir.join("tmp")
    }

    /// The fetch index of `repository`, empty when there is none yet: for
    /// apt and cargo, of an upstream (decision 38); for `http`, of the
    /// repository.
    ///
    /// # Errors
    /// Returns an error when the file cannot be read or parsed.
    pub fn fetch_index(&self, repository: &str) -> Result<FetchIndex, Error> {
        let path = self.fetch_index_path(repository);
        match fs::read_to_string(&path) {
            Ok(text) => FetchIndex::from_cjson(&text)
                .map_err(|error| Error::state(path.display().to_string(), error)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(FetchIndex::new()),
            Err(error) => Err(Error::io(format!("reading {}", path.display()), error)),
        }
    }

    /// Replace the fetch index of `repository`.
    ///
    /// # Errors
    /// Returns an error when the file cannot be written.
    pub fn save_fetch_index(&self, repository: &str, index: &FetchIndex) -> Result<(), Error> {
        let path = self.fetch_index_path(repository);
        agm_core::fsio::write_atomic_with(&path, |out| index.write_cjson(out))
            .map_err(|error| Error::io(format!("writing {}", path.display()), error))
    }

    fn fetch_index_path(&self, repository: &str) -> PathBuf {
        self.dir
            .join("fetch-index")
            .join(format!("{repository}.json"))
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

    /// The path of the selection document of a `cargo` or `apt` repository
    /// (A5, B4): keyed by the view, not the upstream (decision 38).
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
                let list: ReleaseList = serde_json::from_str(&text)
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
        let mut text = serde_json::to_string_pretty(list)
            .map_err(|error| Error::state(path.display().to_string(), error))?;
        text.push('\n');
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
                let retired: Retired = serde_json::from_str(&text)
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
        let mut text = serde_json::to_string_pretty(retired)
            .map_err(|error| Error::state(path.display().to_string(), error))?;
        text.push('\n');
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
    pub seq: u64,
    /// Its root id, as hex.
    #[serde(with = "hash_hex")]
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
    pub n: u64,
    /// The reference time of the export, RFC 3339 UTC.
    pub created: String,
    /// The bundle id of the volume that carried it.
    pub bundle: String,
    /// The snapshot of each repository, by id.
    pub snapshots: BTreeMap<String, ReleaseSnapshot>,
}

/// A repository's snapshot in a release.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseSnapshot {
    /// The snapshot's sequence number.
    pub seq: u64,
    /// Its root id, as hex.
    #[serde(with = "hash_hex")]
    pub root: Hash,
}

/// A [`Hash`] as 64 lowercase hex characters.
mod hash_hex {
    use agm_core::store::Hash;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(hash: &Hash, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hash.to_hex())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Hash, D::Error> {
        let text = String::deserialize(deserializer)?;
        Hash::from_hex(&text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let text = serde_json::to_string(&list).unwrap();
        assert_eq!(serde_json::from_str::<ReleaseList>(&text).unwrap(), list);
        assert!(serde_json::from_str::<ReleaseList>(&text.replace("\"n\"", "\"m\"")).is_err());
    }
}
