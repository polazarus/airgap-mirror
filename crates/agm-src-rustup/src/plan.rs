use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use agm_core::store::Hash;

use crate::Error;
use crate::channel::{
    Channel, DIST_HOST, INSTALLER_SCRIPT_HOST, ManifestRelease, ManifestSelection,
    dated_manifest_path, explicit_manifest_path, tracking_manifest_path, url_for_path,
    validate_channel_version, versioned_manifest_path,
};
use crate::manifest::ReleaseStable;
use crate::name::is_valid_target;
use crate::version::validate_stable;

/// One raw upstream file needed by a rustup snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFile {
    /// The exact HTTPS URL for the online fetcher.
    pub url: String,
    /// The scheme-less path in the snapshot tree, beginning with its host.
    pub path: String,
    /// The expected SHA-256 when metadata supplies one.
    pub sha256: Option<String>,
    /// The byte length when known; upstream rustup metadata leaves this `None`.
    pub size: Option<u64>,
}

impl PlanFile {
    /// Build a file from its URL and optional expected SHA-256.
    ///
    /// The served path is derived with the workspace's protocol §3.2 URL
    /// checks, and size is initialized to unknown.
    ///
    /// # Errors
    /// Returns [`Error::NotAnHttpsUrl`] for an unsafe URL and
    /// [`Error::Field`] for a malformed expected hash.
    pub fn new(url: impl Into<String>, sha256: Option<String>) -> Result<Self, Error> {
        let url = url.into();
        if let Some(hash) = &sha256 {
            Hash::from_hex(hash)
                .map_err(|_| Error::field("sha256", "expected 64 lowercase hex characters"))?;
        }
        let path = agm_core::url::served_path(&url)?.to_string();
        Ok(Self {
            url,
            path,
            sha256,
            size: None,
        })
    }
}

/// A sorted, deduplicated set of raw files for a snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotPlan {
    files: Vec<PlanFile>,
}

impl SnapshotPlan {
    /// Validate, sort, and deduplicate files by served path.
    ///
    /// Repeating an identical file is harmless. If one copy knows a hash or
    /// size, that value is retained; conflicting URLs, hashes, or sizes are
    /// refused rather than silently choosing one.
    ///
    /// # Errors
    /// Returns an error for an unsafe URL/hash, a path that differs from its
    /// URL, or conflicting duplicate files.
    pub fn new(files: impl IntoIterator<Item = PlanFile>) -> Result<Self, Error> {
        let mut by_path: BTreeMap<String, PlanFile> = BTreeMap::new();
        for file in files {
            let actual_path = agm_core::url::served_path(&file.url)?.to_string();
            if actual_path != file.path {
                return Err(Error::field(
                    "path",
                    format!("{file:?} does not match its URL's served path"),
                ));
            }
            if let Some(hash) = &file.sha256 {
                Hash::from_hex(hash)
                    .map_err(|_| Error::field("sha256", "expected 64 lowercase hex characters"))?;
            }
            match by_path.get_mut(&file.path) {
                None => {
                    by_path.insert(file.path.clone(), file);
                }
                Some(existing) => merge_file(existing, file)?,
            }
        }
        Ok(Self {
            files: by_path.into_values().collect(),
        })
    }

    /// The files sorted strictly by served path.
    #[must_use]
    pub fn files(&self) -> &[PlanFile] {
        &self.files
    }

    /// Consume the plan and return its sorted files.
    #[must_use]
    pub fn into_files(self) -> Vec<PlanFile> {
        self.files
    }

    /// The number of distinct served paths.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether this plan has no files.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Merge another plan without changing either input on an error.
    ///
    /// # Errors
    /// Returns [`Error::ConflictingPlanFile`] when shared paths disagree.
    pub fn extend(&mut self, other: &Self) -> Result<(), Error> {
        let merged = Self::new(
            self.files
                .iter()
                .cloned()
                .chain(other.files.iter().cloned()),
        )?;
        self.files = merged.files;
        Ok(())
    }
}

/// Merge one duplicate into the file already stored for its path.
fn merge_file(existing: &mut PlanFile, file: PlanFile) -> Result<(), Error> {
    if existing.url != file.url {
        return Err(Error::ConflictingPlanFile(file.path));
    }
    merge_optional(&mut existing.sha256, file.sha256, &file.path)?;
    merge_optional(&mut existing.size, file.size, &file.path)?;
    Ok(())
}

/// Merge an optional integrity/value field, refusing two different values.
fn merge_optional<T: PartialEq>(
    existing: &mut Option<T>,
    new: Option<T>,
    path: &str,
) -> Result<(), Error> {
    match (&*existing, new) {
        (Some(_) | None, None) => {}
        (None, Some(new)) => *existing = Some(new),
        (Some(old), Some(new)) => {
            if *old != new {
                return Err(Error::ConflictingPlanFile(path.to_string()));
            }
        }
    }
    Ok(())
}

/// Return every distinct manifest alias required by a resolved selection.
///
/// Explicit and dated-only selections retain only their own path. Resolved
/// tracking/latest-N releases receive dated-channel and top-level versioned
/// paths; only the newest release of each channel receives the canonical
/// tracking path (decision 48). The returned set is sorted and `manifests.txt`
/// is never included.
///
/// # Errors
/// Returns [`Error::EmptySelection`] for no releases and
/// [`Error::InvalidVersion`] for hand-built unsafe release metadata.
pub fn manifest_paths(selection: &ManifestSelection) -> Result<BTreeSet<String>, Error> {
    Ok(manifest_alias_groups(selection)?.into_keys().collect())
}

/// Map every required alias path to the release whose bytes it must carry.
fn manifest_alias_groups(selection: &ManifestSelection) -> Result<BTreeMap<String, String>, Error> {
    let mut groups = BTreeMap::new();
    match selection {
        ManifestSelection::ExplicitVersion(version) => {
            let path = explicit_manifest_path(version)?;
            insert_alias_group(&mut groups, path, format!("explicit {version}"))?;
        }
        ManifestSelection::Dated(dated) => {
            let path = dated_manifest_path(*dated);
            insert_alias_group(
                &mut groups,
                path,
                format!("dated {} {}", dated.channel, dated.date),
            )?;
        }
        ManifestSelection::Releases(releases) => {
            if releases.is_empty() {
                return Err(Error::EmptySelection);
            }
            let mut by_channel: BTreeMap<Channel, BTreeSet<ManifestRelease>> = BTreeMap::new();
            for release in releases {
                validate_channel_version(release.channel, &release.version)?;
                by_channel
                    .entry(release.channel)
                    .or_default()
                    .insert(release.clone());
            }
            for (channel, releases) in by_channel {
                let Some(newest) = releases.iter().next_back() else {
                    return Err(Error::EmptySelection);
                };
                let newest_group = release_group(newest);
                for release in &releases {
                    let group = release_group(release);
                    let dated = crate::channel::DatedChannel {
                        channel,
                        date: release.date,
                    };
                    insert_alias_group(&mut groups, dated_manifest_path(dated), group.clone())?;
                    insert_alias_group(
                        &mut groups,
                        versioned_manifest_path(&release.version)?,
                        group,
                    )?;
                }
                insert_alias_group(&mut groups, tracking_manifest_path(channel), newest_group)?;
            }
        }
    }
    Ok(groups)
}

/// The stable identity used to compare hashes across one release's aliases.
fn release_group(release: &ManifestRelease) -> String {
    format!("{} {} {}", release.channel, release.date, release.version)
}

/// Insert one alias/group relation, refusing a path shared by two releases.
fn insert_alias_group(
    groups: &mut BTreeMap<String, String>,
    path: String,
    group: String,
) -> Result<(), Error> {
    match groups.entry(path) {
        Entry::Occupied(entry) => {
            if entry.get() != &group {
                return Err(Error::ConflictingPlanFile(entry.key().clone()));
            }
        }
        Entry::Vacant(entry) => {
            entry.insert(group);
        }
    }
    Ok(())
}

/// Plan each manifest alias and its own `.sha256` and `.asc` siblings.
///
/// `manifest_hashes` maps every required manifest served path to the hash
/// verified from **that alias's own** sidecar. The online caller constructs
/// an entry only after fetching that alias's manifest, `.sha256`, and `.asc`
/// and checking the manifest bytes. This pure boundary checks exact alias
/// coverage and equal hashes across aliases of each release; it performs no
/// I/O. Different releases in latest-N may have different hashes. Sidecar
/// files themselves have no prefetch hash, no sidecar bytes are synthesized,
/// and `.asc` files are carried unchecked (decision 37).
///
/// # Errors
/// Returns [`Error::ManifestAliasSet`] for missing or unexpected aliases,
/// [`Error::ManifestHashMismatch`] when one release's aliases disagree, and
/// errors from [`manifest_alias_groups`], [`PlanFile::new`], or
/// [`SnapshotPlan::new`].
pub fn plan_manifests(
    selection: &ManifestSelection,
    manifest_hashes: &BTreeMap<String, String>,
) -> Result<SnapshotPlan, Error> {
    let groups = manifest_alias_groups(selection)?;
    let missing: Vec<String> = groups
        .keys()
        .filter(|path| !manifest_hashes.contains_key(*path))
        .cloned()
        .collect();
    let unexpected: Vec<String> = manifest_hashes
        .keys()
        .filter(|path| !groups.contains_key(*path))
        .cloned()
        .collect();
    if !missing.is_empty() || !unexpected.is_empty() {
        return Err(Error::ManifestAliasSet {
            missing,
            unexpected,
        });
    }

    let mut release_hashes: BTreeMap<String, String> = BTreeMap::new();
    let mut files = Vec::new();
    for (path, release) in groups {
        let Some(hash) = manifest_hashes.get(&path) else {
            return Err(Error::ManifestAliasSet {
                missing: vec![path],
                unexpected: Vec::new(),
            });
        };
        Hash::from_hex(hash)
            .map_err(|_| Error::field("manifest_hashes", "expected 64 lowercase hex characters"))?;
        if let Some(previous) = release_hashes.get(&release) {
            if previous != hash {
                return Err(Error::ManifestHashMismatch { release, path });
            }
        } else {
            release_hashes.insert(release, hash.clone());
        }
        for (suffix, expected) in [("", Some(hash.clone())), (".sha256", None), (".asc", None)] {
            files.push(PlanFile::new(
                url_for_path(&format!("{path}{suffix}")),
                expected,
            )?);
        }
    }
    SnapshotPlan::new(files)
}

/// A rustup installer binary and the distinct sidecar used to verify it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallerFilePair {
    /// The installer binary; its hash is learned from the sidecar online.
    pub binary: PlanFile,
    /// The binary's `.sha256` sidecar.
    pub sha256: PlanFile,
}

impl InstallerFilePair {
    /// Consume the pair into binary-then-sidecar order.
    #[must_use]
    pub fn into_files(self) -> [PlanFile; 2] {
        [self.binary, self.sha256]
    }
}

/// Paths for the current installer of one host (decision 50).
///
/// Windows triples use `rustup-init.exe` and `rustup-init.exe.sha256`; other
/// hosts use `rustup-init` and `rustup-init.sha256`.
///
/// # Errors
/// Returns [`Error::InvalidTarget`] for an unsafe host triple.
pub fn current_installer(host: &str) -> Result<InstallerFilePair, Error> {
    validate_host(host)?;
    installer_pair(&format!(
        "{DIST_HOST}/rustup/dist/{host}/{}",
        installer_filename(host)
    ))
}

/// Paths for one release-stable archive installer of one host (decision 50).
///
/// # Errors
/// Returns [`Error::InvalidVersion`] for an unsafe version and
/// [`Error::InvalidTarget`] for an unsafe host triple.
pub fn archived_installer(version: &str, host: &str) -> Result<InstallerFilePair, Error> {
    validate_stable(version)?;
    validate_host(host)?;
    installer_pair(&format!(
        "{DIST_HOST}/rustup/archive/{version}/{host}/{}",
        installer_filename(host)
    ))
}

/// Construct an installer binary and its exact-name sidecar paths.
fn installer_pair(path: &str) -> Result<InstallerFilePair, Error> {
    let binary = PlanFile::new(url_for_path(path), None)?;
    let sha256 = PlanFile::new(url_for_path(&format!("{path}.sha256")), None)?;
    Ok(InstallerFilePair { binary, sha256 })
}

/// The installer filename for a validated host triple.
fn installer_filename(host: &str) -> &'static str {
    if host.contains("windows") {
        "rustup-init.exe"
    } else {
        "rustup-init"
    }
}

/// Validate a host before using it as one URL path segment.
fn validate_host(host: &str) -> Result<(), Error> {
    if is_valid_target(host) {
        Ok(())
    } else {
        Err(Error::InvalidTarget(host.to_string()))
    }
}

/// The structural `rustup/release-stable.toml` file.
#[must_use]
pub fn release_stable_file() -> PlanFile {
    PlanFile {
        url: format!("https://{DIST_HOST}/rustup/release-stable.toml"),
        path: format!("{DIST_HOST}/rustup/release-stable.toml"),
        sha256: None,
        size: None,
    }
}

/// The payload installer script at the host root, including its trailing `/`.
///
/// The trailing slash is significant: protocol §3.2 stores this content in
/// the `sh.rustup.rs` host directory's reserved `.` entry.
#[must_use]
pub fn installer_script_file() -> PlanFile {
    PlanFile {
        url: format!("https://{INSTALLER_SCRIPT_HOST}/"),
        path: format!("{INSTALLER_SCRIPT_HOST}/"),
        sha256: None,
        size: None,
    }
}

/// Plan current and release-stable archive installers for every host, plus
/// `release-stable.toml` and the `sh.rustup.rs/` script (decision 50).
///
/// Duplicate hosts and files are deduplicated and output is sorted. Installer
/// hashes remain unknown here; the online stage must fetch each distinct
/// sidecar, verify its expected filename, and check the binary bytes.
///
/// # Errors
/// Returns an error for an unsafe host/version or unsupported release schema.
pub fn installer_plan(hosts: &[String], release: &ReleaseStable) -> Result<SnapshotPlan, Error> {
    if release.schema_version != "1" {
        return Err(Error::field(
            "schema-version",
            "only schema-version = \"1\" is supported",
        ));
    }
    let mut files = vec![release_stable_file(), installer_script_file()];
    for host in hosts {
        files.extend(current_installer(host)?.into_files());
        files.extend(archived_installer(&release.version, host)?.into_files());
    }
    SnapshotPlan::new(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::{DatedChannel, ManifestRelease, Toolchain, resolve_manifest_selection};

    const HASH: &str = "5b7037aed7436905b9c8ebc5af92554df9e045408a294a8f08f216ff7687d273";
    const OTHER_HASH: &str = "af0ca83f2915f0cd4a75dccb9d0de3194ec6d351797da489b77befa7e045c270";

    /// A validated release value for alias tests.
    fn release(channel: Channel, date: &str, version: &str) -> ManifestRelease {
        ManifestRelease {
            channel,
            date: date.parse().expect("date"),
            version: version.to_string(),
        }
    }

    /// Give every path the same verified hash for single-release tests.
    fn uniform_hashes(paths: &BTreeSet<String>, hash: &str) -> BTreeMap<String, String> {
        paths
            .iter()
            .map(|path| (path.clone(), hash.to_string()))
            .collect()
    }

    /// Assert the hash attached to one exact manifest alias.
    fn assert_alias_hash(plan: &SnapshotPlan, path: &str, expected: &str) {
        let file = plan
            .files()
            .iter()
            .find(|file| file.path == path)
            .unwrap_or_else(|| panic!("missing alias {path}"));
        assert_eq!(file.sha256.as_deref(), Some(expected), "{path}");
    }

    #[test]
    fn plan_files_carry_url_path_hash_and_unknown_size() {
        let file = PlanFile::new(
            format!("https://{DIST_HOST}/dist/a.tar.xz"),
            Some(HASH.to_string()),
        )
        .expect("file");
        assert_eq!(file.path, "static.rust-lang.org/dist/a.tar.xz");
        assert_eq!(file.sha256.as_deref(), Some(HASH));
        assert_eq!(file.size, None);
        assert!(PlanFile::new("http://static.rust-lang.org/dist/a", None).is_err());
        assert!(PlanFile::new(format!("https://{DIST_HOST}/a"), Some("ABC".to_string())).is_err());
    }

    #[test]
    fn snapshot_plans_sort_deduplicate_and_refuse_conflicts() {
        let url = format!("https://{DIST_HOST}/dist/a");
        let unknown = PlanFile::new(url.clone(), None).expect("unknown");
        let known = PlanFile::new(url, Some(HASH.to_string())).expect("known");
        let plan = SnapshotPlan::new([known, unknown]).expect("deduplicated");
        assert_eq!(plan.len(), 1);
        assert_eq!(plan.files()[0].sha256.as_deref(), Some(HASH));

        let a = PlanFile::new(format!("https://{DIST_HOST}/a"), None).expect("a");
        let b = PlanFile::new(format!("https://{DIST_HOST}/b"), None).expect("b");
        let sorted = SnapshotPlan::new([b, a]).expect("sorted");
        assert_eq!(sorted.files()[0].path, "static.rust-lang.org/a");
        assert_eq!(sorted.files()[1].path, "static.rust-lang.org/b");

        let first =
            PlanFile::new(format!("https://{DIST_HOST}/a"), Some(HASH.to_string())).expect("first");
        let second = PlanFile::new(
            format!("https://{DIST_HOST}/a"),
            Some(OTHER_HASH.to_string()),
        )
        .expect("second");
        assert_eq!(
            SnapshotPlan::new([first, second]),
            Err(Error::ConflictingPlanFile(
                "static.rust-lang.org/a".to_string()
            ))
        );
    }

    #[test]
    fn explicit_and_dated_selection_keep_only_their_own_manifest_trio() {
        let explicit = ManifestSelection::ExplicitVersion("1.100.1".to_string());
        let explicit_paths = manifest_paths(&explicit).expect("paths");
        assert_eq!(explicit_paths.len(), 1);
        let explicit_hashes = uniform_hashes(&explicit_paths, HASH);
        let plan = plan_manifests(&explicit, &explicit_hashes).expect("plan");
        assert_eq!(plan.len(), 3);
        assert!(
            plan.files()
                .iter()
                .all(|file| file.path.contains("channel-rust-1.100.1.toml"))
        );
        assert_eq!(plan.files()[0].sha256.as_deref(), Some(HASH));

        let dated = ManifestSelection::Dated(DatedChannel {
            channel: Channel::Nightly,
            date: "2026-12-17".parse().expect("date"),
        });
        let paths = manifest_paths(&dated).expect("dated paths");
        assert_eq!(
            paths.iter().map(String::as_str).collect::<Vec<_>>(),
            ["static.rust-lang.org/dist/2026-12-17/channel-rust-nightly.toml"]
        );
        let hashes = uniform_hashes(&paths, HASH);
        assert_eq!(
            plan_manifests(&dated, &hashes).expect("dated plan").len(),
            3
        );
    }

    #[test]
    fn tracking_and_latest_n_add_aliases_and_only_newest_canonical_paths() {
        let old = release(Channel::Stable, "2026-11-12", "1.100.0");
        let new = release(Channel::Stable, "2026-11-27", "1.100.1");
        let tracking =
            resolve_manifest_selection(&Toolchain::Tracking(Channel::Stable), vec![new.clone()])
                .expect("tracking");
        let tracking_paths = manifest_paths(&tracking).expect("tracking paths");
        assert_eq!(tracking_paths.len(), 3);
        assert!(tracking_paths.contains("static.rust-lang.org/dist/channel-rust-stable.toml"));
        assert!(tracking_paths.contains("static.rust-lang.org/dist/channel-rust-1.100.1.toml"));
        assert!(
            tracking_paths
                .contains("static.rust-lang.org/dist/2026-11-27/channel-rust-stable.toml")
        );

        let latest = resolve_manifest_selection(
            &Toolchain::latest_n(Channel::Stable, 2).expect("latest-n"),
            vec![new, old],
        )
        .expect("latest");
        let paths = manifest_paths(&latest).expect("latest paths");
        assert_eq!(paths.len(), 5, "two dated + two versioned + one canonical");
        assert!(paths.contains("static.rust-lang.org/dist/channel-rust-1.100.0.toml"));
        assert!(paths.contains("static.rust-lang.org/dist/channel-rust-1.100.1.toml"));
        let mut hashes = BTreeMap::new();
        for path in &paths {
            let hash = if path.contains("1.100.0") || path.contains("2026-11-12") {
                OTHER_HASH
            } else {
                HASH
            };
            hashes.insert(path.clone(), hash.to_string());
        }
        let plan = plan_manifests(&latest, &hashes).expect("latest plan");
        assert_eq!(plan.len(), 15, "every alias has its own two sidecars");
        for path in &paths {
            assert!(
                plan.files()
                    .iter()
                    .any(|file| file.path == format!("{path}.sha256"))
            );
            assert!(
                plan.files()
                    .iter()
                    .any(|file| file.path == format!("{path}.asc"))
            );
        }
        assert_alias_hash(
            &plan,
            "static.rust-lang.org/dist/channel-rust-1.100.0.toml",
            OTHER_HASH,
        );
        assert_alias_hash(
            &plan,
            "static.rust-lang.org/dist/2026-11-12/channel-rust-stable.toml",
            OTHER_HASH,
        );
        assert_alias_hash(
            &plan,
            "static.rust-lang.org/dist/channel-rust-1.100.1.toml",
            HASH,
        );
        assert_alias_hash(
            &plan,
            "static.rust-lang.org/dist/2026-11-27/channel-rust-stable.toml",
            HASH,
        );
        assert_alias_hash(
            &plan,
            "static.rust-lang.org/dist/channel-rust-stable.toml",
            HASH,
        );
        assert!(
            plan.files()
                .iter()
                .all(|file| !file.path.ends_with("manifests.txt"))
        );

        let mut mismatched = hashes.clone();
        mismatched.insert(
            "static.rust-lang.org/dist/2026-11-12/channel-rust-stable.toml".to_string(),
            HASH.to_string(),
        );
        assert!(matches!(
            plan_manifests(&latest, &mismatched),
            Err(Error::ManifestHashMismatch { .. })
        ));
        let mut missing = hashes;
        missing.remove("static.rust-lang.org/dist/channel-rust-stable.toml");
        assert!(matches!(
            plan_manifests(&latest, &missing),
            Err(Error::ManifestAliasSet { missing, unexpected })
                if missing == ["static.rust-lang.org/dist/channel-rust-stable.toml"]
                    && unexpected.is_empty()
        ));
    }

    #[test]
    fn nightly_latest_n_requires_every_alias_and_keeps_only_the_newest_canonical() {
        let old = release(Channel::Nightly, "2026-12-18", "1.103.0-nightly");
        let new = release(Channel::Nightly, "2026-12-19", "1.104.0-nightly");
        let latest = resolve_manifest_selection(
            &Toolchain::latest_n(Channel::Nightly, 2).expect("latest-n"),
            vec![old, new],
        )
        .expect("nightly latest");
        let paths = manifest_paths(&latest).expect("nightly paths");
        assert_eq!(paths.len(), 5);
        assert!(paths.contains("static.rust-lang.org/dist/channel-rust-nightly.toml"));
        assert!(paths.contains("static.rust-lang.org/dist/channel-rust-1.103.0-nightly.toml"));
        assert!(paths.contains("static.rust-lang.org/dist/channel-rust-1.104.0-nightly.toml"));

        let mut hashes = BTreeMap::new();
        for path in &paths {
            let hash = if path.contains("1.103.0") || path.contains("2026-12-18") {
                OTHER_HASH
            } else {
                HASH
            };
            hashes.insert(path.clone(), hash.to_string());
        }
        let plan = plan_manifests(&latest, &hashes).expect("nightly plan");
        assert_eq!(plan.len(), 15);
        assert_alias_hash(
            &plan,
            "static.rust-lang.org/dist/channel-rust-1.103.0-nightly.toml",
            OTHER_HASH,
        );
        assert_alias_hash(
            &plan,
            "static.rust-lang.org/dist/channel-rust-1.104.0-nightly.toml",
            HASH,
        );
        assert_alias_hash(
            &plan,
            "static.rust-lang.org/dist/channel-rust-nightly.toml",
            HASH,
        );

        hashes.remove("static.rust-lang.org/dist/channel-rust-nightly.toml");
        assert!(matches!(
            plan_manifests(&latest, &hashes),
            Err(Error::ManifestAliasSet { missing, .. })
                if missing == ["static.rust-lang.org/dist/channel-rust-nightly.toml"]
        ));
    }

    #[test]
    fn linux_and_windows_installer_paths_are_exact_and_sorted() {
        let linux = current_installer("x86_64-unknown-linux-gnu").expect("Linux installer");
        assert_eq!(
            linux.binary.url,
            "https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init"
        );
        assert_eq!(
            linux.sha256.path,
            "static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init.sha256"
        );
        let windows =
            archived_installer("1.29.4", "x86_64-pc-windows-msvc").expect("Windows installer");
        assert_eq!(
            windows.binary.path,
            "static.rust-lang.org/rustup/archive/1.29.4/x86_64-pc-windows-msvc/rustup-init.exe"
        );
        assert_eq!(
            windows.sha256.path,
            "static.rust-lang.org/rustup/archive/1.29.4/x86_64-pc-windows-msvc/rustup-init.exe.sha256"
        );

        let release = ReleaseStable {
            schema_version: "1".to_string(),
            version: "1.29.4".to_string(),
        };
        let hosts = vec![
            "x86_64-unknown-linux-gnu".to_string(),
            "x86_64-pc-windows-msvc".to_string(),
            "x86_64-unknown-linux-gnu".to_string(),
        ];
        let plan = installer_plan(&hosts, &release).expect("installer plan");
        assert_eq!(
            plan.len(),
            10,
            "four files per host plus release and script"
        );
        assert!(
            plan.files()
                .windows(2)
                .all(|pair| pair[0].path < pair[1].path)
        );
        assert_eq!(installer_script_file().url, "https://sh.rustup.rs/");
        assert_eq!(installer_script_file().path, "sh.rustup.rs/");
        assert!(plan.files().iter().any(|file| file.path == "sh.rustup.rs/"));
        assert!(
            plan.files()
                .iter()
                .any(|file| file.path == "static.rust-lang.org/rustup/release-stable.toml")
        );
        assert!(
            plan.files()
                .iter()
                .all(|file| !file.path.ends_with("manifests.txt"))
        );
        assert!(current_installer("../bad").is_err());
    }
}
