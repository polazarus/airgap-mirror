//! `Cargo.lock`: the packages a build pinned (A3, DESIGN §7.3).
//!
//! A lockfile names every package of one build, with the exact version each
//! resolved to. The ones from crates.io are what a mirror forces in: the
//! operator's own build then finds every version it locked. Packages from a
//! git source (phase 5), from another registry, or from the workspace itself
//! are **reported, not followed**: the mirror does not carry them, and a
//! lockfile naming them is still a valid input.
//!
//! Formats 3 and 4 are read. They differ only in when cargo wrote them; a
//! package is the same shape in both, and the format number is checked so
//! that a format this build does not know is refused rather than
//! half-read.
//!
//! Strict, like every document here: an unknown field in the file or a
//! package, a missing `name` or `version`, a version the sparse index cannot
//! carry, or a checksum that is not 64 lowercase hex characters is an
//! error.

use toml::{Table, Value};

use agm_core::store::Hash;

use crate::Error;

/// The registry source cargo writes for crates.io.
const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// The sparse source cargo writes for crates.io.
const SPARSE: &str = "sparse+https://index.crates.io/";

/// The fields a lockfile may carry at the top level.
const TOP_FIELDS: [&str; 4] = ["version", "package", "metadata", "patch"];

/// The fields a `[[package]]` may carry.
const PACKAGE_FIELDS: [&str; 6] = [
    "name",
    "version",
    "source",
    "checksum",
    "dependencies",
    "replace",
];

/// The lockfile formats this build reads.
const FORMATS: [i64; 2] = [3, 4];

/// One package of a lockfile, from crates.io: the version is exact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockedPackage {
    /// The crate name.
    pub name: String,
    /// The exact version, as the lockfile spells it.
    pub version: String,
    /// The `.crate` checksum cargo recorded.
    pub checksum: String,
}

/// What a package the mirror does not follow comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtherKind {
    /// A path in the workspace or beside it: the operator's own code.
    Local,
    /// A git source (phase 5).
    Git,
    /// A registry other than crates.io.
    Registry,
    /// Anything else, such as a `path+file://` source.
    Other,
}

impl OtherKind {
    /// The word used in a report.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            OtherKind::Local => "local",
            OtherKind::Git => "git",
            OtherKind::Registry => "another registry",
            OtherKind::Other => "other",
        }
    }
}

/// A package the lockfile names but the mirror does not follow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherPackage {
    /// The package name.
    pub name: String,
    /// The exact version.
    pub version: String,
    /// The source as written, or `None` for a path package.
    pub source: Option<String>,
    /// What kind of source it is.
    pub kind: OtherKind,
}

/// What one lockfile pins (A3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lockfile {
    /// The format it declares: 3 or 4.
    pub format: u64,
    /// The crates.io packages, in the order the file lists them.
    pub crates: Vec<LockedPackage>,
    /// The packages the mirror does not follow, for the operator's report.
    pub other: Vec<OtherPackage>,
}

/// Parse a `Cargo.lock`.
///
/// # Errors
/// Returns [`Error::Toml`] for a file that is not valid TOML,
/// [`Error::LockfileFormat`] for a format other than 3 or 4,
/// [`Error::Lockfile`] for an unknown or missing field, a wrong type, a
/// name the sparse-index layout cannot carry, a version a `.crate` path
/// cannot carry, or a checksum that is not 64 lowercase hex characters.
pub fn parse_lockfile(text: &str) -> Result<Lockfile, Error> {
    let table: Table = toml::from_str(text).map_err(|error| Error::Toml(error.to_string()))?;
    check_fields(&table, "", &TOP_FIELDS)?;
    let mut lockfile = Lockfile {
        format: format_of(&table)?,
        crates: Vec::new(),
        other: Vec::new(),
    };
    let Some(packages) = table.get("package") else {
        return Ok(lockfile);
    };
    let packages = packages.as_array().ok_or_else(|| Error::Lockfile {
        path: "package".to_string(),
        what: "expected an array of tables".to_string(),
    })?;
    for (index, package) in packages.iter().enumerate() {
        let path = format!("package[{index}]");
        let package = package.as_table().ok_or_else(|| Error::Lockfile {
            path: path.clone(),
            what: "expected a table".to_string(),
        })?;
        read_package(package, &path, &mut lockfile)?;
    }
    Ok(lockfile)
}

/// The format a lockfile declares: 3 or 4 (A3).
fn format_of(table: &Table) -> Result<u64, Error> {
    let found = table
        .get("version")
        .and_then(Value::as_integer)
        .ok_or_else(|| Error::Lockfile {
            path: "version".to_string(),
            what: "missing, or not an integer".to_string(),
        })?;
    if !FORMATS.contains(&found) {
        return Err(Error::LockfileFormat {
            found: found.unsigned_abs(),
        });
    }
    Ok(found.unsigned_abs())
}

/// Read one `[[package]]` into `lockfile`.
fn read_package(table: &Table, path: &str, lockfile: &mut Lockfile) -> Result<(), Error> {
    check_fields(table, path, &PACKAGE_FIELDS)?;
    let name = string(table, path, "name")?;
    if !crate::is_valid_crate_name(&name) {
        return Err(Error::Lockfile {
            path: format!("{path}.name"),
            what: format!("{name:?} is not a crate name"),
        });
    }
    let version = string(table, path, "version")?;
    if !crate::is_valid_version(&version) {
        return Err(Error::Lockfile {
            path: format!("{path}.version"),
            what: format!("{version:?} is not a version a .crate path can carry"),
        });
    }
    if semver::Version::parse(&version).is_err() {
        return Err(Error::Lockfile {
            path: format!("{path}.version"),
            what: format!("{version:?} is not a semver version"),
        });
    }
    let checksum = match table.get("checksum") {
        Some(Value::String(checksum)) => {
            if Hash::from_hex(checksum).is_err() {
                return Err(Error::Lockfile {
                    path: format!("{path}.checksum"),
                    what: "expected 64 lowercase hex characters".to_string(),
                });
            }
            Some(checksum.clone())
        }
        Some(_) => {
            return Err(Error::Lockfile {
                path: format!("{path}.checksum"),
                what: "expected a string".to_string(),
            });
        }
        None => None,
    };
    check_dependencies(table, path)?;
    if let Some(Value::String(_)) = table.get("replace") {
        // A `replace` names a package, never a path or a source.
    } else if table.contains_key("replace") {
        return Err(Error::Lockfile {
            path: format!("{path}.replace"),
            what: "expected a string".to_string(),
        });
    }
    let source = match table.get("source") {
        Some(Value::String(source)) => Some(source.clone()),
        Some(_) => {
            return Err(Error::Lockfile {
                path: format!("{path}.source"),
                what: "expected a string".to_string(),
            });
        }
        None => None,
    };
    match source {
        Some(source) if is_crates_io(&source) => {
            // A crates.io package always carries its checksum: without it
            // nothing can check the `.crate` file against the index.
            let Some(checksum) = checksum else {
                return Err(Error::Lockfile {
                    path: format!("{path}.checksum"),
                    what: "a crates.io package needs its checksum".to_string(),
                });
            };
            if lockfile
                .crates
                .iter()
                .any(|kept| kept.name == name && kept.version == version)
            {
                return Err(Error::Lockfile {
                    path: format!("{path}.name"),
                    what: format!("{name} {version} is listed twice"),
                });
            }
            lockfile.crates.push(LockedPackage {
                name,
                version,
                checksum,
            });
        }
        source => lockfile.other.push(OtherPackage {
            kind: source.as_deref().map_or(OtherKind::Local, classify),
            source,
            name,
            version,
        }),
    }
    Ok(())
}

/// Check the `dependencies` of a package: names, or names and versions.
fn check_dependencies(table: &Table, path: &str) -> Result<(), Error> {
    let Some(dependencies) = table.get("dependencies") else {
        return Ok(());
    };
    let names = dependencies.as_array().ok_or_else(|| Error::Lockfile {
        path: format!("{path}.dependencies"),
        what: "expected an array of strings".to_string(),
    })?;
    for (index, dependency) in names.iter().enumerate() {
        let at = format!("{path}.dependencies[{index}]");
        let Some(text) = dependency.as_str() else {
            return Err(Error::Lockfile {
                path: at,
                what: "expected a string".to_string(),
            });
        };
        if text.trim().is_empty() {
            return Err(Error::Lockfile {
                path: at,
                what: "is empty".to_string(),
            });
        }
    }
    Ok(())
}

/// Whether `source` is crates.io, in either the registry or the sparse form.
fn is_crates_io(source: &str) -> bool {
    source == REGISTRY || source == SPARSE || source == SPARSE.trim_end_matches('/')
}

/// What source outside crates.io a package comes from.
fn classify(source: &str) -> OtherKind {
    if source.starts_with("git+") {
        OtherKind::Git
    } else if source.starts_with("registry+") {
        OtherKind::Registry
    } else {
        OtherKind::Other
    }
}

/// Refuse an unknown field of a table.
fn check_fields(table: &Table, path: &str, allowed: &[&str]) -> Result<(), Error> {
    for key in table.keys() {
        if !allowed.contains(&key.as_str()) {
            let path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            return Err(Error::Lockfile {
                path,
                what: "unknown field".to_string(),
            });
        }
    }
    Ok(())
}

/// A string field of a table.
fn string(table: &Table, path: &str, field: &str) -> Result<String, Error> {
    let path = format!("{path}.{field}");
    match table.get(field) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(Error::Lockfile {
            path,
            what: "expected a string".to_string(),
        }),
        None => Err(Error::Lockfile {
            path,
            what: "missing".to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lockfile of the given format with the given package tables.
    fn lockfile(format: i64, packages: &str) -> String {
        format!("version = {format}\n{packages}")
    }

    /// One `[[package]]` of a crates.io crate.
    fn crates_io(name: &str, version: &str) -> String {
        let checksum = Hash::of(name.as_bytes()).to_hex();
        format!(
            "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n\
             source = \"{REGISTRY}\"\nchecksum = \"{checksum}\"\n"
        )
    }

    #[test]
    fn both_crates_io_source_forms_are_kept() {
        for source in [REGISTRY, SPARSE, SPARSE.trim_end_matches('/')] {
            let text = lockfile(
                4,
                &format!(
                    "[[package]]\nname = \"serde\"\nversion = \"1.0.229\"\n\
                     source = \"{source}\"\nchecksum = \"{}\"\n",
                    Hash::of(b"serde").to_hex()
                ),
            );
            let parsed = parse_lockfile(&text).expect(source);
            assert_eq!(parsed.crates.len(), 1, "{source}");
            assert_eq!(parsed.crates[0].name, "serde");
            assert_eq!(parsed.crates[0].version, "1.0.229");
        }
    }

    #[test]
    fn git_and_other_sources_are_reported_not_refused() {
        let text = lockfile(
            3,
            &format!(
                "{}\
                 [[package]]\nname = \"ripgrep\"\nversion = \"13.0.0\"\n\
                 [[package]]\nname = \"from-git\"\nversion = \"0.1.0\"\n\
                 source = \"git+https://github.com/example/from-git?rev=abc#abc\"\n\
                 [[package]]\nname = \"from-other\"\nversion = \"0.2.0\"\n\
                 source = \"registry+https://example.org/index\"\n",
                crates_io("memchr", "2.4.0")
            ),
        );
        let parsed = parse_lockfile(&text).expect("parses");
        assert_eq!(parsed.crates.len(), 1);
        let kinds: Vec<(&str, OtherKind)> = parsed
            .other
            .iter()
            .map(|package| (package.name.as_str(), package.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("ripgrep", OtherKind::Local),
                ("from-git", OtherKind::Git),
                ("from-other", OtherKind::Registry)
            ]
        );
        assert_eq!(parsed.other[0].source, None);
        assert!(
            parsed.other[1]
                .source
                .as_deref()
                .unwrap()
                .starts_with("git+")
        );
    }

    #[test]
    fn dependencies_may_name_a_version() {
        let text = lockfile(
            4,
            &format!(
                "{}\
                 [[package]]\nname = \"root\"\nversion = \"0.1.0\"\n\
                 dependencies = [\n \"serde\",\n \"serde_json 1.0.0\",\n]\n",
                crates_io("serde", "1.0.229")
            ),
        );
        let parsed = parse_lockfile(&text).expect("parses");
        assert_eq!(parsed.crates.len(), 1);
        assert_eq!(parsed.other.len(), 1);
    }

    #[test]
    fn a_format_this_build_does_not_read_is_refused() {
        for found in [1, 2, 5] {
            let error = parse_lockfile(&lockfile(found, "")).unwrap_err();
            assert!(
                matches!(error, Error::LockfileFormat { found: f } if f == u64::try_from(found).unwrap()),
                "{found}: {error}"
            );
        }
        let error = parse_lockfile("package = []\n").unwrap_err();
        assert!(matches!(error, Error::Lockfile { .. }), "{error}");
    }

    #[test]
    fn unknown_and_missing_fields_are_refused() {
        for (text, needle) in [
            (
                "version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nextra = 1\n",
                "unknown field",
            ),
            ("version = 4\n[[package]]\nname = \"a\"\n", "version"),
            ("version = 4\n[[package]]\nversion = \"1.0.0\"\n", "name"),
            (
                "version = 4\n[[package]]\nname = 1\nversion = \"1.0.0\"\n",
                "expected a string",
            ),
            (
                "version = 4\n[[package]]\nname = \"bad/name\"\nversion = \"1.0.0\"\n",
                "not a crate name",
            ),
            (
                "version = 4\n[[package]]\nname = \"a\"\nversion = \"a/b\"\n",
                ".crate path",
            ),
            (
                "version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
                "needs its checksum",
            ),
            (
                "version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
                 checksum = \"xyz\"\n",
                "64 lowercase hex",
            ),
            (
                "version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\n\
              dependencies = [1]\n",
                "expected a string",
            ),
        ] {
            let error = parse_lockfile(text).unwrap_err();
            assert!(error.to_string().contains(needle), "{text:?}: {error}");
        }
    }

    #[test]
    fn a_duplicate_entry_is_refused() {
        let text = lockfile(
            4,
            &format!(
                "{}{}",
                crates_io("serde", "1.0.229"),
                crates_io("serde", "1.0.229")
            ),
        );
        let error = parse_lockfile(&text).unwrap_err();
        assert!(error.to_string().contains("listed twice"), "{error}");
    }

    #[test]
    fn a_file_that_is_not_toml_is_refused() {
        let error = parse_lockfile("version = [\n").unwrap_err();
        assert!(matches!(error, Error::Toml(_)), "{error}");
    }

    #[test]
    fn the_documents_cargo_writes_beside_packages_are_ignored() {
        // `[metadata]` and `[patch]` are cargo's own, with keys this crate
        // cannot enumerate; they carry nothing the mirror reads.
        let text = "version = 4\n[metadata]\n\"checksum a 1.0.0\" = \"abc\"\n\
                    [patch]\nunused = []\n";
        let parsed = parse_lockfile(text).expect("parses");
        assert!(parsed.crates.is_empty() && parsed.other.is_empty());
    }

    #[test]
    fn a_lockfile_with_no_packages_is_empty() {
        let parsed = parse_lockfile(&lockfile(4, "")).expect("parses");
        assert_eq!(parsed.format, 4);
        assert!(parsed.crates.is_empty() && parsed.other.is_empty());
    }
}
