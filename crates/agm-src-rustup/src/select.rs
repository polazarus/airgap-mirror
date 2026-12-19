//! Approved profile, component, target and compression selection (F3).
//!
//! This module is pure: it resolves a typed channel manifest into the
//! component archives an online adapter must fetch. It reads no clock and
//! performs no I/O. Global profile names that do not apply to a host are
//! skipped, while every unavailable explicit or applicable component is
//! reported together (owner policy, 2026-12-19).

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use crate::Error;
use crate::channel::DIST_HOST;
use crate::manifest::Manifest;
use crate::name::{is_valid_component_name, is_valid_target};
use crate::plan::{PlanFile, SnapshotPlan};

/// A rustup installation profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Profile {
    /// rustc, cargo and the host standard library, plus platform components.
    Minimal,
    /// The minimal profile and rustup's usual documentation and tools.
    #[default]
    Default,
    /// Every component in the manifest's complete profile. Unavailable
    /// applicable components fail the selection; none are silently skipped.
    Complete,
}

impl Profile {
    /// The configuration and manifest name of this profile.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Default => "default",
            Self::Complete => "complete",
        }
    }
}

impl FromStr for Profile {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "minimal" => Ok(Self::Minimal),
            "default" => Ok(Self::Default),
            "complete" => Ok(Self::Complete),
            _ => Err(Error::field(
                "profile",
                "expected minimal, default or complete",
            )),
        }
    }
}

/// One compression form named by a v2 channel manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Format {
    /// The manifest's `url`/`hash` gzip pair.
    Gz,
    /// The manifest's `xz_url`/`xz_hash` pair.
    Xz,
}

impl Format {
    /// The configuration name of this compression form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gz => "gz",
            Self::Xz => "xz",
        }
    }
}

impl FromStr for Format {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "gz" => Ok(Self::Gz),
            "xz" => Ok(Self::Xz),
            _ => Err(Error::field("formats", "expected xz, gz, or both")),
        }
    }
}

/// The component dimensions selected from each chosen channel manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentSelection {
    /// Host triples whose profile components and installers are mirrored.
    pub hosts: Vec<String>,
    /// Cross targets whose `rust-std` archive is mirrored.
    pub targets: Vec<String>,
    /// The global profile resolved independently for every host.
    pub profile: Profile,
    /// Extra rustup component names, with manifest renames applied once.
    pub components: Vec<String>,
    /// Compression forms the operator permits. The highest available form
    /// rustup will request is always selected; this set controls whether a
    /// lower-preference gzip form is also carried, subject to decision 49's
    /// gzip-only refusal when xz exists.
    pub formats: BTreeSet<Format>,
}

impl ComponentSelection {
    /// Construct and validate a component selection.
    ///
    /// # Errors
    /// Returns an error for empty or duplicate hosts, invalid names, duplicate
    /// targets/components, or an empty format set. The online configuration
    /// applies its additional count bounds and defaults.
    pub fn new(
        hosts: Vec<String>,
        targets: Vec<String>,
        profile: Profile,
        components: Vec<String>,
        formats: BTreeSet<Format>,
    ) -> Result<Self, Error> {
        let selection = Self {
            hosts,
            targets,
            profile,
            components,
            formats,
        };
        selection.validate()?;
        Ok(selection)
    }

    fn validate(&self) -> Result<(), Error> {
        if self.hosts.is_empty() {
            return Err(Error::field("hosts", "at least one host is required"));
        }
        if self.formats.is_empty() {
            return Err(Error::field("formats", "at least one format is required"));
        }
        let mut hosts = BTreeSet::new();
        for host in &self.hosts {
            if !is_valid_target(host) {
                return Err(Error::InvalidTarget(host.clone()));
            }
            if !hosts.insert(host) {
                return Err(Error::field("hosts", format!("duplicate host {host:?}")));
            }
        }
        let mut targets = BTreeSet::new();
        for target in &self.targets {
            if !is_valid_target(target) {
                return Err(Error::InvalidTarget(target.clone()));
            }
            if !targets.insert(target) {
                return Err(Error::field(
                    "targets",
                    format!("duplicate target {target:?}"),
                ));
            }
        }
        let mut components = BTreeSet::new();
        for component in &self.components {
            if !is_valid_component_name(component) {
                return Err(Error::field(
                    "components",
                    format!("invalid component name {component:?}"),
                ));
            }
            if !components.insert(component) {
                return Err(Error::field(
                    "components",
                    format!("duplicate component {component:?}"),
                ));
            }
        }
        Ok(())
    }
}

/// One package-target archive requested by the selection.
#[derive(Clone, Debug)]
struct Request {
    /// The manifest package name.
    package: String,
    /// The package's target triple or `*`.
    target: String,
    /// A deterministic explanation used in aggregated errors.
    why: String,
}

/// Requests and errors collected before any archive is returned.
struct Requests<'a> {
    manifest: &'a Manifest,
    selection: &'a ComponentSelection,
    by_target: BTreeMap<(String, String), Request>,
    errors: BTreeSet<String>,
}

impl<'a> Requests<'a> {
    fn new(manifest: &'a Manifest, selection: &'a ComponentSelection) -> Self {
        Self {
            manifest,
            selection,
            by_target: BTreeMap::new(),
            errors: BTreeSet::new(),
        }
    }

    fn add(&mut self, package: &str, target: &str, why: String) {
        let key = (package.to_string(), target.to_string());
        self.by_target.entry(key).or_insert_with(|| Request {
            package: package.to_string(),
            target: target.to_string(),
            why,
        });
    }

    fn host(&mut self, host: &str) {
        let rust = self.manifest.target("rust", host);
        match rust {
            None => {
                self.errors
                    .insert(format!("host {host:?}: pkg.rust.target is missing"));
            }
            Some(target) if !target.available => {
                self.errors
                    .insert(format!("host {host:?}: pkg.rust.target is unavailable"));
            }
            Some(_) => {}
        }
        // A missing host has no entries to evaluate. An unavailable host still
        // has them, so applicable profile and explicit failures are aggregated
        // instead of being hidden by an early return (decisions 51 and 53).
        let entries: Vec<crate::Component> = rust.map_or_else(Vec::new, |target| {
            target
                .components
                .iter()
                .chain(&target.extensions)
                .cloned()
                .collect()
        });
        let profile = match self.selection.profile {
            Profile::Minimal => &self.manifest.profiles.minimal,
            Profile::Default => &self.manifest.profiles.default,
            Profile::Complete => &self.manifest.profiles.complete,
        };
        if profile.is_empty() {
            self.errors.insert(format!(
                "profile {:?} is empty in manifest {}",
                self.selection.profile.as_str(),
                self.manifest.date
            ));
        }
        let mut applicable = 0;
        for name in profile {
            applicable += self.profile_component(host, entries.iter(), name);
        }
        if applicable == 0 {
            self.errors.insert(format!(
                "profile {:?} has no applicable components for host {host}",
                self.selection.profile.as_str()
            ));
        }
        for name in &self.selection.components {
            self.explicit_component(host, entries.iter(), name);
        }
    }

    fn profile_component<'b>(
        &mut self,
        host: &str,
        entries: impl Iterator<Item = &'b crate::Component>,
        name: &str,
    ) -> usize {
        let mut matched = 0;
        for entry in entries
            .filter(|entry| entry.pkg == name && (entry.target == host || entry.target == "*"))
        {
            matched += 1;
            self.add(
                &entry.pkg,
                &entry.target,
                format!(
                    "component {} for target {} (host {host}, profile {})",
                    entry.pkg,
                    entry.target,
                    self.selection.profile.as_str()
                ),
            );
        }
        matched
    }

    fn explicit_component<'b>(
        &mut self,
        host: &str,
        entries: impl Iterator<Item = &'b crate::Component>,
        name: &str,
    ) {
        let package = self
            .manifest
            .renames
            .get(name)
            .map_or(name, |rename| rename.to.as_str());
        let mut matched = false;
        for entry in entries
            .filter(|entry| entry.pkg == package && (entry.target == host || entry.target == "*"))
        {
            matched = true;
            self.add(
                &entry.pkg,
                &entry.target,
                format!("explicit component {name:?} for host {host}"),
            );
        }
        if !matched {
            self.errors.insert(format!(
                "explicit component {name:?} (renamed to {package:?}) is not applicable to host {host}"
            ));
        }
    }

    fn cross_targets(&mut self) {
        for target in &self.selection.targets {
            self.add(
                "rust-std",
                target,
                format!("explicit target {target:?} (rust-std)"),
            );
        }
    }

    fn resolve(mut self) -> Result<SnapshotPlan, Error> {
        let mut files = Vec::new();
        for request in self.by_target.values() {
            archive_files(
                self.manifest,
                request,
                &self.selection.formats,
                &mut files,
                &mut self.errors,
            );
        }
        if !self.errors.is_empty() {
            return Err(Error::field(
                "components",
                self.errors.into_iter().collect::<Vec<_>>().join("; "),
            ));
        }
        SnapshotPlan::new(files)
    }
}

/// Resolve one requested package-target into its allowed archive files.
fn archive_files(
    manifest: &Manifest,
    request: &Request,
    formats: &BTreeSet<Format>,
    files: &mut Vec<PlanFile>,
    errors: &mut BTreeSet<String>,
) {
    let unavailable = |errors: &mut BTreeSet<String>, why: String| {
        errors.insert(format!("{} ({})", request.why, why));
    };
    let Some(target) = manifest.target(&request.package, &request.target) else {
        unavailable(errors, "package/target is missing".to_string());
        return;
    };
    if !target.available {
        unavailable(errors, "package/target is unavailable".to_string());
        return;
    }
    if target.zst_url.is_some() || target.zst_hash.is_some() {
        unavailable(
            errors,
            "zst is advertised and rustup prefers it; F3 refuses zst selections".to_string(),
        );
        return;
    }
    let xz = target.xz_url.as_deref().zip(target.xz_hash.as_deref());
    let gz = target.url.as_deref().zip(target.hash.as_deref());
    if let Some((url, hash)) = xz {
        if formats.len() == 1 && formats.contains(&Format::Gz) {
            unavailable(
                errors,
                "gz-only is refused when the manifest lists xz (decision 49)".to_string(),
            );
            return;
        }
        push_archive(files, errors, request, url, hash);
        if formats.contains(&Format::Gz)
            && let Some((url, hash)) = gz
        {
            push_archive(files, errors, request, url, hash);
        }
        return;
    }
    if let Some((url, hash)) = gz {
        // With no xz pair, gzip is rustup's highest available preference and
        // the reference's explicit `else url` fallback. Mirror it even when
        // xz was the configured default; otherwise the raw manifest would
        // name an archive the client could not install.
        push_archive(files, errors, request, url, hash);
        return;
    }
    unavailable(errors, "no complete archive URL/hash pair".to_string());
}

/// Add one archive after enforcing the approved upstream host.
fn push_archive(
    files: &mut Vec<PlanFile>,
    errors: &mut BTreeSet<String>,
    request: &Request,
    url: &str,
    hash: &str,
) {
    match PlanFile::new(url.to_string(), Some(hash.to_string())) {
        Ok(file) => match agm_core::url::host(&file.url) {
            Ok(DIST_HOST) => files.push(file),
            Ok(host) => {
                errors.insert(format!(
                    "{} (unapproved archive host {host:?})",
                    request.why
                ));
            }
            Err(error) => {
                errors.insert(format!("{} ({error})", request.why));
            }
        },
        Err(error) => {
            errors.insert(format!("{} ({error})", request.why));
        }
    }
}

/// Select every component archive named by `selection` from `manifest`.
///
/// The returned plan is sorted and deduplicated by served path. No archive is
/// returned when any explicit or applicable component is unavailable; all
/// such names are aggregated in the error.
///
/// # Errors
/// Returns an error for invalid selection dimensions, missing or unavailable
/// components/targets, zst preference, disallowed or missing compression,
/// unapproved archive hosts, and conflicting duplicate plan paths.
pub fn select_components(
    manifest: &Manifest,
    selection: &ComponentSelection,
) -> Result<SnapshotPlan, Error> {
    selection.validate()?;
    let mut requests = Requests::new(manifest, selection);
    for host in &selection.hosts {
        requests.host(host);
    }
    requests.cross_targets();
    requests.resolve()
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;
    use crate::parse_manifest;

    const HOST: &str = "x86_64-unknown-linux-gnu";
    const TARGET: &str = "wasm32-unknown-unknown";
    const HASH: &str = "af0ca83f2915f0cd4a75dccb9d0de3194ec6d351797da489b77befa7e045c270";
    const REAL: &str = include_str!("../tests/fixtures/real-1.100.1/channel-rust-1.100.1.toml");

    fn formats(formats: &[Format]) -> BTreeSet<Format> {
        formats.iter().copied().collect()
    }

    fn selection(profile: Profile, formats: BTreeSet<Format>) -> ComponentSelection {
        ComponentSelection::new(
            vec![HOST.to_string()],
            Vec::new(),
            profile,
            Vec::new(),
            formats,
        )
        .expect("valid selection")
    }

    #[test]
    fn real_profiles_are_exact_and_complete_reports_every_unavailable_name() {
        let manifest = parse_manifest(REAL).expect("real manifest");
        let minimal = select_components(
            &manifest,
            &selection(Profile::Minimal, formats(&[Format::Xz])),
        )
        .expect("minimal");
        assert_eq!(minimal.len(), 3);
        assert!(
            minimal
                .files()
                .iter()
                .all(|file| file.path.ends_with(".tar.xz"))
        );
        let default = select_components(
            &manifest,
            &selection(Profile::Default, formats(&[Format::Xz])),
        )
        .expect("default");
        assert_eq!(default.len(), 6);
        let error = select_components(
            &manifest,
            &selection(Profile::Complete, formats(&[Format::Xz])),
        )
        .expect_err("complete has unavailable components")
        .to_string();
        assert!(error.contains("miri-preview"), "{error}");
        assert!(error.contains("rustc-codegen-cranelift-preview"), "{error}");
        assert!(!error.contains("rust-mingw"), "{error}");
        assert!(!error.contains(TARGET), "{error}");
    }

    #[test]
    fn real_analysis_and_compression_choices_are_exact() {
        let manifest = parse_manifest(REAL).expect("real manifest");
        let mut extra = selection(Profile::Minimal, formats(&[Format::Xz]));
        extra.components.push("rust-analysis".to_string());
        let plan = select_components(&manifest, &extra).expect("analysis");
        assert_eq!(plan.len(), 4);
        let analysis = plan
            .files()
            .iter()
            .find(|file| file.path.contains("rust-analysis"))
            .expect("analysis archive");
        assert_eq!(analysis.sha256.as_deref(), Some(HASH));
        assert_eq!(
            analysis.url,
            "https://static.rust-lang.org/dist/2026-11-27/rust-analysis-1.100.1-x86_64-unknown-linux-gnu.tar.xz"
        );

        let both = select_components(
            &manifest,
            &selection(Profile::Minimal, formats(&[Format::Xz, Format::Gz])),
        )
        .expect("xz and gzip");
        assert_eq!(both.len(), 6);
        let error = select_components(
            &manifest,
            &selection(Profile::Minimal, formats(&[Format::Gz])),
        )
        .expect_err("gz-only with xz")
        .to_string();
        assert!(error.contains("decision 49"), "{error}");
    }

    /// A small manifest with host, cross, wildcard, rename and unavailable
    /// entries. Every available target has both compression pairs.
    fn artificial() -> String {
        let mut text = format!(
            "manifest-version = \"2\"\ndate = \"2026-01-02\"\n\n\
             [pkg.rust]\nversion = \"1.0.0\"\n\
             [pkg.rust.target.{HOST}]\navailable = true\n\
             url = \"https://static.rust-lang.org/dist/2026-01-02/rust.tar.gz\"\nhash = \"{HASH}\"\n\
             xz_url = \"https://static.rust-lang.org/dist/2026-01-02/rust.tar.xz\"\nxz_hash = \"{HASH}\"\n\
             components = [{{ pkg = \"rustc\", target = \"{HOST}\" }}, {{ pkg = \"rust-std\", target = \"{HOST}\" }}]\n\
             extensions = [{{ pkg = \"rust-src\", target = \"*\" }}, {{ pkg = \"clippy-preview\", target = \"{HOST}\" }}, {{ pkg = \"miri-preview\", target = \"{HOST}\" }}, {{ pkg = \"rust-std\", target = \"{TARGET}\" }}]\n\n"
        );
        let mut previous = "";
        for (package, target) in [
            ("rustc", HOST),
            ("rust-std", HOST),
            ("rust-std", TARGET),
            ("clippy-preview", HOST),
            ("rust-src", "*"),
        ] {
            if package != previous {
                let _ = write!(text, "[pkg.{package}]\nversion = \"1.0.0\"\n");
                previous = package;
            }
            let target_key = if target == "*" { "\"*\"" } else { target };
            let _ = write!(
                text,
                "[pkg.{package}.target.{target_key}]\navailable = true\n\
                 url = \"https://static.rust-lang.org/dist/2026-01-02/{package}-{target}.tar.gz\"\nhash = \"{HASH}\"\n\
                 xz_url = \"https://static.rust-lang.org/dist/2026-01-02/{package}-{target}.tar.xz\"\nxz_hash = \"{HASH}\"\n\n"
            );
        }
        let _ = write!(
            text,
            "[pkg.miri-preview]\nversion = \"1.0.0\"\n\
             [pkg.miri-preview.target.{HOST}]\navailable = false\nurl = \"\"\nhash = \"\"\n\n\
             [profiles]\nminimal = [\"rustc\", \"rust-std\", \"rust-mingw\"]\n\
             default = [\"rustc\", \"rust-std\", \"clippy-preview\"]\n\
             complete = [\"rustc\", \"rust-std\", \"clippy-preview\", \"miri-preview\", \"rust-src\"]\n\n\
             [renames.clippy]\nto = \"clippy-preview\"\n\n[renames.miri]\nto = \"miri-preview\"\n"
        );
        text
    }

    #[test]
    fn renames_wildcards_targets_and_aggregated_failures() {
        let manifest = parse_manifest(&artificial()).expect("artificial manifest");
        let mut selected = selection(Profile::Default, formats(&[Format::Xz]));
        selected.components = vec!["clippy".to_string(), "rust-src".to_string()];
        selected.targets.push(TARGET.to_string());
        let plan = select_components(&manifest, &selected).expect("selected components");
        assert_eq!(plan.len(), 5, "default 3 + rust-src + cross rust-std");
        assert_eq!(
            plan.files()
                .iter()
                .filter(|file| file.path.contains("rust-src"))
                .count(),
            1,
            "wildcard is deduplicated"
        );

        let mut broken = selection(Profile::Complete, formats(&[Format::Xz]));
        broken.components = vec!["missing".to_string(), "miri".to_string()];
        broken.targets.push("missing-target".to_string());
        let error = select_components(&manifest, &broken)
            .expect_err("all failures are reported")
            .to_string();
        for name in ["missing", "miri-preview", "missing-target"] {
            assert!(error.contains(name), "{name}: {error}");
        }
        assert!(!error.contains("rust-mingw"), "{error}");

        let empty = artificial().replace(
            "minimal = [\"rustc\", \"rust-std\", \"rust-mingw\"]",
            "minimal = [\"rust-mingw\"]",
        );
        let empty = parse_manifest(&empty).expect("profile with no applicable components");
        let error = select_components(&empty, &selection(Profile::Minimal, formats(&[Format::Xz])))
            .expect_err("an empty resolved profile is refused")
            .to_string();
        assert!(error.contains("no applicable components"), "{error}");
    }

    #[test]
    fn host_failures_do_not_hide_other_unavailable_names() {
        let manifest = parse_manifest(&artificial()).expect("artificial manifest");
        let mut missing = selection(Profile::Complete, formats(&[Format::Xz]));
        missing.hosts = vec!["missing-host".to_string()];
        missing.components = vec!["missing-one".to_string(), "missing-two".to_string()];
        let error = select_components(&manifest, &missing)
            .expect_err("missing host and explicit names")
            .to_string();
        for name in [
            "missing-host",
            "missing-one",
            "missing-two",
            "no applicable components",
        ] {
            assert!(error.contains(name), "{name}: {error}");
        }

        let unavailable = artificial().replacen(
            &format!("[pkg.rust.target.{HOST}]\navailable = true"),
            &format!("[pkg.rust.target.{HOST}]\navailable = false"),
            1,
        );
        let unavailable = parse_manifest(&unavailable).expect("unavailable host manifest");
        let mut broken = selection(Profile::Complete, formats(&[Format::Xz]));
        broken.components = vec!["missing-one".to_string(), "missing-two".to_string()];
        let error = select_components(&unavailable, &broken)
            .expect_err("unavailable host, profile and explicit names")
            .to_string();
        for name in [
            "pkg.rust.target is unavailable",
            "miri-preview",
            "missing-one",
            "missing-two",
        ] {
            assert!(error.contains(name), "{name}: {error}");
        }
    }

    #[test]
    fn gzip_fallback_zst_refusal_and_host_validation() {
        let text = artificial();
        let manifest = parse_manifest(&text).expect("artificial manifest");
        let gz_only = text
            .lines()
            .filter(|line| !line.starts_with("xz_url") && !line.starts_with("xz_hash"))
            .collect::<Vec<_>>()
            .join("\n");
        let gz_manifest = parse_manifest(&gz_only).expect("gzip-only manifest");
        let fallback = select_components(
            &gz_manifest,
            &selection(Profile::Minimal, formats(&[Format::Xz])),
        )
        .expect("gzip is the reference fallback when xz is absent");
        assert!(
            fallback
                .files()
                .iter()
                .all(|file| file.path.ends_with(".tar.gz")),
            "the client can install every selected archive"
        );
        assert!(
            select_components(
                &gz_manifest,
                &selection(Profile::Minimal, formats(&[Format::Gz]))
            )
            .is_ok(),
            "gzip fallback is allowed without xz"
        );

        let xz = format!(
            "xz_url = \"https://static.rust-lang.org/dist/2026-01-02/rustc-{HOST}.tar.xz\"\nxz_hash = \"{HASH}\""
        );
        let zst = text.replacen(
            &xz,
            &format!("{xz}\nzst_url = \"https://static.rust-lang.org/dist/2026-01-02/rustc-{HOST}.tar.zst\"\nzst_hash = \"{HASH}\""),
            1,
        );
        let zst_manifest = parse_manifest(&zst).expect("zst manifest");
        let error = select_components(
            &zst_manifest,
            &selection(Profile::Minimal, formats(&[Format::Xz])),
        )
        .expect_err("zst is refused")
        .to_string();
        assert!(error.contains("zst"), "{error}");

        let evil = parse_manifest(&text.replace("static.rust-lang.org", "evil.example"))
            .expect("generic URL parser accepts another HTTPS host");
        let error = select_components(&evil, &selection(Profile::Minimal, formats(&[Format::Xz])))
            .expect_err("selector refuses another host")
            .to_string();
        assert!(error.contains("unapproved archive host"), "{error}");
        drop(manifest);
    }

    #[test]
    fn windows_profile_components_apply_and_dimensions_are_validated() {
        let windows = "x86_64-pc-windows-msvc";
        let text = format!(
            "manifest-version = \"2\"\ndate = \"2026-01-02\"\n\
             [pkg.rust]\nversion = \"1.0.0\"\n\
             [pkg.rust.target.{windows}]\navailable = true\n\
             url = \"https://static.rust-lang.org/dist/2026-01-02/rust.tar.gz\"\nhash = \"{HASH}\"\n\
             components = [{{ pkg = \"rust-mingw\", target = \"{windows}\" }}]\n\
             [pkg.rust-mingw]\nversion = \"1.0.0\"\n\
             [pkg.rust-mingw.target.{windows}]\navailable = true\n\
             url = \"https://static.rust-lang.org/dist/2026-01-02/rust-mingw.tar.gz\"\nhash = \"{HASH}\"\n\
             [profiles]\nminimal = [\"rust-mingw\"]\n"
        );
        let manifest = parse_manifest(&text).expect("Windows manifest");
        let selected = ComponentSelection::new(
            vec![windows.to_string()],
            Vec::new(),
            Profile::Minimal,
            Vec::new(),
            formats(&[Format::Gz]),
        )
        .expect("Windows selection");
        assert_eq!(
            select_components(&manifest, &selected)
                .expect("mingw")
                .len(),
            1
        );

        assert!(
            ComponentSelection::new(
                Vec::new(),
                Vec::new(),
                Profile::Default,
                Vec::new(),
                formats(&[Format::Xz])
            )
            .is_err()
        );
        assert!(
            ComponentSelection::new(
                vec![HOST.to_string(), HOST.to_string()],
                Vec::new(),
                Profile::Default,
                Vec::new(),
                formats(&[Format::Xz])
            )
            .is_err()
        );
        assert!(
            ComponentSelection::new(
                vec![HOST.to_string()],
                Vec::new(),
                Profile::Default,
                Vec::new(),
                BTreeSet::new()
            )
            .is_err()
        );
    }
}
