//! The Python builds a uv version knows: `download-metadata.json` at its
//! tag (check C3), and a python-build-standalone release's `SHA256SUMS`
//! (`docs/refs/uv.md` §2).

use std::collections::BTreeMap;

use agm_core::store::Hash;

use crate::Error;

/// One build of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonBuild {
    /// The list's key, e.g. `cpython-3.12.16-linux-x86_64-gnu`.
    pub key: String,
    /// The implementation: `cpython`, `pypy`, `graalpy`.
    pub name: String,
    /// The architecture family, e.g. `x86_64`, `aarch64`, `wasm32`.
    pub arch: String,
    /// Its variant, e.g. `v2` for `x86_64_v2`.
    pub arch_variant: Option<String>,
    /// `linux`, `darwin`, `windows`, `emscripten`.
    pub os: String,
    /// `gnu`, `musl`, `gnueabi`, `gnueabihf`, `none`.
    pub libc: String,
    /// The Python version.
    pub major: u32,
    /// The Python version.
    pub minor: u32,
    /// The Python version.
    pub patch: u32,
    /// The pre-release, e.g. `a3`; empty for a release.
    pub prerelease: String,
    /// The build's variant: `freethreaded`, `debug`, `freethreaded+debug`.
    pub variant: Option<String>,
    /// The build, e.g. `20261215` for python-build-standalone.
    pub build: String,
    /// Where uv downloads it, before any mirror.
    pub url: String,
    /// Its SHA-256, which uv checks; a few builds have none.
    pub sha256: Option<String>,
}

/// Parse uv's `download-metadata.json`: an object of builds by key.
///
/// Every field of [`PythonBuild`] is required, `null` where it is an
/// option; `url` must be `https://`, and `sha256` 64 lowercase hex
/// characters. Other keys are skipped. The builds come in key order.
///
/// # Errors
/// Returns [`Error::Json`] when the text is not JSON, not an object, or a
/// key read is missing, repeated or of the wrong type, and
/// [`Error::Field`] for a bad URL or hash or an empty name.
pub fn parse_download_metadata(text: &str) -> Result<Vec<PythonBuild>, Error> {
    #[derive(serde::Deserialize)]
    struct BuildIn {
        name: String,
        arch: ArchIn,
        os: String,
        libc: String,
        major: u32,
        minor: u32,
        patch: u32,
        prerelease: String,
        url: String,
        sha256: Option<String>,
        variant: Option<String>,
        build: String,
    }
    #[derive(serde::Deserialize)]
    struct ArchIn {
        family: String,
        variant: Option<String>,
    }
    if !text.trim_start().starts_with('{') {
        return Err(Error::Json("expected a JSON object".to_string()));
    }
    let builds: BTreeMap<String, BuildIn> = serde_json::from_str::<UniqueMap<BuildIn>>(text)
        .map_err(|error| Error::Json(error.to_string()))?
        .0;
    builds
        .into_iter()
        .map(|(key, build)| {
            if !build.url.starts_with("https://") {
                return Err(Error::Field {
                    field: format!("{key}.url"),
                    what: "expected an https:// URL",
                });
            }
            let sha256 = build
                .sha256
                .map(|hash| checked(&hash, &format!("{key}.sha256")))
                .transpose()?;
            for (field, value) in [
                ("name", &build.name),
                ("os", &build.os),
                ("arch.family", &build.arch.family),
            ] {
                if value.is_empty() {
                    return Err(Error::Field {
                        field: format!("{key}.{field}"),
                        what: "expected a non-empty string",
                    });
                }
            }
            Ok(PythonBuild {
                name: build.name,
                arch: build.arch.family,
                arch_variant: build.arch.variant,
                os: build.os,
                libc: build.libc,
                major: build.major,
                minor: build.minor,
                patch: build.patch,
                prerelease: build.prerelease,
                variant: build.variant,
                build: build.build,
                url: build.url,
                sha256,
                key,
            })
        })
        .collect()
}

/// A map whose keys are unique: a key given twice is refused.
struct UniqueMap<T>(BTreeMap<String, T>);

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for UniqueMap<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        agm_core::cjson::unique_map(deserializer).map(UniqueMap)
    }
}

/// A SHA-256 that must be 64 lowercase hex characters.
fn checked(hash: &str, field: &str) -> Result<String, Error> {
    Hash::from_hex(hash).map_err(|_| Error::Field {
        field: field.to_string(),
        what: "expected 64 lowercase hex characters",
    })?;
    Ok(hash.to_string())
}

/// Parse a `SHA256SUMS` file: lines of `<64 hex>  <file name>`, two spaces
/// between, each ending with a newline. A name given twice is refused.
///
/// # Errors
/// Returns [`Error::Field`] naming the line for a line of another form, a
/// bad hash, or a name given twice.
pub fn parse_sha256sums(text: &str) -> Result<BTreeMap<String, String>, Error> {
    let mut sums = BTreeMap::new();
    if !text.is_empty() && !text.ends_with('\n') {
        return Err(Error::Field {
            field: "SHA256SUMS".to_string(),
            what: "expected a newline at the end",
        });
    }
    for (number, line) in text.lines().enumerate() {
        let field = format!("SHA256SUMS line {}", number + 1);
        let Some((hash, name)) = line.split_once("  ") else {
            return Err(Error::Field {
                field,
                what: "expected <sha256>  <name>",
            });
        };
        let hash = checked(hash, &field)?;
        if name.is_empty() || name.contains(['/', ' ']) {
            return Err(Error::Field {
                field,
                what: "expected a file name",
            });
        }
        if sums.insert(name.to_string(), hash).is_some() {
            return Err(Error::Field {
                field,
                what: "a name given twice",
            });
        }
    }
    Ok(sums)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list with one build, of this URL and hash.
    fn list(url: &str, sha256: &str) -> String {
        format!(
            concat!(
                "{{\"cpython-3.12.1-linux-x86_64-gnu\":{{\"name\":\"cpython\",\"arch\":{{\"family\":\"x86_64\",\"variant\":null}},",
                "\"os\":\"linux\",\"libc\":\"gnu\",\"major\":3,\"minor\":12,\"patch\":1,\"prerelease\":\"\",",
                "\"url\":\"{url}\",\"sha256\":{sha256},\"variant\":null,\"build\":\"20261215\",\"later\":1.5}}}}"
            ),
            url = url,
            sha256 = sha256,
        )
    }

    #[test]
    fn a_build_is_read_whole() {
        let sha = Hash::of(b"b").to_hex();
        let builds =
            parse_download_metadata(&list("https://github.com/x.tar.gz", &format!("\"{sha}\"")))
                .unwrap();
        assert_eq!(builds[0].key, "cpython-3.12.1-linux-x86_64-gnu");
        assert_eq!(
            (builds[0].major, builds[0].minor, builds[0].patch),
            (3, 12, 1)
        );
        assert_eq!(builds[0].sha256.as_deref(), Some(sha.as_str()));
        let none = parse_download_metadata(&list("https://github.com/x.tar.gz", "null")).unwrap();
        assert_eq!(none[0].sha256, None);
    }

    #[test]
    fn bad_builds_are_refused() {
        assert!(matches!(
            parse_download_metadata(&list("http://github.com/x.tar.gz", "null")),
            Err(Error::Field { what, .. }) if what == "expected an https:// URL"
        ));
        assert!(matches!(
            parse_download_metadata(&list("https://github.com/x.tar.gz", "\"ABC\"")),
            Err(Error::Field { what, .. }) if what == "expected 64 lowercase hex characters"
        ));
        let without =
            list("https://github.com/x.tar.gz", "null").replace(",\"build\":\"20261215\"", "");
        assert!(
            matches!(parse_download_metadata(&without), Err(Error::Json(e)) if e.contains("build"))
        );
        let one = list("https://github.com/x.tar.gz", "null");
        let twice = format!("{},{}", &one[..one.len() - 1], &one[1..]);
        assert!(matches!(
            parse_download_metadata(&twice),
            Err(Error::Json(_))
        ));
        assert!(matches!(parse_download_metadata("[]"), Err(Error::Json(_))));
    }

    #[test]
    fn sums_are_two_spaces_apart_one_per_line() {
        let sha = Hash::of(b"s").to_hex();
        let sums = parse_sha256sums(&format!("{sha}  a.tar.gz\n{sha}  b+1.tar.zst\n")).unwrap();
        assert_eq!(sums["b+1.tar.zst"], sha);
        for bad in [
            format!("{sha} a.tar.gz\n"),
            format!("{sha}  a.tar.gz"),
            format!("{sha}  dir/a.tar.gz\n"),
            format!("{sha}  a\n{sha}  a\n"),
            "abc  a\n".to_string(),
        ] {
            assert!(
                matches!(parse_sha256sums(&bad), Err(Error::Field { .. })),
                "{bad:?}"
            );
        }
    }
}
