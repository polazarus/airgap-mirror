//! The parsers on real archive metadata (task B3): the excerpts kept in
//! `tests/fixtures/`, and, when `AGM_APT_FIXTURES` names the cache that
//! `tests/fixtures/fetch.sh` fills, a suite's complete metadata.

use std::path::{Path, PathBuf};

use agm_core::store::Hash;
use agm_src_apt::{
    Kind, MAX_INDEX, OptionalKinds, ReleaseFile, SourceEntry, SourceFile, closure, decompress,
    parse_packages, parse_release, parse_sources, select_indexes,
};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The archive keyrings, kept with `agm-sign`'s fixtures.
fn keyring(dir: &Path) -> Vec<u8> {
    let name = if dir.to_string_lossy().contains("ubuntu") {
        "ubuntu-archive-keyring.gpg"
    } else {
        "debian-archive-keyring.pgp"
    };
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../agm-sign/tests/fixtures/upstream")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// A suite's `InRelease`, verified against its archive keyring, then parsed,
/// as the sync does.
fn release(dir: &Path) -> ReleaseFile {
    let signed = std::fs::read(dir.join("InRelease"))
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()));
    let (text, _) = agm_sign::upstream::verify_cleartext(&signed, &keyring(dir))
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()));
    parse_release(&text).unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
}

#[test]
fn a_signed_file_is_refused_unverified() {
    let path = fixtures().join("debian/dists/trixie/InRelease");
    assert_eq!(
        parse_release(&read(&path)),
        Err(agm_src_apt::Error::Signed { line: 1 })
    );
}

#[test]
fn the_real_inrelease_files_parse() {
    let debian = release(&fixtures().join("debian/dists/trixie"));
    assert_eq!(
        (debian.suite.as_deref(), debian.codename.as_deref()),
        (Some("stable"), Some("trixie"))
    );
    assert!(debian.architectures.iter().any(|arch| arch == "all"));
    assert_eq!(
        debian.components,
        ["main", "contrib", "non-free-firmware", "non-free"]
    );
    let ubuntu = release(&fixtures().join("ubuntu/dists/resolute"));
    assert_eq!(ubuntu.codename.as_deref(), Some("resolute"));
    assert!(ubuntu.architectures.iter().any(|arch| arch == "amd64v3"));
    for (release, listed) in [
        (&debian, "main/binary-amd64/Packages.xz"),
        (&debian, "main/i18n/Translation-de.bz2"),
        (&debian, "main/Contents-amd64.gz"),
        (&ubuntu, "main/cnf/Commands-amd64.xz"),
        (&ubuntu, "Contents-amd64.gz"),
        (&ubuntu, "main/dep11/Components-amd64.yml.xz"),
    ] {
        assert!(
            release.indexes.iter().any(|index| index.path == listed),
            "{:?} lists {listed}",
            release.codename
        );
    }
}

#[test]
fn the_real_packages_excerpts_parse() {
    for (dir, pool) in [
        ("debian/dists/trixie", "pool/main/c/curl/curl_"),
        ("ubuntu/dists/resolute", "pool/main/c/curl/curl_"),
    ] {
        let path = fixtures().join(dir).join("main/binary-amd64/Packages");
        let packages = parse_packages(&read(&path))
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        assert!(packages.len() > 20, "{dir}");
        let curl = packages
            .iter()
            .find(|entry| entry.package == "curl")
            .unwrap_or_else(|| panic!("{dir}: no curl"));
        assert!(curl.filename.starts_with(pool), "{dir}: {}", curl.filename);
        assert_eq!(curl.architecture, "amd64");
    }
    let all = fixtures().join("debian/dists/trixie/main/binary-all/Packages");
    let packages = parse_packages(&read(&all)).unwrap_or_else(|error| panic!("{error}"));
    assert!(packages.iter().all(|entry| entry.architecture == "all"));
}

/// The real `Sources` excerpts parse to the files `apt-get source` asks
/// for (B26): every stanza, and `curl` exactly, Debian's with its
/// `Directory` after the checksums and Ubuntu's before.
#[test]
fn the_real_sources_excerpts_parse() {
    let file = |sha256: &str, size, name: &str| SourceFile {
        name: name.to_string(),
        sha256: sha256.to_string(),
        size,
    };
    for (dir, stanzas, first, curl) in [
        (
            "debian/dists/trixie",
            12,
            "0ad",
            SourceEntry {
                package: "curl".to_string(),
                version: "8.14.1-2+deb13u5".to_string(),
                directory: "pool/main/c/curl".to_string(),
                files: vec![
                    file(
                        "9a9a2c95cdc8b5d76892c70858f25eaf2dc0b0a475a1e43e0b4ad428414752df",
                        3263,
                        "curl_8.14.1-2+deb13u5.dsc",
                    ),
                    file(
                        "6766ada7101d292b42b8b15681120acd68effa4a9660935853cf6d61f0d984d4",
                        4_250_332,
                        "curl_8.14.1.orig.tar.gz",
                    ),
                    file(
                        "39cc2ec8ddc39d04e3e7101bbed46d858d0875cbb297a6bfa20959fa2bc7d5c7",
                        488,
                        "curl_8.14.1.orig.tar.gz.asc",
                    ),
                    file(
                        "ebdfcfab1c2001c7a539fe2a4044dbf666a544393f191bedce9ee2d07c4ea925",
                        72312,
                        "curl_8.14.1-2+deb13u5.debian.tar.xz",
                    ),
                ],
                build_depends: "dpkg-dev (>= 1.22.5), debhelper-compat (= 13), autoconf, automake, ca-certificates, groff-base, libbrotli-dev, libgnutls28-dev, libidn2-dev, libkrb5-dev, libldap2-dev <!pkg.curl.noldap>, libnghttp2-dev, libpsl-dev, librtmp-dev, libssh2-1-dev, libssl-dev, libtool, libzstd-dev, locales-all <!nocheck>, libngtcp2-dev (>= 1.2.0), libngtcp2-crypto-gnutls-dev (>= 1.2.0), libnghttp3-dev (>= 1.1.0), openssh-server <!nocheck>, python3:native <!nocheck>, python3-impacket [!alpha !hppa !m68k !sh4] <!nocheck>, gnutls-bin [!ppc64el] <!nocheck>, quilt, stunnel4 <!nocheck>, zlib1g-dev"
                    .to_string(),
            },
        ),
        (
            "ubuntu/dists/resolute",
            11,
            "aalib",
            SourceEntry {
                package: "curl".to_string(),
                version: "8.18.0-1ubuntu2".to_string(),
                directory: "pool/main/c/curl".to_string(),
                files: vec![
                    file(
                        "e9274a5f8ab5271c0e0e6762d2fce194d5f98acc568e4ce816845b2dcc0cf88f",
                        4_182_005,
                        "curl_8.18.0.orig.tar.gz",
                    ),
                    file(
                        "449692ee6cbadc99762d1daa86b3faf95d60f82b1d45ea1a33e37adda4bd194b",
                        488,
                        "curl_8.18.0.orig.tar.gz.asc",
                    ),
                    file(
                        "078ea50868e1846bde4abbbce9e3eb0138bb6912b69fb51dac5cfd9495f99a58",
                        60024,
                        "curl_8.18.0-1ubuntu2.debian.tar.xz",
                    ),
                    file(
                        "07e0fa94a501c5b3d276cf7bdfed98124dd507d7add95c700d932642cda6269f",
                        3259,
                        "curl_8.18.0-1ubuntu2.dsc",
                    ),
                ],
                build_depends: "debhelper-compat (= 13), dpkg-dev (>= 1.22.5), autoconf, automake, ca-certificates, gnutls-bin [!ppc64el] <!nocheck>, groff-base, libbrotli-dev, libgnutls28-dev, libidn2-dev, libkrb5-dev, libldap2-dev <!pkg.curl.noldap>, libnghttp2-dev, libpsl-dev, librtmp-dev, libssh2-1-dev, libssl-dev, libtool, libzstd-dev, locales-all <!nocheck>, openssh-server <!nocheck>, python3-impacket [!i386 !alpha !hppa !m68k !sh4] <!nocheck>, python3:native <!nocheck>, quilt, stunnel4 [!i386] <!nocheck>, zlib1g-dev"
                    .to_string(),
            },
        ),
    ] {
        let path = fixtures().join(dir).join("main/source/Sources");
        let entries = parse_sources(&read(&path))
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        assert_eq!(entries.len(), stanzas, "{dir}");
        let found = entries
            .iter()
            .find(|entry| entry.package == "curl")
            .unwrap_or_else(|| panic!("{dir}: no curl"));
        assert_eq!(found, &curl, "{dir}");
        assert_eq!(
            curl.path(&curl.files[0]),
            format!("pool/main/c/curl/{}", curl.files[0].name)
        );
        assert_eq!(entries[0].package, first, "{dir}");
        assert!(entries.iter().all(|entry| entry.files.len() >= 2), "{dir}");
    }
}

/// Every `Sources` of the cache, when there is one, parses whole (B26),
/// and its files' count and bytes are those `docs/refs/apt.md` §4.10
/// gives, once each by SHA-256 across a release's suites.
#[test]
fn the_complete_sources_parse_and_add_up() {
    let Some(cache) = std::env::var_os("AGM_APT_FIXTURES") else {
        eprintln!("skipped: AGM_APT_FIXTURES names no cache (tests/fixtures/fetch.sh)");
        return;
    };
    let cache = PathBuf::from(cache);
    for suites in [
        &[
            "debian/dists/trixie",
            "debian-security/dists/trixie-security",
        ][..],
        &["ubuntu/dists/resolute", "ubuntu/dists/resolute-security"][..],
    ] {
        let mut stanzas = 0;
        let mut files = std::collections::BTreeMap::new();
        for suite in suites {
            let path = cache.join(suite).join("main/source/Sources.xz");
            let bytes =
                std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            let text = decompress("Sources.xz", &bytes, MAX_INDEX).unwrap();
            let entries = parse_sources(std::str::from_utf8(&text).unwrap())
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            stanzas += entries.len();
            for entry in &entries {
                for file in &entry.files {
                    files.insert(file.sha256.clone(), file.size);
                }
            }
        }
        let bytes: u64 = files.values().sum();
        println!(
            "{}: {stanzas} source packages, {} files, {bytes} bytes",
            suites.join(" + "),
            files.len()
        );
        assert!(stanzas > 1000 && bytes > 1_000_000_000, "{suites:?}");
    }
}

/// B22, on the complete `main` of each dist set (pinned 2026-12-14). Debian
/// lists every binary's source, and every `Built-Using` version, 1,717
/// references of which only as `Extra-Source-Only` stanzas. Ubuntu keeps
/// older binaries, kernels mostly, beside a newer source version, a few
/// binaries have their source in another component, and 300 `Built-Using`
/// versions are gone: all reported, not fetched.
#[test]
fn every_binary_finds_its_source_and_stale_built_using_is_reported() {
    let Some(cache) = std::env::var_os("AGM_APT_FIXTURES") else {
        eprintln!("skipped: AGM_APT_FIXTURES names no cache (tests/fixtures/fetch.sh)");
        return;
    };
    let cache = PathBuf::from(cache);
    let read = |path: &Path| {
        let bytes =
            std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let name = path.file_name().unwrap().to_str().unwrap();
        String::from_utf8(decompress(name, &bytes, MAX_INDEX).unwrap()).unwrap()
    };
    for (suites, missing, stale) in [
        (
            &[
                "debian/dists/trixie",
                "debian-security/dists/trixie-security",
            ][..],
            0,
            0,
        ),
        (
            &["ubuntu/dists/resolute", "ubuntu/dists/resolute-security"][..],
            1958,
            300,
        ),
    ] {
        let mut binaries = Vec::new();
        let mut sources = Vec::new();
        for suite in suites {
            let dir = cache.join(suite).join("main");
            for packages in ["binary-amd64/Packages.xz", "binary-all/Packages.xz"] {
                if dir.join(packages).is_file() {
                    binaries.extend(parse_packages(&read(&dir.join(packages))).unwrap());
                }
            }
            sources.push(parse_sources(&read(&dir.join("source/Sources.xz"))).unwrap());
        }
        let all: Vec<&agm_src_apt::PackageEntry> = binaries.iter().collect();
        let selection = agm_src_apt::select_sources(&all, &sources).unwrap();
        println!(
            "{}: {} binaries, {} source packages, {} sources missing, {} stale Built-Using \
             (first: {:?})",
            suites.join(" + "),
            all.len(),
            selection.selected.len(),
            selection.missing.len(),
            selection.missing_built_using.len(),
            selection.missing_built_using.first()
        );
        assert!(selection.selected.len() > 1000, "{suites:?}");
        assert_eq!(
            (selection.missing.len(), selection.missing_built_using.len()),
            (missing, stale),
            "{suites:?}"
        );
    }
}

/// The complete metadata of the cache, when there is one: every file
/// `fetch.sh` kept matches the size and SHA-256 its `InRelease` lists, and
/// each kind of `docs/refs/apt.md` §4 is there.
#[test]
fn the_complete_metadata_matches_its_inrelease() {
    let Some(cache) = std::env::var_os("AGM_APT_FIXTURES") else {
        eprintln!("skipped: AGM_APT_FIXTURES names no cache (tests/fixtures/fetch.sh)");
        return;
    };
    let cache = PathBuf::from(cache);
    for (dir, kinds) in [
        (
            "debian/dists/trixie",
            &[
                "main/binary-amd64/Packages.xz",
                "main/binary-all/Packages.xz",
                "main/i18n/Translation-en.xz",
                "main/i18n/Translation-de.bz2",
                "main/dep11/Components-amd64.yml.xz",
                "main/Contents-amd64.gz",
                "main/source/Sources.xz",
            ][..],
        ),
        (
            "debian-security/dists/trixie-security",
            &["main/binary-amd64/Packages.xz"][..],
        ),
        (
            "ubuntu/dists/resolute",
            &[
                "main/binary-amd64/Packages.xz",
                "main/i18n/Translation-en.xz",
                "main/dep11/Components-amd64.yml.xz",
                "main/cnf/Commands-amd64.xz",
                "Contents-amd64.gz",
                "main/source/Sources.xz",
            ][..],
        ),
        (
            "ubuntu/dists/resolute-security",
            &["main/binary-amd64/Packages.xz"][..],
        ),
    ] {
        let dir = cache.join(dir);
        let release = release(&dir);
        let mut checked = 0;
        for index in &release.indexes {
            let path = dir.join(&index.path);
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            assert_eq!(bytes.len() as u64, index.size, "{}", path.display());
            assert_eq!(
                Hash::of(&bytes).to_hex(),
                index.sha256,
                "{}",
                path.display()
            );
            checked += 1;
        }
        for kind in kinds {
            assert!(dir.join(kind).is_file(), "{} lacks {kind}", dir.display());
        }
        assert!(checked >= kinds.len(), "{}", dir.display());
    }
}

/// What a sync of `main` for amd64 fetches from the real suites, by kind
/// (`docs/refs/apt.md` §4.2): the defaults, then every optional kind.
#[test]
fn the_real_suites_select_the_kinds_of_the_study() {
    let count = |release: &ReleaseFile, optional| {
        let mut kinds = std::collections::BTreeMap::new();
        for choice in select_indexes(
            release,
            &["main".to_string()],
            &["amd64".to_string()],
            optional,
        ) {
            *kinds.entry(choice.kind).or_insert(0) += 1;
        }
        kinds.into_iter().collect::<Vec<_>>()
    };
    let every = OptionalKinds {
        sources: true,
        contents: true,
        icons: true,
        installer: true,
    };
    let debian = release(&fixtures().join("debian/dists/trixie"));
    assert_eq!(
        count(&debian, OptionalKinds::default()),
        [
            (Kind::Packages, 2),
            (Kind::Translation, 39),
            (Kind::Dep11, 1)
        ]
    );
    eprintln!("debian, every kind: {:?}", count(&debian, every));
    // B21: `Contents-source` with `contents` and `sources`, not with one.
    let source_contents = |optional| {
        select_indexes(
            &debian,
            &["main".to_string()],
            &["amd64".to_string()],
            optional,
        )
        .into_iter()
        .filter(|choice| choice.kind == Kind::ContentsSource)
        .map(|choice| (choice.base, choice.variants[0].path.clone()))
        .collect::<Vec<_>>()
    };
    assert_eq!(
        source_contents(every),
        [(
            "main/Contents-source".to_string(),
            "main/Contents-source.gz".to_string()
        )]
    );
    for one in [
        OptionalKinds {
            contents: true,
            ..OptionalKinds::default()
        },
        OptionalKinds {
            sources: true,
            ..OptionalKinds::default()
        },
    ] {
        assert_eq!(source_contents(one), []);
    }
    assert_eq!(
        agm_src_apt::listed_index(&debian, "main/Contents-source.gz").map(|listed| listed.kind),
        Some(Kind::ContentsSource)
    );
    let ubuntu = release(&fixtures().join("ubuntu/dists/resolute"));
    assert_eq!(
        count(&ubuntu, OptionalKinds::default()),
        [
            (Kind::Packages, 1),
            (Kind::Translation, 1),
            (Kind::Dep11, 1),
            (Kind::Cnf, 1)
        ]
    );
    eprintln!("ubuntu, every kind: {:?}", count(&ubuntu, every));
    // The variants: Debian's translations other than English are bz2 only,
    // `Contents` gz only, everything else xz first.
    for choice in select_indexes(
        &debian,
        &["main".to_string()],
        &["amd64".to_string()],
        every,
    ) {
        let first = &choice.variants[0].path;
        let expected = match choice.kind {
            Kind::Translation if !choice.base.ends_with("-en") => ".bz2",
            Kind::Contents | Kind::ContentsSource | Kind::Icons => ".gz",
            Kind::Installer if !first.contains("debian-installer") => "",
            _ => ".xz",
        };
        assert!(first.ends_with(expected), "{first}");
    }
}

/// Check B5: the closure of `curl` over a dist set's complete metadata
/// holds every package `apt-get install --simulate curl` installs on an
/// empty system (`tests/fixtures/*/apt-install-curl.txt`, made as the
/// README says), and the report of what it costs.
#[test]
fn the_closure_of_curl_holds_what_apt_installs() {
    let Some(cache) = std::env::var_os("AGM_APT_FIXTURES") else {
        eprintln!("skipped: AGM_APT_FIXTURES names no cache (tests/fixtures/fetch.sh)");
        return;
    };
    let cache = PathBuf::from(cache);
    for (name, suites) in [
        (
            "debian",
            [("debian", "trixie"), ("debian-security", "trixie-security")],
        ),
        (
            "ubuntu",
            [("ubuntu", "resolute"), ("ubuntu", "resolute-security")],
        ),
    ] {
        let mut universe = Vec::new();
        for (archive, suite) in suites {
            let dir = cache.join(archive).join("dists").join(suite);
            let release = release(&dir);
            let mut entries = Vec::new();
            for choice in select_indexes(
                &release,
                &["main".to_string()],
                &["amd64".to_string()],
                OptionalKinds::default(),
            ) {
                if choice.kind != Kind::Packages {
                    continue;
                }
                let path = &choice.variants[0].path;
                let bytes =
                    std::fs::read(dir.join(path)).unwrap_or_else(|error| panic!("{path}: {error}"));
                let text = decompress(path, &bytes, MAX_INDEX)
                    .unwrap_or_else(|error| panic!("{path}: {error}"));
                let text =
                    String::from_utf8(text).unwrap_or_else(|error| panic!("{path}: {error}"));
                entries.extend(
                    parse_packages(&text).unwrap_or_else(|error| panic!("{path}: {error}")),
                );
            }
            universe.push(entries);
        }
        let closure = closure(&universe, &["curl".to_string()])
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(closure.missing_pins, Vec::<String>::new(), "{name}");
        let selected: std::collections::BTreeSet<(&str, &str)> = closure
            .selected
            .iter()
            .map(|&(suite, index)| {
                let entry = &universe[suite][index];
                (entry.package.as_str(), entry.version.as_str())
            })
            .collect();
        // The closure itself, golden: `fetch.sh` fetches its `.deb` files
        // for the real-client test (B10).
        let mut listed = String::new();
        for (package, version) in &selected {
            listed.push_str(package);
            listed.push(' ');
            listed.push_str(version);
            listed.push('\n');
        }
        if std::env::var_os("AGM_WRITE_SUBSET_LIST").is_some() {
            std::fs::write(fixtures().join(name).join("subset-curl.txt"), &listed).unwrap();
        }
        assert_eq!(
            read(&fixtures().join(name).join("subset-curl.txt")),
            listed,
            "{name}: tests/fixtures/{name}/subset-curl.txt"
        );
        let apt = read(&fixtures().join(name).join("apt-install-curl.txt"));
        let mut left_out = Vec::new();
        for line in apt.lines() {
            let (package, version) = line.split_once(' ').unwrap_or_else(|| panic!("{line}"));
            if !selected.contains(&(package, version)) {
                left_out.push(line);
            }
        }
        assert_eq!(
            left_out,
            Vec::<&str>::new(),
            "{name}: apt installs what the closure leaves out"
        );
        let size: u64 = closure
            .selected
            .iter()
            .map(|&(suite, index)| universe[suite][index].size)
            .sum();
        eprintln!(
            "{name}: apt installs {} packages; the closure holds {} entries, {} MB, {} unresolved",
            apt.lines().count(),
            closure.selected.len(),
            size / 1_000_000,
            closure.unresolved.len()
        );
        for line in closure.unresolved.iter().take(10) {
            eprintln!("  unresolved {line}");
        }
    }
}

/// B28: a site reads `Release` out of the `InRelease` it serves without
/// the keyring, and gets the text verification gives, byte for byte.
#[test]
fn the_cleartext_body_is_the_verified_text() {
    for suite in ["debian/dists/trixie", "ubuntu/dists/resolute"] {
        let dir = fixtures().join(suite);
        let signed = std::fs::read(dir.join("InRelease")).unwrap();
        let (verified, _) = agm_sign::upstream::verify_cleartext(&signed, &keyring(&dir)).unwrap();
        let read = agm_src_apt::cleartext_body(std::str::from_utf8(&signed).unwrap());
        assert_eq!(read.as_deref(), Some(verified.as_str()), "{suite}");
    }
}

/// B28: the kind of a path the real `Release` files list, by its name or
/// its `by-hash` name; pdiffs and what is not listed are none.
#[test]
fn a_listed_path_is_classified_by_its_real_release() {
    use agm_src_apt::{Kind, listed_index};
    let debian = release(&fixtures().join("debian/dists/trixie"));
    let kind = |release: &ReleaseFile, path: &str| listed_index(release, path).map(|l| l.kind);
    assert_eq!(
        kind(&debian, "main/Contents-amd64.gz"),
        Some(Kind::Contents)
    );
    assert_eq!(kind(&debian, "main/source/Sources.xz"), Some(Kind::Sources));
    assert_eq!(
        kind(&debian, "main/binary-arm64/Packages.xz"),
        Some(Kind::Packages)
    );
    assert_eq!(
        kind(&debian, "main/i18n/Translation-de.bz2"),
        Some(Kind::Translation)
    );
    assert_eq!(
        kind(&debian, "main/Contents-udeb-amd64.gz"),
        Some(Kind::Installer)
    );
    assert_eq!(kind(&debian, "main/binary-amd64/Packages.diff/Index"), None);
    assert_eq!(kind(&debian, "main/binary-amd64/Release"), None);
    assert_eq!(kind(&debian, "main/Contents-amd64.zst"), None);
    let contents = debian
        .indexes
        .iter()
        .find(|index| index.path == "main/Contents-amd64.gz")
        .unwrap();
    let by_hash = format!("main/by-hash/SHA256/{}", contents.sha256);
    assert_eq!(
        listed_index(&debian, &by_hash),
        Some(agm_src_apt::Listed {
            kind: Kind::Contents,
            base: "main/Contents-amd64".to_string(),
        })
    );
    // The same hash in another directory is not that file.
    let elsewhere = format!("contrib/by-hash/SHA256/{}", contents.sha256);
    assert_eq!(listed_index(&debian, &elsewhere), None);
    let ubuntu = release(&fixtures().join("ubuntu/dists/resolute"));
    assert_eq!(kind(&ubuntu, "Contents-amd64.gz"), Some(Kind::Contents));
    assert_eq!(
        kind(&ubuntu, "main/dep11/icons-64x64.tar.gz"),
        Some(Kind::Icons)
    );
}
