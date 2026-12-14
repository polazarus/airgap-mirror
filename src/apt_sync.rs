//! `agm sync` for an `apt` repository (B4; `docs/apt.md` §4; DESIGN §7.3).
//!
//! For every suite of every archive, in configuration order:
//!
//! 1. `dists/<suite>/InRelease`, verified against the repository's keyring
//!    (`agm_sign::upstream`, `sqv`'s policy), then parsed;
//! 2. `Release` and `Release.gpg`, served beside it: `Release` must be the
//!    text `InRelease` signs, and `Release.gpg` must verify over it. An
//!    archive that has neither is fine; one that has them must agree;
//! 3. every index [`agm_src_apt::select_indexes`] chooses for the
//!    configured components, architectures and kinds: one variant each,
//!    the next listed one when upstream answers `404`, checked against the
//!    size and SHA-256 `Release` gives.
//!
//! The selection is written to the online directory (`selection/<id>.json`)
//! for `agm plan` (B7) only when every suite synced: a failed suite leaves
//! the previous selection as it was. The `pool/` files are B5's and B6's.
//! Nothing here reads a clock.

use std::fmt::Write as _;
use std::path::PathBuf;

use agm_core::cjson;
use agm_src_apt::{IndexChoice, parse_release, select_indexes};
use agm_src_http::{FetchIndex, Fetcher};

use crate::online::{AptRepository, Online};
use crate::online_cmds::sync_url_status;

/// The format tag of an apt selection document.
pub(crate) const SELECTION_FORMAT: &str = "apt-selection/1";

/// What one sync of an apt repository did.
#[derive(Debug, Default)]
pub(crate) struct Report {
    /// Suites synced.
    pub suites: u64,
    /// Indexes carried.
    pub indexes: u64,
    /// Files whose body was fetched.
    pub fetched: u64,
    /// Files the server said were unchanged.
    pub unchanged: u64,
    /// Listed variants upstream does not serve (`404`), passed over.
    pub missing_variants: u64,
    /// One message per suite or index that failed.
    pub failed: Vec<String>,
}

impl Report {
    /// The summary line.
    #[must_use]
    pub(crate) fn summary(&self) -> String {
        let mut text = format!(
            "{} suites, {} indexes; {} fetched, {} unchanged",
            self.suites, self.indexes, self.fetched, self.unchanged
        );
        if self.missing_variants > 0 {
            let _ = write!(
                text,
                ", {} listed variants not served upstream",
                self.missing_variants
            );
        }
        text
    }
}

/// One file of a suite, as the selection records it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct File {
    /// The path below `dists/<suite>/`.
    path: String,
    /// Its SHA-256, lowercase hex.
    sha256: String,
    /// Its size in bytes.
    size: u64,
}

/// One synced suite.
#[derive(Debug)]
struct Suite {
    archive: String,
    name: String,
    files: Vec<File>,
}

/// Sync `repository` (B4).
///
/// # Errors
/// The message for stderr when the keyring, the fetch index or the store
/// cannot be read or written. A suite or index that fails is in the report.
pub(crate) fn sync(
    online: &Online,
    repository: &AptRepository,
    fetcher: &mut impl Fetcher,
) -> Result<Report, String> {
    let mut report = Report::default();
    let keyring_path = if repository.keyring.is_absolute() {
        repository.keyring.clone()
    } else {
        online.dir.join(&repository.keyring)
    };
    let keyring = read_bounded(&keyring_path, agm_sign::upstream::MAX_KEYRING)?;
    let mut index = online.fetch_index(&repository.id)?;
    let mut suites = Vec::new();
    for archive in &repository.archives {
        for suite in &archive.suites {
            match sync_suite(
                online,
                repository,
                &keyring,
                &archive.url,
                suite,
                fetcher,
                &mut index,
                &mut report,
            ) {
                Ok(files) => {
                    report.suites += 1;
                    suites.push(Suite {
                        archive: archive.url.clone(),
                        name: suite.clone(),
                        files,
                    });
                }
                Err(error) => report
                    .failed
                    .push(format!("{} {suite}: {error}", archive.url)),
            }
        }
    }
    online.save_fetch_index(&repository.id, &index)?;
    if report.failed.is_empty() {
        save_selection(online, &repository.id, &suites)?;
    }
    Ok(report)
}

/// Sync one suite; its files, or why it failed.
#[allow(
    clippy::too_many_arguments,
    reason = "the sync's state, passed as it is"
)]
fn sync_suite(
    online: &Online,
    repository: &AptRepository,
    keyring: &[u8],
    archive: &str,
    suite: &str,
    fetcher: &mut impl Fetcher,
    index: &mut FetchIndex,
    report: &mut Report,
) -> Result<Vec<File>, String> {
    let dists = format!("{archive}/dists/{suite}");
    let mut files = Vec::new();

    let in_release = fetch(
        online,
        fetcher,
        index,
        &format!("{dists}/InRelease"),
        report,
    )?
    .ok_or_else(|| "InRelease is not served".to_string())?;
    let signed = blob(online, &in_release.0)?;
    let (text, _signers) = agm_sign::upstream::verify_cleartext(&signed, keyring)
        .map_err(|error| format!("InRelease: {error}"))?;
    let release = parse_release(&text).map_err(|error| format!("InRelease: {error}"))?;
    files.push(file("InRelease", &in_release));

    // `Release` and `Release.gpg`, for clients that ask for them: the same
    // publication as `InRelease`, or the sync is retried.
    if let Some(plain) = fetch(online, fetcher, index, &format!("{dists}/Release"), report)? {
        if blob(online, &plain.0)? != text.as_bytes() {
            return Err(
                "Release is not the text InRelease signs: the archive changed during the sync; \
                 sync again"
                    .to_string(),
            );
        }
        files.push(file("Release", &plain));
        if let Some(signature) = fetch(
            online,
            fetcher,
            index,
            &format!("{dists}/Release.gpg"),
            report,
        )? {
            agm_sign::upstream::verify_detached_upstream(
                &blob(online, &signature.0)?,
                text.as_bytes(),
                keyring,
            )
            .map_err(|error| format!("Release.gpg: {error}"))?;
            files.push(file("Release.gpg", &signature));
        }
    }

    for choice in select_indexes(
        &release,
        &repository.components,
        &repository.arch,
        repository.indexes,
    ) {
        match fetch_index_file(online, fetcher, index, &dists, &choice, report) {
            Ok(carried) => {
                report.indexes += 1;
                files.push(carried);
            }
            Err(error) => report
                .failed
                .push(format!("{dists}/{}: {error}", choice.base)),
        }
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

/// The first variant of `choice` upstream serves, checked against `Release`.
fn fetch_index_file(
    online: &Online,
    fetcher: &mut impl Fetcher,
    index: &mut FetchIndex,
    dists: &str,
    choice: &IndexChoice,
    report: &mut Report,
) -> Result<File, String> {
    for variant in &choice.variants {
        let url = format!("{dists}/{}", variant.path);
        let Some((hash, size)) = fetch(online, fetcher, index, &url, report)? else {
            report.missing_variants += 1;
            continue;
        };
        if hash.to_hex() != variant.sha256 || size != variant.size {
            return Err(format!(
                "{}: not the file Release lists (size {size}, listed {})",
                variant.path, variant.size
            ));
        }
        return Ok(File {
            path: variant.path.clone(),
            sha256: variant.sha256.clone(),
            size: variant.size,
        });
    }
    Err("no variant Release lists is served".to_string())
}

/// Fetch `url` into the store: its hash and size, or `None` on a `404`.
fn fetch(
    online: &Online,
    fetcher: &mut impl Fetcher,
    index: &mut FetchIndex,
    url: &str,
    report: &mut Report,
) -> Result<Option<(agm_core::store::Hash, u64)>, String> {
    let previous = index.get(url).cloned();
    match sync_url_status(online, fetcher, previous.as_ref(), url) {
        Ok(Some(entry)) => {
            report.fetched += 1;
            let found = (entry.sha256, entry.size);
            index.insert(entry);
            Ok(Some(found))
        }
        Ok(None) => {
            report.unchanged += 1;
            let entry = previous.ok_or_else(|| format!("{url}: unchanged, but never fetched"))?;
            Ok(Some((entry.sha256, entry.size)))
        }
        Err((Some(404), _)) => Ok(None),
        Err((_, error)) => Err(format!("{url}: {error}")),
    }
}

/// A fetched file as the selection records it.
fn file(path: &str, fetched: &(agm_core::store::Hash, u64)) -> File {
    File {
        path: path.to_string(),
        sha256: fetched.0.to_hex(),
        size: fetched.1,
    }
}

/// The bytes of a stored blob.
fn blob(online: &Online, hash: &agm_core::store::Hash) -> Result<Vec<u8>, String> {
    online
        .store
        .get(hash)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("blob {hash} is not in the store"))
}

/// Read a file of at most `limit` bytes.
fn read_bounded(path: &PathBuf, limit: usize) -> Result<Vec<u8>, String> {
    let size = std::fs::metadata(path)
        .map_err(|error| format!("keyring {}: {error}", path.display()))?
        .len();
    if size > limit as u64 {
        return Err(format!(
            "keyring {}: {size} bytes, more than {limit}",
            path.display()
        ));
    }
    std::fs::read(path).map_err(|error| format!("keyring {}: {error}", path.display()))
}

/// Write the selection of `repository` for `agm plan` (B7): every suite,
/// sorted by archive and suite, with its files sorted by path.
fn save_selection(online: &Online, repository: &str, suites: &[Suite]) -> Result<(), String> {
    use serde_json::{Map, Value};
    let mut sorted: Vec<&Suite> = suites.iter().collect();
    sorted.sort_by(|left, right| {
        (left.archive.as_str(), left.name.as_str())
            .cmp(&(right.archive.as_str(), right.name.as_str()))
    });
    let suites: Vec<Value> = sorted
        .into_iter()
        .map(|suite| {
            let mut object = Map::new();
            object.insert("archive".to_string(), Value::String(suite.archive.clone()));
            object.insert("suite".to_string(), Value::String(suite.name.clone()));
            object.insert(
                "files".to_string(),
                Value::Array(
                    suite
                        .files
                        .iter()
                        .map(|file| {
                            let mut object = Map::new();
                            object.insert("path".to_string(), Value::String(file.path.clone()));
                            object.insert("sha256".to_string(), Value::String(file.sha256.clone()));
                            object.insert("size".to_string(), Value::from(file.size));
                            Value::Object(object)
                        })
                        .collect(),
                ),
            );
            Value::Object(object)
        })
        .collect();
    let mut object = Map::new();
    object.insert(
        "agm".to_string(),
        Value::String(SELECTION_FORMAT.to_string()),
    );
    object.insert(
        "repository".to_string(),
        Value::String(repository.to_string()),
    );
    object.insert("suites".to_string(), Value::Array(suites));
    let text = cjson::to_cjson(&Value::Object(object)).map_err(|error| error.to_string())?;
    let path = online.selection_path(repository);
    crate::write_atomic(&path, text.as_bytes())
        .map_err(|error| format!("writing {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{self, Read};
    use std::path::Path;

    use agm_core::store::Hash;
    use agm_src_http::{FetchError, FetchSpec, Headers};

    use super::*;

    /// A server answering from a map of URLs, `404` for the rest, that
    /// keeps the URLs asked.
    #[derive(Default)]
    struct Archive {
        files: BTreeMap<String, Vec<u8>>,
        asked: Vec<String>,
    }

    impl Fetcher for Archive {
        fn get<'a>(
            &'a mut self,
            spec: &FetchSpec,
        ) -> Result<(Headers, Box<dyn Read + 'a>), FetchError> {
            self.asked.push(spec.url.clone());
            let body = self.files.get(&spec.url).cloned();
            let headers = Headers {
                etag: None,
                last_modified: None,
                content_length: body.as_ref().map(|body| body.len() as u64),
                range_start: None,
                status: if body.is_some() { 200 } else { 404 },
            };
            Ok((headers, Box::new(io::Cursor::new(body.unwrap_or_default()))))
        }
    }

    const BASE: &str = "https://archive.example.org/debian";

    /// An online directory with one apt repository of `main` for amd64.
    fn open(tag: &str, extra: &str) -> (agm_testutil::TestDir, Online) {
        let dir = agm_testutil::TestDir::new(&format!("apt-sync-{tag}"));
        fs::write(
            dir.join(crate::online::CONFIG_FILE),
            format!(
                "[repository.deb]\nkind = \"apt\"\nmode = \"full\"\n\
                 archives = [{{ url = \"{BASE}/\", suites = [\"stable\"] }}]\n\
                 components = [\"main\"]\narch = [\"amd64\"]\nkeyring = \"keyring.asc\"\n{extra}"
            ),
        )
        .unwrap();
        let online = Online::open(&dir).unwrap();
        (dir, online)
    }

    /// A synthetic suite signed by a new key, written as the archive
    /// serves it: `(path below dists/stable/, body, served)`.
    fn suite(dir: &Path, files: &[(&str, &[u8], bool)]) -> Archive {
        let key = agm_sign::SigningKey::generate("Test archive <test@example.org>").unwrap();
        fs::write(dir.join("keyring.asc"), key.certificate_armored().unwrap()).unwrap();
        let mut text = String::from(
            "Origin: Test\nSuite: stable\nCodename: test\nDate: Mon, 14 Dec 2026 00:00:00 UTC\n\
             Architectures: amd64 arm64 all\nComponents: main contrib\nSHA256:\n",
        );
        for (path, body, _) in files {
            let _ = writeln!(text, " {} {} {path}", Hash::of(body).to_hex(), body.len());
        }
        let mut archive = Archive::default();
        let dists = format!("{BASE}/dists/stable");
        archive.files.insert(
            format!("{dists}/InRelease"),
            key.sign_cleartext(&text).unwrap().into_bytes(),
        );
        archive
            .files
            .insert(format!("{dists}/Release"), text.clone().into_bytes());
        archive.files.insert(
            format!("{dists}/Release.gpg"),
            key.sign_detached(text.as_bytes()).unwrap(),
        );
        for (path, body, served) in files {
            if *served {
                archive
                    .files
                    .insert(format!("{dists}/{path}"), body.to_vec());
            }
        }
        archive
    }

    /// Every kind of path the selection meets.
    const FILES: &[(&str, &[u8], bool)] = &[
        ("main/binary-amd64/Packages.xz", b"packages xz", true),
        ("main/binary-amd64/Packages.gz", b"packages gz", true),
        ("main/binary-amd64/Packages", b"packages", false),
        ("main/binary-all/Packages.xz", b"all xz", true),
        ("main/binary-arm64/Packages.xz", b"arm64", true),
        ("main/binary-amd64/Packages.diff/Index", b"pdiff", true),
        ("contrib/binary-amd64/Packages.xz", b"contrib", true),
        ("main/i18n/Translation-en.xz", b"en xz", false),
        ("main/i18n/Translation-en.gz", b"en gz", true),
        ("main/i18n/Translation-de.bz2", b"de bz2", true),
        ("main/dep11/Components-amd64.yml.gz", b"dep11", true),
        ("main/cnf/Commands-amd64", b"cnf", true),
        ("main/Contents-amd64.gz", b"contents", true),
        ("main/source/Sources.xz", b"sources", true),
    ];

    fn asked(archive: &Archive) -> Vec<&str> {
        archive
            .asked
            .iter()
            .map(|url| url.trim_start_matches(&format!("{BASE}/dists/stable/")))
            .collect()
    }

    #[test]
    fn a_sync_fetches_exactly_the_indexes_of_the_study() {
        let (dir, online) = open("exact", "");
        let mut archive = suite(&dir, FILES);
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync(&online, &repository, &mut archive).unwrap();
        assert_eq!(report.failed, Vec::<String>::new());
        assert_eq!(
            asked(&archive),
            [
                "InRelease",
                "Release",
                "Release.gpg",
                "main/binary-all/Packages.xz",
                "main/binary-amd64/Packages.xz",
                "main/cnf/Commands-amd64",
                "main/dep11/Components-amd64.yml.gz",
                "main/i18n/Translation-de.bz2",
                "main/i18n/Translation-en.xz",
                "main/i18n/Translation-en.gz",
            ]
        );
        assert_eq!(
            (report.suites, report.indexes, report.missing_variants),
            (1, 6, 1)
        );
        let selection = fs::read_to_string(online.selection_path("deb")).unwrap();
        assert!(
            selection.starts_with("{\"agm\":\"apt-selection/1\""),
            "{selection}"
        );
        assert!(
            selection.contains("\"main/i18n/Translation-en.gz\""),
            "{selection}"
        );
        assert!(!selection.contains("Translation-en.xz"), "{selection}");

        // A second sync asks again, and changes nothing.
        let again = sync(&online, &repository, &mut archive).unwrap();
        assert_eq!(again.failed, Vec::<String>::new());
        assert_eq!(
            fs::read_to_string(online.selection_path("deb")).unwrap(),
            selection
        );
    }

    #[test]
    fn optional_kinds_are_fetched_when_named() {
        let (dir, online) = open("optional", "indexes = [\"contents\", \"sources\"]\n");
        let mut archive = suite(&dir, FILES);
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync(&online, &repository, &mut archive).unwrap();
        assert_eq!(report.failed, Vec::<String>::new());
        let asked = asked(&archive);
        assert!(asked.contains(&"main/Contents-amd64.gz"), "{asked:?}");
        assert!(asked.contains(&"main/source/Sources.xz"), "{asked:?}");
        assert_eq!(report.indexes, 8);
    }

    #[test]
    fn a_wrong_index_a_forged_inrelease_or_a_newer_release_fail() {
        // An index that is not the listed one.
        let (dir, online) = open("wrong", "");
        let mut archive = suite(&dir, FILES);
        archive.files.insert(
            format!("{BASE}/dists/stable/main/cnf/Commands-amd64"),
            b"cnf, changed".to_vec(),
        );
        let repository = online.config.repositories["deb"].apt().unwrap().clone();
        let report = sync(&online, &repository, &mut archive).unwrap();
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert!(report.failed[0].contains("not the file Release lists"));
        assert!(!online.selection_path("deb").exists());

        // An InRelease signed by another key.
        let (dir, online) = open("forged", "");
        let mut archive = suite(&dir, FILES);
        let forger = agm_sign::SigningKey::generate("Forger <f@example.org>").unwrap();
        let url = format!("{BASE}/dists/stable/InRelease");
        let text =
            String::from_utf8(archive.files[&format!("{BASE}/dists/stable/Release")].clone())
                .unwrap();
        archive
            .files
            .insert(url, forger.sign_cleartext(&text).unwrap().into_bytes());
        let report = sync(&online, &repository, &mut archive).unwrap();
        assert!(
            report.failed[0].contains("InRelease"),
            "{:?}",
            report.failed
        );
        assert!(!online.selection_path("deb").exists());

        // A Release from another publication than InRelease.
        let (dir, online) = open("raced", "");
        let mut archive = suite(&dir, FILES);
        archive.files.insert(
            format!("{BASE}/dists/stable/Release"),
            b"Origin: Test\nSuite: stable\n".to_vec(),
        );
        let report = sync(&online, &repository, &mut archive).unwrap();
        assert!(
            report.failed[0].contains("sync again"),
            "{:?}",
            report.failed
        );
    }

    /// The real suites of `AGM_APT_FIXTURES` (B3), served under their
    /// archives' names, with every kind: every index selected is fetched
    /// and matches `InRelease`, against the real keyrings.
    #[test]
    fn the_real_suites_sync() {
        let Some(cache) = std::env::var_os("AGM_APT_FIXTURES") else {
            eprintln!("skipped: AGM_APT_FIXTURES names no cache");
            return;
        };
        let cache = PathBuf::from(cache);
        let keyrings =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/agm-sign/tests/fixtures/upstream");
        for (name, archives, keyring) in [
            (
                "debian",
                vec![
                    ("https://deb.debian.org/debian", "debian", "trixie"),
                    (
                        "https://deb.debian.org/debian-security",
                        "debian-security",
                        "trixie-security",
                    ),
                ],
                "debian-archive-keyring.pgp",
            ),
            (
                "ubuntu",
                vec![
                    ("https://archive.ubuntu.com/ubuntu", "ubuntu", "resolute"),
                    (
                        "https://security.ubuntu.com/ubuntu",
                        "ubuntu",
                        "resolute-security",
                    ),
                ],
                "ubuntu-archive-keyring.gpg",
            ),
        ] {
            let dir = agm_testutil::TestDir::new(&format!("apt-sync-real-{name}"));
            let mut config =
                String::from("[repository.real]\nkind = \"apt\"\nmode = \"full\"\narchives = [\n");
            let mut archive = Archive::default();
            for (url, local, suite) in &archives {
                let _ = writeln!(config, "  {{ url = \"{url}\", suites = [\"{suite}\"] }},");
                let root = cache.join(local).join("dists").join(suite);
                for path in walk(&root) {
                    let relative = path
                        .strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    archive.files.insert(
                        format!("{url}/dists/{suite}/{relative}"),
                        fs::read(&path).unwrap(),
                    );
                }
            }
            let _ = write!(
                config,
                "]\ncomponents = [\"main\"]\narch = [\"amd64\"]\n\
                 indexes = [\"sources\", \"contents\", \"icons\", \"installer\"]\n\
                 keyring = \"{}\"\n",
                keyrings.join(keyring).display()
            );
            fs::write(dir.join(crate::online::CONFIG_FILE), config).unwrap();
            let online = Online::open(&dir).unwrap();
            let repository = online.config.repositories["real"].apt().unwrap().clone();
            let report = sync(&online, &repository, &mut archive).unwrap();
            assert_eq!(report.failed, Vec::<String>::new(), "{name}");
            assert_eq!(report.suites, 2, "{name}");
            eprintln!("{name}: {}", report.summary());
        }
    }

    /// Every file below `dir`.
    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        files
    }
}
