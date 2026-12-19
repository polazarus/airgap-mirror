//! What the payload holes of a rustup snapshot break (F4, protocol §7.1.1).
//!
//! Pure: the caller says, for a served path, whether the snapshot has it and
//! whether it is a hole. Only the archive rustup requests counts: xz, or
//! gzip where the manifest lists no xz. A hole in the gzip copy of an
//! archive that also has xz breaks nothing.

use std::collections::{BTreeMap, BTreeSet};

use crate::{Component, DIST_HOST, Error, Manifest, PlanFile, is_valid_channel_file_name};

/// A served path as the snapshot has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leaf {
    /// Not in the snapshot: never mirrored, so nothing is lost.
    Absent,
    /// In the snapshot, and in the store.
    Present,
    /// In the snapshot, but a hole.
    Hole,
}

/// One thing a toolchain can no longer do, in the order it is listed.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Affected {
    /// Installing `profile` on `host` fails as a whole.
    Profile {
        /// The host triple.
        host: String,
        /// The profile's name.
        profile: &'static str,
        /// The components whose archives are holes, sorted.
        components: Vec<String>,
    },
    /// `rustup component add` fails.
    Component {
        /// The component, by the name a user gives rustup.
        name: String,
        /// Its target triple, or `*`.
        target: String,
    },
    /// `rustup target add` fails: the target's `rust-std` is a hole.
    Target {
        /// The target triple.
        target: String,
    },
}

/// What one installer path is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Installer {
    /// `rustup/dist/<host>/rustup-init[.exe]`: a new installation.
    Current {
        /// The host triple.
        host: String,
    },
    /// `rustup/archive/<version>/<host>/rustup-init[.exe]`: a self-update.
    Archive {
        /// The rustup version.
        version: String,
        /// The host triple.
        host: String,
    },
}

/// What the holes break for one channel manifest: its mirrored profiles by
/// host, its components and its targets, sorted.
///
/// The snapshot does not record the configured hosts and profiles. A profile
/// counts for a host when the snapshot has every archive it needs there, a
/// hole or not. One level is the whole closure: a manifest has no dependency
/// between components other than its profiles.
///
/// # Errors
/// Returns an error when an archive URL of the manifest has no served path.
pub fn affected(
    manifest: &Manifest,
    leaf: impl Fn(&str) -> Leaf,
) -> Result<BTreeSet<Affected>, Error> {
    // The name a user gives a renamed package: `clippy` for `clippy-preview`.
    let names: BTreeMap<&str, &str> = manifest
        .renames
        .iter()
        .map(|(name, rename)| (rename.to.as_str(), name.as_str()))
        .collect();
    let name = |package: &str| (*names.get(package).unwrap_or(&package)).to_string();

    let leaves = archives(manifest, leaf)?;
    let mut result = BTreeSet::new();
    for ((package, target), state) in &leaves {
        if *state != Leaf::Hole {
            continue;
        }
        result.insert(if *package == "rust-std" {
            Affected::Target {
                target: (*target).to_string(),
            }
        } else {
            Affected::Component {
                name: name(package),
                target: (*target).to_string(),
            }
        });
    }
    for (host, profile, parts) in mirrored_profiles(manifest, &leaves) {
        let components: BTreeSet<String> = parts
            .iter()
            .filter(|part| state(&leaves, part) == Leaf::Hole)
            .map(|part| name(&part.pkg))
            .collect();
        if !components.is_empty() {
            result.insert(Affected::Profile {
                host: host.to_string(),
                profile,
                components: components.into_iter().collect(),
            });
        }
    }
    Ok(result)
}

/// What a snapshot carries of one channel manifest, holes included.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mirrored {
    /// The profiles that install, by host triple, smallest first.
    pub profiles: BTreeMap<String, Vec<&'static str>>,
    /// The targets whose `rust-std` is there, the hosts' own included.
    pub targets: BTreeSet<String>,
}

/// What the snapshot carries of `manifest`: the same rule as [`affected`],
/// for the setup page (F5).
///
/// # Errors
/// Returns an error when an archive URL of the manifest has no served path.
pub fn mirrored(manifest: &Manifest, leaf: impl Fn(&str) -> Leaf) -> Result<Mirrored, Error> {
    let leaves = archives(manifest, leaf)?;
    let mut result = Mirrored::default();
    for ((package, target), state) in &leaves {
        if *package == "rust-std" && *state != Leaf::Absent {
            result.targets.insert((*target).to_string());
        }
    }
    for (host, profile, _) in mirrored_profiles(manifest, &leaves) {
        result
            .profiles
            .entry(host.to_string())
            .or_default()
            .push(profile);
    }
    Ok(result)
}

/// The archive rustup requests for each package and target, as the snapshot
/// has it.
type Archives<'a> = BTreeMap<(&'a str, &'a str), Leaf>;

fn archives(manifest: &Manifest, leaf: impl Fn(&str) -> Leaf) -> Result<Archives<'_>, Error> {
    let mut leaves = BTreeMap::new();
    for (package, target, entry) in manifest.target_entries() {
        // `rust` is the combined installer, which rustup never requests.
        if package == "rust" || !entry.available {
            continue;
        }
        let Some(url) = entry.xz_url.as_ref().or(entry.url.as_ref()) else {
            continue;
        };
        let path = PlanFile::new(url.as_str(), None)?.path;
        leaves.insert((package, target), leaf(&path));
    }
    Ok(leaves)
}

/// How the snapshot has the archive of `part`.
fn state(leaves: &Archives<'_>, part: &Component) -> Leaf {
    leaves
        .get(&(part.pkg.as_str(), part.target.as_str()))
        .copied()
        .unwrap_or(Leaf::Absent)
}

/// Every host and profile whose archives the snapshot all has, holes
/// included, with the components of that profile on that host.
fn mirrored_profiles<'a>(
    manifest: &'a Manifest,
    leaves: &Archives<'_>,
) -> Vec<(&'a str, &'static str, Vec<&'a Component>)> {
    let mut found = Vec::new();
    let hosts = manifest.package("rust").map(|rust| &rust.target);
    for (host, entry) in hosts.into_iter().flatten() {
        for (profile, packages) in manifest.profiles.iter() {
            let parts: Vec<&Component> = entry
                .components
                .iter()
                .chain(&entry.extensions)
                .filter(|part| {
                    packages.contains(&part.pkg) && (part.target == *host || part.target == "*")
                })
                .collect();
            let complete = parts.iter().all(|part| state(leaves, part) != Leaf::Absent);
            if complete && !parts.is_empty() {
                found.push((host.as_str(), profile, parts));
            }
        }
    }
    found
}

/// The toolchain a user names to reach the channel manifest served at
/// `path`: `stable`, `stable-2026-02-03` or `1.1.0`. `None` for any other
/// path, a manifest's sidecars included.
#[must_use]
pub fn manifest_toolchain(path: &str) -> Option<String> {
    let rest = path.strip_prefix(DIST_HOST)?.strip_prefix("/dist/")?;
    let (date, file) = match rest.split_once('/') {
        Some((date, file)) => (Some(date.parse::<jiff::civil::Date>().ok()?), file),
        None => (None, rest),
    };
    let channel = file.strip_prefix("channel-rust-")?.strip_suffix(".toml")?;
    if !is_valid_channel_file_name(channel) {
        return None;
    }
    Some(match date {
        Some(date) => format!("{channel}-{date}"),
        None => channel.to_string(),
    })
}

/// What the `rustup-init[.exe]` served at `path` is for; `None` for any
/// other path, the installers' sidecars included.
#[must_use]
pub fn installer(path: &str) -> Option<Installer> {
    let names: Vec<&str> = path
        .strip_prefix(DIST_HOST)?
        .strip_prefix("/rustup/")?
        .split('/')
        .collect();
    match names[..] {
        ["dist", host, "rustup-init" | "rustup-init.exe"] => Some(Installer::Current {
            host: host.to_string(),
        }),
        ["archive", version, host, "rustup-init" | "rustup-init.exe"] => Some(Installer::Archive {
            version: version.to_string(),
            host: host.to_string(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_manifest;

    const REAL: &str = include_str!("../tests/fixtures/real-1.100.1/channel-rust-1.100.1.toml");
    const HOST: &str = "x86_64-unknown-linux-gnu";

    /// The real manifest with the `default` profile mirrored for [`HOST`]
    /// (xz and gzip) and one cross target; `holes` are archive-name parts.
    fn real(holes: &[&str]) -> Vec<Affected> {
        let manifest = parse_manifest(REAL).expect("real manifest");
        let selection = crate::ComponentSelection::new(
            vec![HOST.to_string()],
            vec!["wasm32-unknown-unknown".to_string()],
            crate::Profile::Default,
            Vec::new(),
            [crate::Format::Xz, crate::Format::Gz].into(),
        )
        .expect("selection");
        let plan = crate::select_components(&manifest, &selection).expect("plan");
        let mirrored: BTreeSet<&str> = plan.files().iter().map(|f| f.path.as_str()).collect();
        affected(&manifest, |path| {
            if !mirrored.contains(path) {
                Leaf::Absent
            } else if holes.iter().any(|hole| path.contains(hole)) {
                Leaf::Hole
            } else {
                Leaf::Present
            }
        })
        .expect("affected")
        .into_iter()
        .collect()
    }

    fn profile(profile: &'static str, component: &str) -> Affected {
        Affected::Profile {
            host: HOST.to_string(),
            profile,
            components: vec![component.to_string()],
        }
    }

    #[test]
    fn a_component_breaks_the_mirrored_profiles_that_include_it() {
        let component = |name: &str| Affected::Component {
            name: name.to_string(),
            target: HOST.to_string(),
        };
        // `complete` is not mirrored, so it is not reported as broken.
        assert_eq!(
            real(&["/rustc-1.100.1"]),
            [
                profile("default", "rustc"),
                profile("minimal", "rustc"),
                component("rustc"),
            ]
        );
        // A renamed package goes by the name rustup's users give.
        assert_eq!(
            real(&["/clippy-1.100.1"]),
            [profile("default", "clippy"), component("clippy")]
        );
    }

    #[test]
    fn a_missing_rust_std_breaks_its_target_and_its_host() {
        let target = |target: &str| Affected::Target {
            target: target.to_string(),
        };
        assert_eq!(
            real(&["rust-std-1.100.1-wasm32-unknown-unknown"]),
            [target("wasm32-unknown-unknown")]
        );
        assert_eq!(
            real(&["rust-std-1.100.1-x86_64"]),
            [
                profile("default", "rust-std"),
                profile("minimal", "rust-std"),
                target(HOST),
            ]
        );
    }

    #[test]
    fn the_mirrored_part_is_what_the_snapshot_has() {
        let manifest = parse_manifest(REAL).expect("real manifest");
        // Everything but the archives only `complete` needs, for one host.
        let found = mirrored(&manifest, |path| {
            if path.contains("rust-std-1.100.1-wasm32-unknown-unknown") {
                Leaf::Hole
            } else if path.contains(&format!("-{HOST}.tar"))
                && [
                    "cargo",
                    "clippy",
                    "rust-docs",
                    "rust-std",
                    "rustc",
                    "rustfmt",
                ]
                .iter()
                .any(|name| path.contains(&format!("/{name}-1.100.1")))
            {
                Leaf::Present
            } else {
                Leaf::Absent
            }
        })
        .expect("mirrored");
        assert_eq!(
            found.profiles,
            BTreeMap::from([(HOST.to_string(), vec!["minimal", "default"])])
        );
        assert_eq!(
            found.targets,
            BTreeSet::from(["wasm32-unknown-unknown".to_string(), HOST.to_string()])
        );
    }

    #[test]
    fn a_gzip_copy_is_not_needed_when_xz_is_listed() {
        assert_eq!(real(&[".tar.gz"]), []);
        assert_eq!(real(&[]), []);
    }

    #[test]
    fn paths_name_toolchains_and_installers() {
        let toolchain = |path: &str| manifest_toolchain(&format!("{DIST_HOST}/dist/{path}"));
        assert_eq!(
            toolchain("channel-rust-stable.toml").as_deref(),
            Some("stable")
        );
        assert_eq!(
            toolchain("channel-rust-1.1.0.toml").as_deref(),
            Some("1.1.0")
        );
        assert_eq!(
            toolchain("2026-02-03/channel-rust-nightly.toml").as_deref(),
            Some("nightly-2026-02-03")
        );
        for other in [
            "channel-rust-stable.toml.sha256",
            "2026-02-03/rustc-1.1.0-x86_64-unknown-linux-gnu.tar.xz",
            "x/channel-rust-stable.toml",
        ] {
            assert_eq!(toolchain(other), None, "{other}");
        }
        let path = |rest: &str| installer(&format!("{DIST_HOST}/rustup/{rest}"));
        assert_eq!(
            path("dist/x86_64-pc-windows-msvc/rustup-init.exe"),
            Some(Installer::Current {
                host: "x86_64-pc-windows-msvc".to_string()
            })
        );
        assert_eq!(
            path(&format!("archive/1.29.4/{HOST}/rustup-init")),
            Some(Installer::Archive {
                version: "1.29.4".to_string(),
                host: HOST.to_string()
            })
        );
        assert_eq!(path(&format!("dist/{HOST}/rustup-init.sha256")), None);
        assert_eq!(path("release-stable.toml"), None);
    }
}
