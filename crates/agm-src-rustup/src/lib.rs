//! Pure rustup metadata and snapshot-path planning (protocol §3.2–§3.3).
//!
//! This crate parses strict TOML v2 channel manifests, checks SHA-256
//! sidecar syntax, resolves explicit/dated/tracking/latest-N channel inputs,
//! and describes the raw URLs and served paths an online adapter must fetch.
//! It performs no network I/O and reads no clock. Maps and plans use sorted
//! iteration, and snapshot plans are deduplicated by served path.
//!
//! Channel manifests and their `.sha256`/`.asc` siblings are planned as raw
//! files. The `.asc` bytes are carried unchecked (decision 37); no sidecar
//! content is synthesized here. `manifests.txt` is an online selection input
//! only and never becomes a snapshot leaf. Installer helpers cover decision
//! 50's current and release-stable archive paths, including Windows `.exe`
//! names and the significant trailing slash at `https://sh.rustup.rs/`.
//!
//! Profile/component resolution and compression-format choice are exposed by
//! [`select_components`], with the approved host, availability and fallback
//! rules; [`affected`] says what the holes of a snapshot break,
//! and [`mirrored`] what it carries. Online
//! configuration, fetching and persistent state live in
//! `agm-online`.

mod affected;
mod channel;
mod checksum;
mod error;
mod manifest;
mod name;
mod plan;
mod select;
#[cfg(feature = "testing")]
pub mod testing;
mod version;

pub use affected::{
    Affected, Installer, Leaf, Mirrored, affected, installer, manifest_toolchain, mirrored,
};
pub use channel::{
    Channel, DIST_HOST, DatedChannel, INSTALLER_SCRIPT_HOST, LatestN, ManifestList,
    ManifestListEntry, ManifestRelease, ManifestSelection, Toolchain, dated_manifest_path,
    explicit_manifest_path, parse_manifests_txt, parse_toolchain, resolve_manifest_selection,
    tracking_manifest_path, versioned_manifest_path,
};
pub use checksum::{Sha256Sidecar, parse_sha256, parse_sha256_sidecar};
pub use error::Error;
pub use manifest::{
    Component, Manifest, ManifestVersion, Package, Profiles, ReleaseStable, Rename, Target,
    parse_manifest, parse_release_stable,
};
pub use name::{
    MAX_NAME_LEN, is_valid_channel_file_name, is_valid_component_name, is_valid_target,
};
pub use plan::{
    InstallerFilePair, PlanFile, SnapshotPlan, archived_installer, current_installer,
    installer_plan, installer_script_file, manifest_paths, plan_manifests, release_stable_file,
};
pub use select::{ComponentSelection, Format, Profile, select_components};
pub use version::{explicit_version_matches, is_valid_release_version};
