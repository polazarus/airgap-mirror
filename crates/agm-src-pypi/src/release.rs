//! A version's JSON API page, `/pypi/<project>/<version>/json`, which
//! Poetry reads (decision 60, `docs/refs/pypi.md` §3).

use crate::{Error, checked_sha256, non_empty, read_json};

/// One file of a version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseFile {
    /// The file's name.
    pub filename: String,
    /// Its URL.
    pub url: String,
    /// Its SHA-256.
    pub sha256: String,
}

/// What a version's JSON API page says of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleasePage {
    /// `info.name`, as the project spells it.
    pub name: String,
    /// `info.version`.
    pub version: String,
    /// `info.requires_dist`: none when `null`.
    pub requires_dist: Vec<String>,
    /// `info.requires_python`.
    pub requires_python: Option<String>,
    /// `urls`: the version's files.
    pub files: Vec<ReleaseFile>,
}

/// Parse a version's JSON API page.
///
/// `info.name`, `info.version` and `urls` are required, and each file's
/// `filename`, `url` and `digests.sha256`. Every other key is skipped.
///
/// # Errors
/// Returns [`Error::Json`] when the text is not JSON, not an object, or a
/// key read is missing, repeated or of the wrong type, and
/// [`Error::Field`] for an empty value or a bad hash.
pub fn parse_release_json(text: &str) -> Result<ReleasePage, Error> {
    #[derive(serde::Deserialize)]
    struct Page {
        info: Info,
        urls: Vec<File>,
    }
    #[derive(serde::Deserialize)]
    struct Info {
        name: String,
        version: String,
        #[serde(default)]
        requires_dist: Option<Vec<String>>,
        #[serde(default)]
        requires_python: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct File {
        filename: String,
        url: String,
        digests: Digests,
    }
    #[derive(serde::Deserialize)]
    struct Digests {
        sha256: String,
    }
    let page: Page = read_json(text)?;
    let files = page
        .urls
        .into_iter()
        .enumerate()
        .map(|(position, file)| {
            let parent = format!("urls[{position}]");
            Ok(ReleaseFile {
                filename: non_empty(&file.filename, &format!("{parent}.filename"))?,
                url: non_empty(&file.url, &format!("{parent}.url"))?,
                sha256: checked_sha256(&file.digests.sha256, &format!("{parent}.digests.sha256"))?,
            })
        })
        .collect::<Result<_, Error>>()?;
    Ok(ReleasePage {
        name: non_empty(&page.info.name, "info.name")?,
        version: non_empty(&page.info.version, "info.version")?,
        requires_dist: page.info.requires_dist.unwrap_or_default(),
        // An empty requirement is none.
        requires_python: page.info.requires_python.filter(|text| !text.is_empty()),
        files,
    })
}

#[cfg(test)]
mod tests {
    use agm_core::store::Hash;

    use super::*;

    #[test]
    fn a_page_gives_its_version_requirements_and_files() {
        let sha = Hash::of(b"w").to_hex();
        let text = format!(
            "{{\"info\":{{\"name\":\"Demo\",\"version\":\"1.0\",\"requires_dist\":[\"a>=1\"],\"requires_python\":\"\",\"x\":1.5}},\"last_serial\":3,\"urls\":[{{\"filename\":\"demo-1.0.tar.gz\",\"url\":\"https://f.example/demo-1.0.tar.gz\",\"digests\":{{\"md5\":\"x\",\"sha256\":\"{sha}\"}}}}]}}"
        );
        let page = parse_release_json(&text).unwrap();
        assert_eq!((page.name.as_str(), page.version.as_str()), ("Demo", "1.0"));
        assert_eq!(page.requires_dist, ["a>=1"]);
        assert_eq!(page.requires_python, None);
        assert_eq!(page.files[0].sha256, sha);
        let null = text.replace("[\"a>=1\"]", "null");
        assert_eq!(
            parse_release_json(&null).unwrap().requires_dist,
            Vec::<String>::new()
        );
        let bad = text.replace(&sha, "abc");
        assert!(matches!(parse_release_json(&bad), Err(Error::Field { .. })));
        let missing = text.replace(",\"version\":\"1.0\"", "");
        assert!(
            matches!(parse_release_json(&missing), Err(Error::Json(e)) if e.contains("version"))
        );
    }
}
