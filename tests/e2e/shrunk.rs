//! The shrunk suite (B9, DESIGN §11.3 phase 2b): a full apt repository at
//! the real package and index count, small enough for a test machine.
//!
//! [`shrink`] takes one suite's complete real metadata, as `fetch.sh`
//! caches it (B3), and makes the repository a full view syncs:
//!
//! - every `pool/` file a `Packages` index names is a minimal valid
//!   `.deb` ([`minimal_deb`]) with the same package name, version and
//!   architecture, about 600 bytes;
//! - each `Packages` is rewritten with those files' `Size` and `SHA256`,
//!   in its own compression; `MD5sum` and `SHA1` are dropped, since they
//!   would no longer match and apt checks every hash it is given;
//! - the other indexes are kept byte for byte: none of them holds a
//!   `Packages` hash (translations are keyed by `Description-md5`, which
//!   is unchanged, and `by-hash` names follow `Release`);
//! - `Release` keeps its fields and lists every file of the shrunk suite
//!   in a `SHA256` section; the caller signs it, so a test can use the key
//!   its client accepts.
//!
//! `Sources` is kept as it is, and no source file is made, unless the
//! caller asks for them ([`shrink_with`], B29): then each source file is a
//! line naming its path, and each `Sources` is rewritten with their
//! `Checksums-Sha256`, its `Files` and other checksums dropped.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

use agm_core::store::Hash;

/// One shrunk suite, relative to its archive's base URL.
pub(crate) struct Shrunk {
    /// Every file: `dists/<suite>/…` and `pool/…`.
    pub(crate) files: BTreeMap<String, Vec<u8>>,
    /// `Packages` stanzas rewritten, over every index.
    pub(crate) stanzas: usize,
    /// Distinct `.deb` files made.
    pub(crate) debs: usize,
    /// Distinct source files made ([`shrink_with`]).
    pub(crate) source_files: usize,
    /// The files `Release` lists.
    pub(crate) listed: usize,
}

/// The signed forms of a `Release` text: `InRelease` and `Release.gpg`.
pub(crate) type Signer<'a> = &'a dyn Fn(&str) -> Result<(String, Vec<u8>), String>;

/// Shrink the suite `suite` whose cached metadata is in `dir` (`<cache>/
/// <archive>/dists/<suite>`), signing its `Release` with `sign`.
///
/// # Errors
/// Returns the message when a file cannot be read, an index does not
/// parse, or `sign` fails.
pub(crate) fn shrink(dir: &Path, suite: &str, sign: Signer<'_>) -> Result<Shrunk, String> {
    shrink_with(dir, suite, sign, false)
}

/// [`shrink`], and with `sources`, every source file `Sources` names too,
/// `Sources` rewritten to match (B29).
///
/// # Errors
/// As [`shrink`].
pub(crate) fn shrink_with(
    dir: &Path,
    suite: &str,
    sign: Signer<'_>,
    sources: bool,
) -> Result<Shrunk, String> {
    let inrelease = std::fs::read_to_string(dir.join("InRelease"))
        .map_err(|error| format!("{}: {error}", dir.display()))?;
    let release = agm_src_apt::cleartext_body(&inrelease)
        .ok_or_else(|| format!("{}: InRelease is not cleartext-signed", dir.display()))?;
    let mut shrunk = Shrunk {
        files: BTreeMap::new(),
        stanzas: 0,
        debs: 0,
        source_files: 0,
        listed: 0,
    };
    let upstream = agm_src_apt::parse_release(&release)
        .map_err(|error| format!("{}: {error}", dir.display()))?;
    let upstream: BTreeMap<&str, (u64, &str)> = upstream
        .indexes
        .iter()
        .map(|index| (index.path.as_str(), (index.size, index.sha256.as_str())))
        .collect();
    let mut indexes = BTreeMap::new();
    // apt looks a target up by its uncompressed name and checks the
    // decompressed file against it, so `Release` lists the uncompressed
    // form of each compressed index too, as upstream does, though it is
    // not served.
    let mut uncompressed = BTreeMap::new();
    for path in files_below(dir)? {
        let relative = path
            .strip_prefix(dir)
            .map_err(|error| error.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        if matches!(relative.as_str(), "InRelease" | "Release" | "Release.gpg") {
            continue;
        }
        let bytes = std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        let rewrite = is_packages(&relative) || (sources && is_sources(&relative));
        let bytes = if rewrite {
            let text = agm_src_apt::decompress(&relative, &bytes, agm_src_apt::MAX_INDEX)
                .map_err(|error| format!("{relative}: {error}"))?;
            let text = String::from_utf8(text).map_err(|error| format!("{relative}: {error}"))?;
            let rewritten = if is_packages(&relative) {
                rewrite_packages(&text, &mut shrunk)?
            } else {
                rewrite_sources(&text, &mut shrunk)?
            };
            if let Some(base) = uncompressed_name(&relative) {
                uncompressed.insert(
                    base.to_string(),
                    (
                        rewritten.len() as u64,
                        Hash::of(rewritten.as_bytes()).to_hex(),
                    ),
                );
            }
            compress(&relative, rewritten.as_bytes())?
        } else {
            if let Some(base) = uncompressed_name(&relative)
                && let Some(&(size, sha256)) = upstream.get(base)
            {
                uncompressed.insert(base.to_string(), (size, sha256.to_string()));
            }
            bytes
        };
        indexes.insert(relative, bytes);
    }
    shrunk.debs = shrunk
        .files
        .keys()
        .filter(|path| path.starts_with("pool/"))
        .count()
        - shrunk.source_files;
    let mut text = release_header(&release);
    text.push_str("SHA256:\n");
    let mut listing: BTreeMap<&str, (u64, String)> = uncompressed
        .iter()
        .map(|(path, (size, sha256))| (path.as_str(), (*size, sha256.clone())))
        .collect();
    for (path, bytes) in &indexes {
        listing.insert(path, (bytes.len() as u64, Hash::of(bytes).to_hex()));
    }
    for (path, (size, sha256)) in &listing {
        let _ = writeln!(text, " {sha256} {size} {path}");
    }
    shrunk.listed = indexes.len();
    let (signed, detached) = sign(&text)?;
    let dists = format!("dists/{suite}");
    for (path, bytes) in indexes {
        shrunk.files.insert(format!("{dists}/{path}"), bytes);
    }
    shrunk
        .files
        .insert(format!("{dists}/InRelease"), signed.into_bytes());
    shrunk
        .files
        .insert(format!("{dists}/Release"), text.into_bytes());
    shrunk
        .files
        .insert(format!("{dists}/Release.gpg"), detached);
    Ok(shrunk)
}

/// The name of `path` without its compression suffix, if it has one.
fn uncompressed_name(path: &str) -> Option<&str> {
    [".xz", ".gz", ".bz2"]
        .iter()
        .find_map(|suffix| path.strip_suffix(suffix))
}

/// Whether the suite path `path` is a `Packages` index, in any
/// compression.
fn is_packages(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(name, "Packages" | "Packages.xz" | "Packages.gz")
        && path
            .rsplit('/')
            .nth(1)
            .is_some_and(|dir| dir.starts_with("binary-"))
}

/// `Release`'s fields, without its hash sections.
fn release_header(release: &str) -> String {
    let mut header = String::new();
    let mut in_hashes = false;
    for line in release.lines() {
        if !line.starts_with(' ') {
            in_hashes = matches!(line, "MD5Sum:" | "SHA1:" | "SHA256:" | "SHA512:");
        }
        if !in_hashes {
            header.push_str(line);
            header.push('\n');
        }
    }
    header
}

/// Whether the suite path `path` is a `Sources` index, in any
/// compression.
fn is_sources(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == "Sources" || name.starts_with("Sources.")
}

/// `text`, a `Sources` index, with each stanza's files replaced by one
/// line naming their path, added to `shrunk`: its `Checksums-Sha256`
/// rewritten, `Files` and the other checksum fields dropped.
fn rewrite_sources(text: &str, shrunk: &mut Shrunk) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    for stanza in text
        .split("\n\n")
        .filter(|stanza| !stanza.trim().is_empty())
    {
        let directory = stanza
            .lines()
            .find_map(|line| line.strip_prefix("Directory: "))
            .map(str::trim)
            .ok_or_else(|| format!("a Sources stanza lacks Directory: {stanza:.80}"))?;
        let mut names = Vec::new();
        let mut kept = false;
        let mut in_sha256 = false;
        for line in stanza.lines() {
            if line.starts_with(' ') {
                if in_sha256 && let Some(name) = line.split_whitespace().nth(2) {
                    names.push(name.to_string());
                }
            } else {
                let name = line.split_once(':').map(|(name, _)| name);
                in_sha256 = name == Some("Checksums-Sha256");
                kept = !matches!(
                    name,
                    Some("Files" | "Checksums-Sha1" | "Checksums-Sha256" | "Checksums-Sha512")
                );
            }
            if kept {
                out.push_str(line);
                out.push('\n');
            }
        }
        out.push_str("Checksums-Sha256:\n");
        for name in names {
            let path = format!("{directory}/{name}");
            let body = format!("{path}\n").into_bytes();
            let _ = writeln!(out, " {} {} {name}", Hash::of(&body).to_hex(), body.len());
            if shrunk.files.insert(path, body).is_none() {
                shrunk.source_files += 1;
            }
        }
        out.push('\n');
    }
    Ok(out)
}

/// `text`, a `Packages` index, with each stanza's `.deb` replaced by a
/// minimal one, added to `shrunk`.
fn rewrite_packages(text: &str, shrunk: &mut Shrunk) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    for stanza in text
        .split("\n\n")
        .filter(|stanza| !stanza.trim().is_empty())
    {
        let field = |name: &str| {
            stanza.lines().find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix(": "))
                    .map(str::trim)
            })
        };
        let (Some(package), Some(version), Some(architecture), Some(filename)) = (
            field("Package"),
            field("Version"),
            field("Architecture"),
            field("Filename"),
        ) else {
            return Err(format!("a Packages stanza lacks a field: {stanza:.80}"));
        };
        let deb = minimal_deb(package, version, architecture)?;
        let mut kept = false;
        for line in stanza.lines() {
            let name = line.split_once(':').map(|(name, _)| name);
            if !line.starts_with(' ') {
                kept = !matches!(name, Some("Size" | "MD5sum" | "SHA1" | "SHA256" | "SHA512"));
            }
            if kept {
                out.push_str(line);
                out.push('\n');
            }
        }
        let _ = write!(
            out,
            "Size: {}\nSHA256: {}\n\n",
            deb.len(),
            Hash::of(&deb).to_hex()
        );
        shrunk
            .files
            .insert(filename.trim_start_matches('/').to_string(), deb);
        shrunk.stanzas += 1;
    }
    Ok(out)
}

/// `bytes` in the compression the name of `path` says.
fn compress(path: &str, bytes: &[u8]) -> Result<Vec<u8>, String> {
    let failed = |error: std::io::Error| format!("compressing {path}: {error}");
    let extension = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str());
    if extension == Some("xz") {
        // A fast preset: the test machine pays for it, not the size.
        let mut writer =
            lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(0))
                .map_err(failed)?;
        writer.write_all(bytes).map_err(failed)?;
        writer.finish().map_err(failed)
    } else if extension == Some("gz") {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).map_err(failed)?;
        encoder.finish().map_err(failed)
    } else {
        Ok(bytes.to_vec())
    }
}

/// A minimal valid `.deb` (deb(5)) for `package` at `version` and
/// `architecture`: the `ar` archive of `debian-binary`, a `control.tar.gz`
/// holding the `control` file, and an empty `data.tar.gz`, every time and
/// owner zero, so the same inputs give the same bytes.
///
/// # Errors
/// Returns the message when the archives cannot be compressed.
pub(crate) fn minimal_deb(
    package: &str,
    version: &str,
    architecture: &str,
) -> Result<Vec<u8>, String> {
    let control = format!(
        "Package: {package}\nVersion: {version}\nArchitecture: {architecture}\n\
         Maintainer: agm shrunk suite <test@example.org>\nInstalled-Size: 0\n\
         Description: stand-in for {package} in a shrunk suite\n"
    );
    let control_tar = gzip(&tar(&[
        ("./", None),
        ("./control", Some(control.as_bytes())),
    ]))?;
    let data_tar = gzip(&tar(&[("./", None)]))?;
    let mut deb = b"!<arch>\n".to_vec();
    for (name, body) in [
        ("debian-binary", b"2.0\n".as_slice()),
        ("control.tar.gz", &control_tar),
        ("data.tar.gz", &data_tar),
    ] {
        deb.extend_from_slice(
            format!(
                "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                0,
                0,
                0,
                100_644,
                body.len()
            )
            .as_bytes(),
        );
        deb.extend_from_slice(body);
        if body.len() % 2 == 1 {
            deb.push(b'\n');
        }
    }
    Ok(deb)
}

thread_local! {
    /// One deflate state for every small gzip member: setting one up costs
    /// more than compressing a `control.tar`.
    static DEFLATE: std::cell::RefCell<flate2::Compress> =
        std::cell::RefCell::new(flate2::Compress::new(flate2::Compression::fast(), false));
}

/// `bytes` as a gzip member (RFC 1952) with no name and time zero, through
/// the thread's reused deflate state.
fn gzip(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    DEFLATE.with(|deflate| {
        let mut deflate = deflate.borrow_mut();
        deflate.reset();
        out.reserve(bytes.len() + 64);
        loop {
            let status = deflate
                .compress_vec(bytes, &mut out, flate2::FlushCompress::Finish)
                .map_err(|error| error.to_string())?;
            if status == flate2::Status::StreamEnd {
                return Ok::<(), String>(());
            }
            out.reserve(out.capacity());
        }
    })?;
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    out.extend_from_slice(&crc.sum().to_le_bytes());
    out.extend_from_slice(
        &u32::try_from(bytes.len())
            .map_err(|error| error.to_string())?
            .to_le_bytes(),
    );
    Ok(out)
}

/// A ustar archive of `entries`: a directory for `None`, else a file.
fn tar(entries: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, body) in entries {
        let mut header = [0_u8; 512];
        let put = |header: &mut [u8; 512], at: usize, value: &[u8]| {
            header[at..at + value.len()].copy_from_slice(value);
        };
        put(&mut header, 0, name.as_bytes());
        let (mode, size, kind) = match body {
            Some(body) => (b"0000644\0", body.len(), b'0'),
            None => (b"0000755\0", 0, b'5'),
        };
        put(&mut header, 100, mode);
        put(&mut header, 108, b"0000000\0");
        put(&mut header, 116, b"0000000\0");
        put(&mut header, 124, format!("{size:011o}\0").as_bytes());
        put(&mut header, 136, b"00000000000\0");
        put(&mut header, 148, b"        ");
        header[156] = kind;
        put(&mut header, 257, b"ustar\0");
        put(&mut header, 263, b"00");
        put(&mut header, 265, b"root");
        put(&mut header, 297, b"root");
        let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
        put(&mut header, 148, format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&header);
        if let Some(body) = body {
            out.extend_from_slice(body);
            out.resize(out.len().div_ceil(512) * 512, 0);
        }
    }
    out.resize(out.len() + 1024, 0);
    out
}

/// Every file below `dir`, sorted.
fn files_below(dir: &Path) -> Result<Vec<std::path::PathBuf>, String> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in
            std::fs::read_dir(&dir).map_err(|error| format!("{}: {error}", dir.display()))?
        {
            let path = entry.map_err(|error| error.to_string())?.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `shrink` on a small cached suite: `Packages` rewritten with the
    /// minimal `.deb` files' size and hash, `MD5sum` dropped, the other
    /// fields and indexes kept, `Release` listing every file, signed by the
    /// signer given.
    /// B29: with sources, each file `Sources` names is made and the index
    /// rewritten to match; `Build-Depends` and the other fields stay.
    #[test]
    fn sources_shrink_on_request() {
        let text = "Package: curl\nBinary: curl\nVersion: 8.14.1-2\n\
            Build-Depends: debhelper-compat (= 13),\n libssl-dev <!nocheck>\n\
            Files:\n 00 3263 curl_8.14.1-2.dsc\n 01 9 curl_8.14.1.orig.tar.gz\n\
            Checksums-Sha256:\n aa 3263 curl_8.14.1-2.dsc\n bb 9 curl_8.14.1.orig.tar.gz\n\
            Directory: pool/main/c/curl\n\n";
        let mut shrunk = Shrunk {
            files: BTreeMap::new(),
            stanzas: 0,
            debs: 0,
            source_files: 0,
            listed: 0,
        };
        let rewritten = rewrite_sources(text, &mut shrunk).unwrap();
        assert_eq!(shrunk.source_files, 2);
        assert!(!rewritten.contains("Files:"), "{rewritten}");
        let entries = agm_src_apt::parse_sources(&rewritten).unwrap();
        assert_eq!(
            entries[0].build_depends,
            "debhelper-compat (= 13), libssl-dev <!nocheck>"
        );
        for file in &entries[0].files {
            let body = &shrunk.files[&entries[0].path(file)];
            assert_eq!(
                (file.size, file.sha256.clone()),
                (body.len() as u64, Hash::of(body).to_hex())
            );
        }
        assert!(is_sources("main/source/Sources.xz") && !is_sources("main/source/x"));
    }

    #[test]
    fn a_small_suite_shrinks_to_minimal_debs_and_a_new_release() {
        let dir = agm_testutil::TestDir::new("shrunk-small");
        let suite = dir.path().join("dists/stable");
        std::fs::create_dir_all(suite.join("main/binary-amd64")).unwrap();
        std::fs::create_dir_all(suite.join("main/i18n")).unwrap();
        let packages = "Package: curl\nVersion: 8.14.1-2\nArchitecture: amd64\n\
            Depends: libcurl4t64 (= 8.14.1-2)\nDescription: command line tool\n \
            with a continuation line\nDescription-md5: 0123\n\
            Filename: pool/main/c/curl/curl_8.14.1-2_amd64.deb\nSize: 270000\n\
            MD5sum: 00\nSHA256: 11\n\n\
            Package: base-files\nVersion: 13.8\nArchitecture: amd64\nEssential: yes\n\
            Filename: pool/main/b/base-files/base-files_13.8_amd64.deb\nSize: 70000\nSHA256: 22\n";
        std::fs::write(
            suite.join("main/binary-amd64/Packages.xz"),
            compress("Packages.xz", packages.as_bytes()).unwrap(),
        )
        .unwrap();
        std::fs::write(suite.join("main/i18n/Translation-en"), b"translations").unwrap();
        std::fs::write(
            suite.join("InRelease"),
            "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA512\n\n\
             Origin: Debian\nSuite: stable\nCodename: trixie\nArchitectures: amd64 all\n\
             Components: main\nAcquire-By-Hash: yes\nMD5Sum:\n 00 1 main/x\nSHA256:\n \
             1111111111111111111111111111111111111111111111111111111111111111 1 main/x\n \
             2222222222222222222222222222222222222222222222222222222222222222 9 main/i18n/Translation-en\n\
             -----BEGIN PGP SIGNATURE-----\n\nAAAA\n-----END PGP SIGNATURE-----\n",
        )
        .unwrap();
        let sign = |text: &str| Ok((format!("signed\n{text}"), b"detached".to_vec()));
        let shrunk = shrink(&suite, "stable", &sign).unwrap();
        assert_eq!((shrunk.stanzas, shrunk.debs, shrunk.listed), (2, 2, 2));
        assert_eq!(shrunk.files.len(), 2 + 2 + 3);
        let file = |path: &str| shrunk.files[path].clone();
        assert_eq!(
            file("dists/stable/main/i18n/Translation-en"),
            b"translations"
        );
        let rewritten = agm_src_apt::decompress(
            "Packages.xz",
            &file("dists/stable/main/binary-amd64/Packages.xz"),
            agm_src_apt::MAX_INDEX,
        )
        .unwrap();
        let rewritten = String::from_utf8(rewritten).unwrap();
        assert!(!rewritten.contains("MD5sum"), "{rewritten}");
        assert!(rewritten.contains(" with a continuation line\nDescription-md5: 0123\n"));
        let entries = agm_src_apt::parse_packages(&rewritten).unwrap();
        assert_eq!(entries.len(), 2);
        for entry in &entries {
            let deb = file(&entry.filename);
            assert_eq!(
                deb,
                minimal_deb(&entry.package, &entry.version, "amd64").unwrap()
            );
            assert_eq!(
                (entry.size, entry.sha256.clone()),
                (deb.len() as u64, Hash::of(&deb).to_hex())
            );
        }
        assert_eq!(entries[0].relations.depends, "libcurl4t64 (= 8.14.1-2)");
        let release = String::from_utf8(file("dists/stable/Release")).unwrap();
        assert!(
            release.starts_with("Origin: Debian\nSuite: stable\n"),
            "{release}"
        );
        assert!(
            release.contains("Acquire-By-Hash: yes\nSHA256:\n"),
            "{release}"
        );
        assert!(!release.contains("MD5Sum"), "{release}");
        let parsed = agm_src_apt::parse_release(&release).unwrap();
        // The served files, and the uncompressed `Packages`, which is not.
        let paths: Vec<&str> = parsed
            .indexes
            .iter()
            .map(|index| index.path.as_str())
            .collect();
        assert_eq!(
            paths,
            [
                "main/binary-amd64/Packages",
                "main/binary-amd64/Packages.xz",
                "main/i18n/Translation-en"
            ]
        );
        assert_eq!(
            parsed.indexes[0].sha256,
            Hash::of(rewritten.as_bytes()).to_hex()
        );
        for index in &parsed.indexes[1..] {
            let bytes = file(&format!("dists/stable/{}", index.path));
            assert_eq!(
                (index.size, index.sha256.clone()),
                (bytes.len() as u64, Hash::of(&bytes).to_hex())
            );
        }
        assert_eq!(
            file("dists/stable/InRelease"),
            format!("signed\n{release}").into_bytes()
        );
        assert_eq!(file("dists/stable/Release.gpg"), b"detached");
    }

    /// A minimal `.deb` is one `dpkg-deb` reads: its fields are the ones
    /// given, and its data is empty. Skipped without `dpkg-deb`, unless
    /// `AGM_REQUIRE_INTEROP` is set.
    #[test]
    fn dpkg_deb_reads_a_minimal_deb() {
        let deb = minimal_deb("libfoo1", "1:2.0-3+b1", "amd64").unwrap();
        assert_eq!(deb, minimal_deb("libfoo1", "1:2.0-3+b1", "amd64").unwrap());
        assert!(deb.len() < 1024, "{}", deb.len());
        let dir = agm_testutil::TestDir::new("shrunk-deb");
        let path = dir.path().join("libfoo1.deb");
        std::fs::write(&path, &deb).unwrap();
        let field = |name: &str| {
            std::process::Command::new("dpkg-deb")
                .arg("--field")
                .arg(&path)
                .arg(name)
                .output()
        };
        let Ok(output) = field("Package") else {
            assert!(
                std::env::var_os("AGM_REQUIRE_INTEROP").is_none(),
                "AGM_REQUIRE_INTEROP is set: dpkg-deb is not installed"
            );
            eprintln!("skipped: dpkg-deb is not installed");
            return;
        };
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"libfoo1\n");
        assert_eq!(field("Version").unwrap().stdout, b"1:2.0-3+b1\n");
        assert_eq!(field("Architecture").unwrap().stdout, b"amd64\n");
        let contents = std::process::Command::new("dpkg-deb")
            .arg("--contents")
            .arg(&path)
            .output()
            .unwrap();
        assert!(contents.status.success(), "{contents:?}");
        let listing = String::from_utf8(contents.stdout).unwrap();
        assert_eq!(listing.lines().count(), 1, "{listing}");
        assert!(listing.trim_end().ends_with("./"), "{listing}");
    }
}
