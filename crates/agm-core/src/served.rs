//! What each source kind declares about the paths of its snapshots
//! (protocol §3.3): its fixed index host, the leaves that travel
//! structural, the paths served only from an overlay, and the readable
//! names of its files in a volume (protocol §5.2).
//!
//! Serving (`agm-serve`), the static tree, export (`agm-export`) and the
//! import overlay (`agm-import`) all read these rules here, so they cannot
//! disagree about a kind. A path is given as its host and its tree entry
//! names below the host: percent-decoded, without a directory URL's `.`
//! entry.

use crate::root::Kind;

/// The name prefix of `agm`'s own tree entries: structural, never served
/// (protocol §3.3).
pub const HIDDEN_PREFIX: &str = ".agm-";

/// The crates.io sparse-index host (protocol §3.3).
pub const CARGO_INDEX_HOST: &str = "index.crates.io";

/// The one file of the cargo index host served raw, not filtered.
pub const CARGO_CONFIG: &str = "config.json";

/// The `PyPI` host of the JSON API and the simple index (protocol §3.3).
pub const PYPI_HOST: &str = "pypi.org";

/// The name of a simple page's PEP 691 JSON form in a `pypi` overlay,
/// beside its HTML form at `.`: hidden, so served only as the answer to
/// a request whose `Accept` prefers JSON (H7, decision 60).
pub const PYPI_JSON_ENTRY: &str = ".agm-json";

/// The content type of a `PyPI` simple page in HTML, as `agm serve` and a
/// static tree answer it: what every client measured reads (H7).
pub const PYPI_HTML_TYPE: &str = "text/html; charset=utf-8";

/// The content type of a `PyPI` simple page in PEP 691 JSON.
pub const PYPI_JSON_TYPE: &str = "application/vnd.pypi.simple.v1+json";

/// The first path segments below [`PYPI_HOST`] that are filtered.
pub const PYPI_FILTERED: [&str; 2] = ["simple", "pypi"];

/// Whether an entry name is `agm`'s own, never served.
#[must_use]
pub fn is_hidden(name: &str) -> bool {
    name.starts_with(HIDDEN_PREFIX)
}

impl Kind {
    /// The one index host every repository of this kind serves, so a site
    /// holds one repository of it (decision 38): cargo's sparse index and
    /// `PyPI`. `None` for a kind whose hosts follow its configuration.
    #[must_use]
    pub fn index_host(self) -> Option<&'static str> {
        match self {
            Kind::Cargo => Some(CARGO_INDEX_HOST),
            Kind::Pypi => Some(PYPI_HOST),
            _ => None,
        }
    }

    /// Whether the leaf at `host`/`names` is served only from an overlay,
    /// derived offline, never raw (protocol §3.3, §12):
    ///
    /// - `cargo`: everything under [`CARGO_INDEX_HOST`] but [`CARGO_CONFIG`];
    /// - `pypi`: the paths under [`PYPI_HOST`] whose first segment is one of
    ///   [`PYPI_FILTERED`].
    #[must_use]
    pub fn is_filtered<S: AsRef<str>>(self, host: &str, names: &[S]) -> bool {
        match self {
            Kind::Cargo => {
                host == CARGO_INDEX_HOST
                    && !matches!(names, [only] if only.as_ref() == CARGO_CONFIG)
            }
            Kind::Pypi => {
                host == PYPI_HOST
                    && names
                        .first()
                        .is_some_and(|first| PYPI_FILTERED.contains(&first.as_ref()))
            }
            _ => false,
        }
    }

    /// Whether the leaf at `host`/`names` is structural (protocol §2,
    /// §3.3): it travels in `meta/` with the tree, never as payload. Every
    /// `.agm-` leaf is; for `cargo`, every leaf under [`CARGO_INDEX_HOST`];
    /// for `apt`, every leaf below a `dists` segment (`InRelease`, `Release`,
    /// `Release.gpg`, the indexes and their `by-hash` names), except below a
    /// `pool` segment under it, where Docker keeps its `.deb` files
    /// (`docs/refs/apt.md` §6); for `pypi`, every leaf under [`PYPI_HOST`]:
    /// the simple pages and the JSON API pages, while the distribution
    /// files and their `.metadata` files are payload. The other kinds
    /// declare theirs with their phase.
    #[must_use]
    pub fn is_structural<S: AsRef<str>>(self, host: &str, names: &[S]) -> bool {
        if is_hidden(host) || names.iter().any(|name| is_hidden(name.as_ref())) {
            return true;
        }
        match self {
            Kind::Cargo => host == CARGO_INDEX_HOST,
            Kind::Apt => names
                .iter()
                .position(|name| name.as_ref() == "dists")
                .is_some_and(|at| !names[at..].iter().any(|name| name.as_ref() == "pool")),
            Kind::Rustup => {
                let names: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
                host == "static.rust-lang.org" && rustup_structural_path(&names)
            }
            Kind::Pypi => host == PYPI_HOST,
            _ => false,
        }
    }

    /// Whether the leaf at `host`/`names` is also served from the
    /// repository's other kept roots, after every live snapshot (protocol
    /// §12): the apt grace period, for its payload, the `pool/` files. A
    /// client whose lists are older than the live snapshot asks for `.deb`
    /// files that snapshot dropped; its indexes come from the live
    /// snapshot only. No other kind has one: their clients read the index
    /// before every download (decision 40).
    #[must_use]
    pub fn is_grace_path<S: AsRef<str>>(self, host: &str, names: &[S]) -> bool {
        self.has_grace() && !names.is_empty() && !self.is_structural(host, names)
    }

    /// Where this kind's repositories come in a site's lookup, lowest
    /// first, before the repository id (protocol §3.2, decision 65): `uv`
    /// before the others, so on a `github.com` path a `uv` and a
    /// `github-release` repository both hold, the `uv` one answers, as the
    /// hashes uv checks are the ones its repository synced against.
    #[must_use]
    pub fn lookup_rank(self) -> u8 {
        u8::from(self != Kind::Uv)
    }

    /// Whether this kind has a grace period ([`Kind::is_grace_path`]):
    /// apt only.
    #[must_use]
    pub fn has_grace(self) -> bool {
        self == Kind::Apt
    }

    /// The content type of the overlay leaf at `host`/`names`, which no
    /// extension names (protocol §12): for `pypi`, a simple page's HTML
    /// (`.`) and JSON ([`PYPI_JSON_ENTRY`]) forms, and the JSON API pages.
    /// `None` for every other kind and path.
    #[must_use]
    pub fn overlay_content_type<S: AsRef<str>>(
        self,
        host: &str,
        names: &[S],
    ) -> Option<&'static str> {
        if self != Kind::Pypi || host != PYPI_HOST {
            return None;
        }
        Some(match names.last()?.as_ref() {
            "." => PYPI_HTML_TYPE,
            PYPI_JSON_ENTRY => PYPI_JSON_TYPE,
            _ => "application/json",
        })
    }

    /// Whether the overlay of this kind is derived from the leaf at
    /// `host`/`names`: the raw files at the filtered paths, `agm`'s own
    /// leaves aside: cargo's index files, `PyPI`'s pages (H7).
    #[must_use]
    pub fn is_overlay_input<S: AsRef<str>>(self, host: &str, names: &[S]) -> bool {
        matches!(self, Kind::Cargo | Kind::Pypi)
            && self.is_filtered(host, names)
            && !names.iter().any(|name| is_hidden(name.as_ref()))
    }

    /// The readable name of the payload file served at `path`, `host/…`
    /// (protocol §5.2): its last segment, except where the kind serves
    /// files under a fixed last segment. Cargo asks for
    /// `crates/<name>/<version>/download`, named `<name>-<version>.crate`
    /// as crates.io names the file.
    #[must_use]
    pub fn payload_name(self, path: &str) -> String {
        // Export walks present root-relative paths with a leading slash.
        let path = path.strip_prefix('/').unwrap_or(path);
        if self == Kind::Rustup && matches!(path, "sh.rustup.rs/" | "sh.rustup.rs/.") {
            return "rustup-init.sh".to_string();
        }
        let segments: Vec<&str> = path.split('/').collect();
        if self == Kind::Cargo
            && let [.., "crates", name, version, "download"] = segments.as_slice()
        {
            return format!("{name}-{version}.crate");
        }
        segments.last().copied().unwrap_or_default().to_string()
    }

    /// The extension of a structural upstream file of this kind whose
    /// served name has none (protocol §5.2).
    #[must_use]
    pub fn index_extension(self) -> &'static str {
        match self {
            // crates.io index files and PyPI's pages: a snapshot carries
            // the simple pages (`.`) in JSON too (H4, decision 60).
            Kind::Cargo | Kind::Pypi => "json",
            _ => "txt",
        }
    }
}

/// Whether a static.rust-lang.org path is exactly a channel manifest or one
/// of its two sidecars, or the rustup release-stable document. Component
/// archives, installers and their sidecars, artifacts, and manifests.txt are
/// deliberately not structural (protocol §3.3).
fn rustup_structural_path(names: &[&str]) -> bool {
    if names == ["rustup", "release-stable.toml"] {
        return true;
    }
    let (date, leaf) = match names {
        ["dist", leaf] => (None, *leaf),
        ["dist", date, leaf] => (Some(*date), *leaf),
        _ => return false,
    };
    if let Some(date) = date {
        let Ok(parsed) = date.parse::<jiff::civil::Date>() else {
            return false;
        };
        if parsed.to_string() != date {
            return false;
        }
    }
    let manifest = leaf
        .strip_suffix(".sha256")
        .or_else(|| leaf.strip_suffix(".asc"))
        .unwrap_or(leaf);
    let Some(name) = manifest
        .strip_prefix("channel-rust-")
        .and_then(|name| name.strip_suffix(".toml"))
    else {
        return false;
    };
    name.len() <= 64 && (matches!(name, "stable" | "beta" | "nightly") || rustup_version(name))
}

/// The release-version grammar accepted in rustup channel filenames. This is
/// kept here rather than adding a core -> source-crate dependency.
fn rustup_version(version: &str) -> bool {
    if let Some(base) = version.strip_suffix("-nightly") {
        return rustup_base_version(base);
    }
    if let Some((base, suffix)) = version.split_once("-beta") {
        return rustup_base_version(base)
            && version.matches("-beta").count() == 1
            && (suffix.is_empty()
                || suffix.strip_prefix('.').is_some_and(|digits| {
                    !digits.is_empty()
                        && digits.len() <= 2
                        && digits.bytes().all(|byte| byte.is_ascii_digit())
                }));
    }
    rustup_base_version(version)
}

/// The numeric major.minor[.patch] core of a rustup release version.
fn rustup_base_version(version: &str) -> bool {
    let mut parts = version.split('.');
    let (Some(major), Some(minor), patch, None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    rustup_number(major, 1)
        && rustup_number(minor, 3)
        && patch.is_none_or(|part| rustup_number(part, 2))
}

/// One bounded decimal version component without a leading zero.
fn rustup_number(part: &str, maximum_digits: usize) -> bool {
    !part.is_empty()
        && part.len() <= maximum_digits
        && part.bytes().all(|byte| byte.is_ascii_digit())
        && (part == "0" || !part.starts_with('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Kind; 8] = [
        Kind::Apt,
        Kind::Cargo,
        Kind::Pypi,
        Kind::Rustup,
        Kind::Uv,
        Kind::Git,
        Kind::GithubRelease,
        Kind::Http,
    ];

    /// Paths of every kind, as host and names.
    fn paths() -> Vec<(&'static str, Vec<&'static str>)> {
        vec![
            (CARGO_INDEX_HOST, vec![CARGO_CONFIG]),
            (CARGO_INDEX_HOST, vec!["se", "rd", "serde"]),
            (CARGO_INDEX_HOST, vec!["3", "s", "syn"]),
            (CARGO_INDEX_HOST, vec![".agm-names"]),
            (CARGO_INDEX_HOST, vec![]),
            (
                "static.crates.io",
                vec!["crates", "serde", "1.0.0", "download"],
            ),
            (PYPI_HOST, vec!["simple", "numpy"]),
            (PYPI_HOST, vec!["simple"]),
            (PYPI_HOST, vec!["pypi", "numpy", "json"]),
            (PYPI_HOST, vec!["api", "x"]),
            (PYPI_HOST, vec![".agm-names"]),
            ("files.pythonhosted.org", vec!["packages", "aa", "a.tar.gz"]),
            (
                "deb.debian.org",
                vec!["debian", "dists", "trixie", "InRelease"],
            ),
            (
                "deb.debian.org",
                vec!["debian", "pool", "main", "c", "curl", "c.deb"],
            ),
            (
                "static.rust-lang.org",
                vec!["dist", "channel-rust-stable.toml"],
            ),
            (
                "github.com",
                vec!["o", "r", "releases", "download", "v1", "a"],
            ),
        ]
    }

    #[test]
    fn the_rules_of_each_kind_agree() {
        for kind in ALL {
            for (host, names) in paths() {
                let hidden = names.iter().any(|name| is_hidden(name));
                // `agm`'s own leaves always travel structural.
                if hidden {
                    assert!(
                        kind.is_structural(host, &names),
                        "{kind:?} {host} {names:?}"
                    );
                }
                // The overlay is built from filtered raw files only, and
                // those travel structural, so a site that lost its payload
                // still has them to derive the overlay from.
                if kind.is_overlay_input(host, &names) {
                    assert!(kind.is_filtered(host, &names), "{kind:?} {host} {names:?}");
                    assert!(
                        kind.is_structural(host, &names),
                        "{kind:?} {host} {names:?}"
                    );
                }
                // A kind that filters has an overlay builder for every
                // filtered raw file.
                if kind.is_filtered(host, &names) && !hidden {
                    assert!(
                        kind.is_overlay_input(host, &names),
                        "{kind:?} {host} {names:?}"
                    );
                }
                // Only a kind with a fixed index host filters, and only
                // on that host.
                if kind.is_filtered(host, &names) {
                    assert_eq!(kind.index_host(), Some(host), "{kind:?} {names:?}");
                }
            }
        }
    }

    #[test]
    fn cargo_and_pypi_filter_their_index_hosts() {
        let filtered = |kind: Kind, host, names: &[&str]| kind.is_filtered(host, names);
        assert!(!filtered(Kind::Cargo, CARGO_INDEX_HOST, &[CARGO_CONFIG]));
        assert!(filtered(
            Kind::Cargo,
            CARGO_INDEX_HOST,
            &["se", "rd", "serde"]
        ));
        assert!(filtered(Kind::Cargo, CARGO_INDEX_HOST, &[]));
        assert!(!filtered(Kind::Cargo, "static.crates.io", &["crates"]));
        assert!(filtered(Kind::Pypi, PYPI_HOST, &["simple", "numpy"]));
        assert!(filtered(Kind::Pypi, PYPI_HOST, &["pypi", "numpy", "json"]));
        assert!(!filtered(Kind::Pypi, PYPI_HOST, &["api", "x"]));
        assert!(!filtered(Kind::Pypi, PYPI_HOST, &[]));
        for kind in [Kind::Apt, Kind::Rustup, Kind::Uv, Kind::Git, Kind::Http] {
            assert!(!filtered(kind, CARGO_INDEX_HOST, &["se", "rd", "serde"]));
            assert!(!filtered(kind, PYPI_HOST, &["simple", "numpy"]));
        }
        assert!(Kind::Cargo.is_structural(CARGO_INDEX_HOST, &[CARGO_CONFIG]));
        assert!(!Kind::Cargo.is_structural("static.crates.io", &["crates"]));
        assert!(!Kind::Http.is_structural(CARGO_INDEX_HOST, &[CARGO_CONFIG]));
        assert!(Kind::Http.is_structural("x.org", &["a", ".agm-refs"]));
        let apt = |names: &[&str]| Kind::Apt.is_structural("deb.debian.org", names);
        assert!(apt(&["debian", "dists", "trixie", "InRelease"]));
        assert!(apt(&[
            "debian", "dists", "trixie", "main", "by-hash", "SHA256", "00"
        ]));
        assert!(!apt(&["debian", "pool", "main", "c", "curl", "c.deb"]));
        assert!(!apt(&[
            "linux", "debian", "dists", "trixie", "pool", "stable", "d.deb"
        ]));
        assert!(!Kind::Http.is_structural("deb.debian.org", &["debian", "dists", "x"]));
    }

    #[test]
    fn pypi_overlay_leaves_have_their_types() {
        let of = |names: &[&str]| Kind::Pypi.overlay_content_type(PYPI_HOST, names);
        assert_eq!(of(&["simple", "six", "."]), Some(PYPI_HTML_TYPE));
        assert_eq!(of(&["simple", PYPI_JSON_ENTRY]), Some(PYPI_JSON_TYPE));
        assert_eq!(
            of(&["pypi", "six", "1.17.0", "json"]),
            Some("application/json")
        );
        assert_eq!(of(&[]), None);
        assert_eq!(Kind::Cargo.overlay_content_type(PYPI_HOST, &["x"]), None);
        assert_eq!(
            Kind::Pypi.overlay_content_type("files.pythonhosted.org", &["x"]),
            None
        );
    }

    #[test]
    fn pypi_pages_are_structural_and_its_files_payload() {
        for names in [
            &["simple", "six", "."][..],
            &["pypi", "six", "1.17.0", "json"][..],
            &[".agm-names"][..],
        ] {
            assert!(Kind::Pypi.is_structural(PYPI_HOST, names), "{names:?}");
        }
        let file = ["packages", "b7", "ce", "six-1.17.0-py2.py3-none-any.whl"];
        assert!(!Kind::Pypi.is_structural("files.pythonhosted.org", &file));
        let metadata = [
            "packages",
            "b7",
            "ce",
            "six-1.17.0-py2.py3-none-any.whl.metadata",
        ];
        assert!(!Kind::Pypi.is_structural("files.pythonhosted.org", &metadata));
        assert!(!Kind::Http.is_structural(PYPI_HOST, &["simple", "six", "."]));
    }

    #[test]
    fn rustup_structure_is_exact_and_script_naming_preserves_the_served_path() {
        let structural = |names: &[&str]| Kind::Rustup.is_structural("static.rust-lang.org", names);
        for names in [
            &["dist", "channel-rust-stable.toml"][..],
            &["dist", "channel-rust-beta.toml.sha256"][..],
            &["dist", "channel-rust-nightly.toml.asc"][..],
            &["dist", "channel-rust-1.100.1.toml"][..],
            &["dist", "channel-rust-1.101.0-beta.7.toml.sha256"][..],
            &["dist", "channel-rust-1.103.0-nightly.toml"][..],
            &["dist", "2026-12-19", "channel-rust-nightly.toml"][..],
            &["dist", "2026-12-19", "channel-rust-stable.toml.asc"][..],
            &["rustup", "release-stable.toml"][..],
        ] {
            assert!(structural(names), "{names:?}");
        }
        for names in [
            &["manifests.txt"][..],
            &["dist", "channel-rust-stable.toml.extra"][..],
            &["dist", "channel-rust-not-a-version.toml"][..],
            &["dist", "2026-02-30", "channel-rust-stable.toml"][..],
            &["dist", "2026-12-19", "extra", "channel-rust-stable.toml"][..],
            &[
                "dist",
                "2026-12-19",
                "rustc-1.0.0-x86_64-unknown-linux-gnu.tar.xz",
            ][..],
            &[
                "dist",
                "2026-12-19",
                "artifacts",
                "channel-rust-stable.toml",
            ][..],
            &["rustup", "dist", "x86_64-unknown-linux-gnu", "rustup-init"][..],
            &[
                "rustup",
                "dist",
                "x86_64-unknown-linux-gnu",
                "rustup-init.sha256",
            ][..],
            &["rustup", "archive", "1.29.4", "x", "rustup-init.exe.sha256"][..],
            &["rustup", "release-stable.toml.sha256"][..],
        ] {
            assert!(!structural(names), "{names:?}");
        }
        assert!(!Kind::Rustup.is_structural("sh.rustup.rs", &["."]));
        assert!(!Kind::Http.is_structural(
            "static.rust-lang.org",
            &["dist", "channel-rust-stable.toml"]
        ));
        for path in [
            "sh.rustup.rs/",
            "sh.rustup.rs/.",
            "/sh.rustup.rs/",
            "/sh.rustup.rs/.",
        ] {
            assert_eq!(Kind::Rustup.payload_name(path), "rustup-init.sh");
            assert_eq!(
                Kind::Http.payload_name(path),
                if path.ends_with("/.") { "." } else { "" }
            );
        }
        assert_eq!(Kind::Rustup.payload_name("sh.rustup.rs"), "sh.rustup.rs");
        assert_eq!(Kind::Rustup.payload_name("sh.rustup.rs/other"), "other");
    }

    #[test]
    fn only_apt_payload_has_a_grace_period() {
        let grace = |kind: Kind, names: &[&str]| kind.is_grace_path("deb.debian.org", names);
        assert!(grace(
            Kind::Apt,
            &["debian", "pool", "main", "c", "curl", "c.deb"]
        ));
        assert!(grace(
            Kind::Apt,
            &[
                "linux", "debian", "dists", "trixie", "pool", "stable", "d.deb"
            ]
        ));
        assert!(!grace(
            Kind::Apt,
            &["debian", "dists", "trixie", "InRelease"]
        ));
        assert!(!grace(Kind::Apt, &["debian", "pool", ".agm-refs"]));
        assert!(!grace(Kind::Apt, &[]));
        for kind in [Kind::Cargo, Kind::Pypi, Kind::Http] {
            assert!(!kind.has_grace());
            assert!(!grace(
                kind,
                &["debian", "pool", "main", "c", "curl", "c.deb"]
            ));
        }
    }

    #[test]
    fn payload_names_and_index_extensions() {
        assert_eq!(
            Kind::Cargo.payload_name("static.crates.io/crates/serde/1.0.0/download"),
            "serde-1.0.0.crate"
        );
        assert_eq!(
            Kind::Http.payload_name("x.org/crates/a/1/download"),
            "download"
        );
        assert_eq!(
            Kind::Apt.payload_name("deb.debian.org/debian/pool/c.deb"),
            "c.deb"
        );
        assert_eq!(Kind::Pypi.index_extension(), "json");
        assert_eq!(Kind::Cargo.index_extension(), "json");
        assert_eq!(Kind::Apt.index_extension(), "txt");
    }
}
