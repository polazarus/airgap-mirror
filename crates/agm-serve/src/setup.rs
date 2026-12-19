//! The setup page (decision 34, `docs/refs/apt.md` §7): what a fresh client
//! needs to configure itself from the live snapshots alone.
//!
//! Every served name answers `/.agm/` with [`INDEX_FILE`], [`CA_FILE`],
//! [`TRUST_SETUP_FILE`], and the client files of each repository: for apt,
//! a deb822 `.sources` file, the keyring its suites were verified against
//! (`<archive>/.agm-keyring`, B16) and, when the snapshot carries only some
//! `Translation-*` languages, an `Acquire::Languages` snippet. Cargo needs
//! no configuration file: the page names its hosts and the CA. A name the
//! site does not serve answers `/` with the same index page.
//!
//! The files are generated offline from the live snapshot trees, their
//! roots and the site CA, with no clock and no randomness: the same store
//! gives the same bytes. [`crate::SiteView`] answers them from memory and
//! `agm static` writes them into its generation, so a web server over the
//! static tree serves the same bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::Arc;

use agm_core::root::Kind;
use agm_core::tree::EntryKind;

use crate::Response;
use crate::TreeView;

/// The directory of the setup page on every served name (decision 34).
pub const SETUP_DIR: &str = ".agm";

/// The index file of the setup page.
pub const INDEX_FILE: &str = "index.html";

/// The site CA certificate.
pub const CA_FILE: &str = "ca.pem";

/// The site CA certificate and the per-platform trust instructions.
pub const TRUST_SETUP_FILE: &str = "trust-setup.txt";

/// The directory on a client where the setup page's apt keyring is saved;
/// `Signed-By` in the generated `.sources` names it.
pub const APT_KEYRING_DIR: &str = "/etc/apt/keyrings";

/// The `Valid-Until-Min` the setup page writes for a suite whose `Release`
/// carries `Valid-Until`: 31 days (2,678,400 s), the weekly channel with
/// `overlap = 4` and three days in transit (`docs/refs/apt.md` §4.6).
pub const VALID_UNTIL_MIN: u64 = 2_678_400;

/// The `Content-Type` of the HTML index.
pub const CONTENT_TYPE_HTML: &str = "text/html; charset=utf-8";
/// The `Content-Type` of the text files (the trust setup and apt client
/// files).
pub const CONTENT_TYPE_TEXT: &str = "text/plain; charset=utf-8";
/// The `Content-Type` of `ca.pem`.
pub const CONTENT_TYPE_PEM: &str = "application/x-pem-file";
/// The `Content-Type` of a keyring, whose bytes may be binary.
pub const CONTENT_TYPE_KEYRING: &str = "application/octet-stream";

/// One generated setup file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupFile {
    /// The file name below [`SETUP_DIR`].
    pub name: String,
    /// The bytes served.
    pub bytes: Arc<[u8]>,
    /// The `Content-Type` of the response (protocol §12).
    pub content_type: &'static str,
}

/// The setup page files, shared by every served name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Setup {
    files: BTreeMap<String, SetupFile>,
}

impl Setup {
    /// An empty setup page.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The file named `name` below [`SETUP_DIR`], if any.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&SetupFile> {
        self.files.get(name)
    }

    /// Every file, in name order.
    pub fn files(&self) -> impl Iterator<Item = &SetupFile> {
        self.files.values()
    }

    /// Whether the setup page holds no files.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Build the setup page from the site CA and the live snapshot views.
    ///
    /// The views are asked for their hosts, their apt suites' `Release`
    /// text, their carried components, architectures and translations, and
    /// the `.agm-keyring` at each archive's base. A snapshot without a
    /// `Release` or keyring still gets its apt `.sources` from the tree
    /// alone.
    ///
    /// # Errors
    /// Returns a message when the store cannot be read, a tree node is
    /// invalid, or two archives of one apt repository carry different
    /// keyrings.
    pub fn build(ca: &agm_pki::Ca, views: &[TreeView]) -> Result<Self, String> {
        let mut sorted: Vec<&TreeView> = views.iter().collect();
        sorted.sort_by(|left, right| left.root().repository.cmp(&right.root().repository));
        let mut hosts = BTreeSet::new();
        for view in &sorted {
            let repository = &view.root().repository;
            for host in view
                .hosts()
                .map_err(|error| format!("{repository}: {error}"))?
            {
                hosts.insert(host);
            }
        }
        let mut setup = Self::new();
        let mut sections = Vec::new();
        for view in &sorted {
            let repository = view.root().repository.clone();
            match view.root().kind {
                Kind::Apt => {
                    if let Some(section) = apt_section(view, &mut setup)? {
                        sections.push(Section::Apt(section));
                    }
                }
                Kind::Cargo => {
                    let cargo_hosts = view
                        .hosts()
                        .map_err(|error| format!("{repository}: {error}"))?;
                    sections.push(Section::Cargo {
                        repository,
                        hosts: cargo_hosts,
                    });
                }
                _ => {}
            }
        }
        setup.insert(
            CA_FILE.to_string(),
            ca.certificate_pem().into_bytes(),
            CONTENT_TYPE_PEM,
        );
        setup.insert(
            TRUST_SETUP_FILE.to_string(),
            ca.trust_setup().into_bytes(),
            CONTENT_TYPE_TEXT,
        );
        let index = index_html(ca, &hosts, &sections);
        setup.insert(
            INDEX_FILE.to_string(),
            index.into_bytes(),
            CONTENT_TYPE_HTML,
        );
        Ok(setup)
    }

    /// Insert one file, replacing an earlier one of the same name.
    fn insert(&mut self, name: String, bytes: Vec<u8>, content_type: &'static str) {
        self.files.insert(
            name.clone(),
            SetupFile {
                name,
                bytes: Arc::from(bytes),
                content_type,
            },
        );
    }

    /// The answer for the request path `segments` below `host`, when the
    /// path names the setup page (`/.agm/` or `/.agm/<file>`).
    pub(crate) fn answer(&self, segments: &[String], directory_url: bool) -> Option<Response> {
        match segments {
            [dir] if dir == SETUP_DIR => {
                if directory_url {
                    self.answer_index()
                } else {
                    Some(Response::Redirect {
                        location: format!("/{SETUP_DIR}/"),
                    })
                }
            }
            [dir, name] if dir == SETUP_DIR && !directory_url => self.get(name).map(file_response),
            _ => None,
        }
    }

    /// The index file, answered for `/.agm/` and for `/` on a name the site
    /// does not serve.
    pub(crate) fn answer_index(&self) -> Option<Response> {
        self.get(INDEX_FILE).map(file_response)
    }
}

/// The response for one setup file.
fn file_response(file: &SetupFile) -> Response {
    Response::Bytes {
        bytes: Arc::clone(&file.bytes),
        content_type: file.content_type,
    }
}

/// One repository's part of the index page.
enum Section {
    /// A cargo repository: its hosts, and no client configuration file.
    Cargo {
        repository: String,
        hosts: Vec<String>,
    },
    /// An apt repository: the files the setup page published for it.
    Apt(AptSection),
}

/// What the index page says of one apt repository.
struct AptSection {
    repository: String,
    /// The archive base URLs, as written in the `.sources` file.
    uris: Vec<String>,
    /// Whether a keyring file was published and `Signed-By` names it.
    keyring: bool,
    /// Whether an `Acquire::Languages` file was published.
    apt_conf: bool,
    /// Whether some stanza sets `Valid-Until-Min`.
    valid_until_min: bool,
}

/// An archive base URL as the snapshot names it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Archive {
    /// The base URL, `https://host/base` without a trailing slash.
    url: String,
    /// The host name, the first snapshot path segment.
    host: String,
    /// The path segments below `host`, empty when the archive is at the
    /// host's root.
    base_names: Vec<String>,
}

/// One suite URL of a snapshot root, parsed.
#[derive(Clone, Debug)]
struct SuiteRef {
    archive: Archive,
    suite: String,
}

/// What one live suite carries, read from its tree and `Release`.
struct SuiteInfo {
    archive: Archive,
    suite: String,
    components: Vec<String>,
    architectures: Vec<String>,
    has_valid_until: bool,
    carried_languages: BTreeSet<String>,
    listed_languages: BTreeSet<String>,
}

/// The key grouping apt suites into one `.sources` stanza: the same
/// archive, `Valid-Until-Min` presence, components and architectures.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct StanzaKey {
    url: String,
    valid_until: bool,
    components: Vec<String>,
    architectures: Vec<String>,
}

/// What makes two archive names mirrors of one suite for the setup page.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SuiteSignature {
    suite: String,
    components: Vec<String>,
    architectures: Vec<String>,
    has_valid_until: bool,
    carried_languages: BTreeSet<String>,
    listed_languages: BTreeSet<String>,
}

/// Generate the apt client files of `view` into `setup` and describe the
/// section for the index page. `None` when the root names no suites.
#[allow(
    clippy::too_many_lines,
    reason = "the apt file generation reads in order as one function"
)]
fn apt_section(view: &TreeView, setup: &mut Setup) -> Result<Option<AptSection>, String> {
    let repository = view.root().repository.clone();
    let Some(root_view) = view.root().view.as_ref() else {
        return Ok(None);
    };
    let mut refs: Vec<SuiteRef> = root_view
        .suites
        .iter()
        .filter_map(|url| parse_suite_url(url))
        .collect();
    if refs.is_empty() {
        return Ok(None);
    }
    refs.sort_by(|left, right| {
        (
            left.archive.url.as_str(),
            left.archive.host.as_str(),
            left.suite.as_str(),
        )
            .cmp(&(
                right.archive.url.as_str(),
                right.archive.host.as_str(),
                right.suite.as_str(),
            ))
    });
    // Each suite of each distinct archive gets a SuiteInfo. Mirror names of
    // one archive (the `also` names) serve identical trees and Release
    // data, so they share a signature and one archive is published; two
    // archives whose architectures differ, as Ubuntu's archive and ports,
    // have different signatures and both stay.
    let mut suites = Vec::new();
    let mut seen: BTreeSet<SuiteSignature> = BTreeSet::new();
    for reference in &refs {
        let info = inspect_suite(view, reference, &reference.suite)?;
        let signature = SuiteSignature {
            suite: info.suite.clone(),
            components: info.components.clone(),
            architectures: info.architectures.clone(),
            has_valid_until: info.has_valid_until,
            carried_languages: info.carried_languages.clone(),
            listed_languages: info.listed_languages.clone(),
        };
        if seen.insert(signature) {
            suites.push(info);
        }
    }
    let keyring = read_keyring(view, &refs)?;
    let signed_by = keyring
        .as_ref()
        .map(|_| format!("{APT_KEYRING_DIR}/agm-{repository}.keyring"));
    let mut stanzas: BTreeMap<StanzaKey, BTreeSet<String>> = BTreeMap::new();
    for suite in &suites {
        stanzas
            .entry(StanzaKey {
                url: suite.archive.url.clone(),
                valid_until: suite.has_valid_until,
                components: suite.components.clone(),
                architectures: suite.architectures.clone(),
            })
            .or_default()
            .insert(suite.suite.clone());
    }
    let mut sources = String::new();
    for (key, names) in &stanzas {
        if !sources.is_empty() {
            sources.push('\n');
        }
        let _ = writeln!(sources, "Types: deb");
        let _ = writeln!(sources, "URIs: {}", key.url);
        let _ = writeln!(
            sources,
            "Suites: {}",
            names.iter().cloned().collect::<Vec<_>>().join(" ")
        );
        let _ = writeln!(sources, "Components: {}", key.components.join(" "));
        if !key.architectures.is_empty() {
            let _ = writeln!(sources, "Architectures: {}", key.architectures.join(" "));
        }
        if let Some(signed_by) = &signed_by {
            let _ = writeln!(sources, "Signed-By: {signed_by}");
        }
        if key.valid_until {
            let _ = writeln!(sources, "Valid-Until-Min: {VALID_UNTIL_MIN}");
        }
    }
    setup.insert(
        format!("{repository}.sources"),
        sources.into_bytes(),
        CONTENT_TYPE_TEXT,
    );
    if let Some(bytes) = &keyring {
        setup.insert(
            format!("{repository}.keyring"),
            bytes.clone(),
            CONTENT_TYPE_KEYRING,
        );
    }
    let apt_conf = languages_conf(&suites);
    if let Some(text) = &apt_conf {
        setup.insert(
            format!("{repository}.apt.conf"),
            text.clone().into_bytes(),
            CONTENT_TYPE_TEXT,
        );
    }
    let uris: BTreeSet<String> = stanzas.keys().map(|key| key.url.clone()).collect();
    Ok(Some(AptSection {
        repository,
        uris: uris.into_iter().collect(),
        keyring: keyring.is_some(),
        apt_conf: apt_conf.is_some(),
        valid_until_min: stanzas.keys().any(|key| key.valid_until),
    }))
}

/// Parse one `<archive>/dists/<suite>` URL of a root's `view.suites`.
fn parse_suite_url(url: &str) -> Option<SuiteRef> {
    let path = agm_core::url::served_path(url).ok()?;
    let (archive_path, suite) = path.rsplit_once("/dists/")?;
    if suite.is_empty() {
        return None;
    }
    let (host, base) = match archive_path.split_once('/') {
        Some((host, base)) => (host, base),
        None => (archive_path, ""),
    };
    let base_names = if base.is_empty() {
        Vec::new()
    } else {
        base.split('/').map(str::to_string).collect()
    };
    Some(SuiteRef {
        archive: Archive {
            url: format!("https://{archive_path}"),
            host: host.to_string(),
            base_names,
        },
        suite: suite.to_string(),
    })
}

/// Read what one suite carries: its components, architectures,
/// translations, and whether its `Release` carries `Valid-Until`.
#[allow(
    clippy::too_many_lines,
    reason = "the tree walk, Release reading and component/architecture/language checks read best together"
)]
fn inspect_suite(view: &TreeView, reference: &SuiteRef, suite: &str) -> Result<SuiteInfo, String> {
    let archive = &reference.archive;
    let repository = &view.root().repository;
    let mut suite_names = archive.base_names.clone();
    suite_names.push("dists".to_string());
    suite_names.extend(suite.split('/').map(str::to_string));
    let release_text = read_release_text(view, &archive.host, &suite_names, repository)?;
    let release = release_text
        .as_deref()
        .and_then(|text| agm_src_apt::parse_release(text).ok());
    let has_valid_until = release_text.as_deref().is_some_and(has_valid_until_field);
    let mut carried = BTreeSet::new();
    if let Some(entries) = view
        .directory_entries(&archive.host, &suite_names)
        .map_err(|error| format!("{repository}: {error}"))?
    {
        for (name, kind) in entries {
            if kind == EntryKind::Tree && name != "pool" && !name.starts_with(".agm-") {
                carried.insert(name);
            }
        }
    }
    let components = if let Some(release) = &release {
        let mut ordered: Vec<String> = release
            .components
            .iter()
            .filter(|component| carried.contains(*component))
            .cloned()
            .collect();
        for component in &carried {
            if !ordered.contains(component) {
                ordered.push(component.clone());
            }
        }
        if ordered.is_empty() {
            release.components.clone()
        } else {
            ordered
        }
    } else if carried.is_empty() {
        vec!["main".to_string()]
    } else {
        carried.iter().cloned().collect()
    };
    let mut architectures = BTreeSet::new();
    let mut carried_languages = BTreeSet::new();
    for component in &components {
        let mut component_names = suite_names.clone();
        component_names.push(component.clone());
        let Some(entries) = view
            .directory_entries(&archive.host, &component_names)
            .map_err(|error| format!("{repository}: {error}"))?
        else {
            continue;
        };
        for (name, kind) in entries {
            if kind != EntryKind::Tree {
                continue;
            }
            if let Some(arch) = name.strip_prefix("binary-")
                && arch != "all"
            {
                architectures.insert(arch.to_string());
            }
            if name == "i18n" {
                let mut i18n_names = component_names.clone();
                i18n_names.push("i18n".to_string());
                if let Some(files) = view
                    .directory_entries(&archive.host, &i18n_names)
                    .map_err(|error| format!("{repository}: {error}"))?
                {
                    for (file, _) in files {
                        if let Some(language) = file.strip_prefix("Translation-") {
                            carried_languages.insert(strip_compression(language).to_string());
                        }
                    }
                }
            }
        }
    }
    let architectures = if let Some(release) = &release {
        let mut ordered: Vec<String> = release
            .architectures
            .iter()
            .filter(|arch| architectures.contains(*arch))
            .cloned()
            .collect();
        for arch in &architectures {
            if !ordered.contains(arch) {
                ordered.push(arch.clone());
            }
        }
        if ordered.is_empty() {
            release
                .architectures
                .iter()
                .filter(|arch| arch.as_str() != "all")
                .cloned()
                .collect()
        } else {
            ordered
        }
    } else {
        architectures.into_iter().collect()
    };
    let listed_languages = release.as_ref().map_or_default(listed_languages);
    Ok(SuiteInfo {
        archive: archive.clone(),
        suite: suite.to_string(),
        components,
        architectures,
        has_valid_until,
        carried_languages,
        listed_languages,
    })
}

/// The `Release` text of a suite: `Release`, else the cleartext body of
/// `InRelease`, if either is present and UTF-8.
fn read_release_text(
    view: &TreeView,
    host: &str,
    suite_names: &[String],
    repository: &str,
) -> Result<Option<String>, String> {
    let mut release_names = suite_names.to_vec();
    release_names.push("Release".to_string());
    if let Some(bytes) = view
        .leaf_bytes(host, &release_names)
        .map_err(|error| format!("{repository}: {error}"))?
    {
        return Ok(String::from_utf8(bytes).ok());
    }
    let mut inrelease_names = suite_names.to_vec();
    inrelease_names.push("InRelease".to_string());
    let Some(bytes) = view
        .leaf_bytes(host, &inrelease_names)
        .map_err(|error| format!("{repository}: {error}"))?
    else {
        return Ok(None);
    };
    Ok(String::from_utf8(bytes)
        .ok()
        .and_then(|text| agm_src_apt::cleartext_body(&text)))
}

/// Whether `text` has a `Valid-Until` field.
fn has_valid_until_field(text: &str) -> bool {
    text.lines().any(|line| line.starts_with("Valid-Until:"))
}

/// The languages `release` lists `Translation-*` indexes for.
fn listed_languages(release: &agm_src_apt::ReleaseFile) -> BTreeSet<String> {
    let mut languages = BTreeSet::new();
    for index in &release.indexes {
        if let Some((_, tail)) = index.path.rsplit_once("/i18n/Translation-") {
            languages.insert(strip_compression(tail).to_string());
        }
    }
    languages
}

/// A file name without its compression suffix (`.xz`, `.gz`, `.bz2`).
fn strip_compression(name: &str) -> &str {
    for suffix in [".xz", ".gz", ".bz2"] {
        if let Some(base) = name.strip_suffix(suffix) {
            return base;
        }
    }
    name
}

/// The keyring shared by every archive a root names, if any: every
/// `<archive>/.agm-keyring` leaf, required to hold the same bytes, including
/// archive names whose suite was deduplicated as a mirror.
fn read_keyring(view: &TreeView, refs: &[SuiteRef]) -> Result<Option<Vec<u8>>, String> {
    let repository = &view.root().repository;
    let mut archives: BTreeSet<(String, Vec<String>)> = BTreeSet::new();
    for reference in refs {
        archives.insert((
            reference.archive.host.clone(),
            reference.archive.base_names.clone(),
        ));
    }
    let mut keyrings: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (host, base_names) in archives {
        let mut names = base_names;
        names.push(agm_src_apt::KEYRING_LEAF.to_string());
        if let Some(bytes) = view
            .leaf_bytes(&host, &names)
            .map_err(|error| format!("{repository}: {error}"))?
        {
            keyrings.insert(bytes);
        }
    }
    match keyrings.len() {
        0 => Ok(None),
        1 => Ok(keyrings.into_iter().next()),
        _ => Err(format!(
            "{repository}: its archives' keyrings differ; cannot choose one for the setup page"
        )),
    }
}

/// The `Acquire::Languages` snippet for an apt repository whose live
/// snapshot carries fewer translations than its `Release` lists, or `None`
/// when it carries them all.
fn languages_conf(suites: &[SuiteInfo]) -> Option<String> {
    let mut narrowed = false;
    let mut wanted: Option<BTreeSet<String>> = None;
    for suite in suites {
        if suite.listed_languages.is_empty() {
            continue;
        }
        if suite.carried_languages != suite.listed_languages {
            narrowed = true;
        }
        wanted = Some(match wanted {
            None => suite.carried_languages.clone(),
            Some(current) => current
                .intersection(&suite.carried_languages)
                .cloned()
                .collect(),
        });
    }
    if !narrowed {
        return None;
    }
    let mut text = String::new();
    match wanted.filter(|languages| !languages.is_empty()) {
        Some(languages) => {
            let list: Vec<String> = languages
                .iter()
                .map(|language| format!("\"{language}\""))
                .collect();
            let _ = writeln!(text, "Acquire::Languages {{ {}; }};", list.join("; "));
        }
        None => {
            let _ = writeln!(text, "Acquire::Languages {{ \"none\"; }};");
        }
    }
    Some(text)
}

/// The HTML index page of the setup page.
#[allow(
    clippy::too_many_lines,
    reason = "the one HTML document is clearer written in order than split into fragments"
)]
fn index_html(ca: &agm_pki::Ca, hosts: &BTreeSet<String>, sections: &[Section]) -> String {
    let fingerprint = ca.fingerprint_sha256();
    let first_host = hosts.iter().next().map(String::as_str);
    let mut html = String::new();
    html.push_str(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <title>agm mirror setup</title>\n</head>\n<body>\n\
         <h1>agm mirror setup</h1>\n\
         <p>Set up a client of this air-gapped mirror from its live snapshots.</p>\n\n\
         <h2>1. Trust the site CA</h2>\n",
    );
    let _ = writeln!(
        html,
        "<p><strong>SHA-256 fingerprint:</strong> <code>{}</code></p>",
        escape_html(&fingerprint)
    );
    html.push_str(
        "<p>Check this fingerprint against the value <code>agm init</code> printed on the site, \
         received out of band, before trusting the certificate.</p>\n<ul>\n\
         <li><a href=\"/.agm/ca.pem\">ca.pem</a> &mdash; the CA certificate</li>\n\
         <li><a href=\"/.agm/trust-setup.txt\">trust-setup.txt</a> &mdash; the certificate and \
         the commands for each platform</li>\n</ul>\n\
         <p>Install <code>ca.pem</code> as <code>trust-setup.txt</code> says: \
         <code>update-ca-certificates</code> on Debian and Ubuntu, the macOS keychain, the \
         Windows store, Firefox, or the variables of tools that keep their own list \
         (<code>CARGO_HTTP_CAINFO</code>, <code>PIP_CERT</code>, \
         <code>REQUESTS_CA_BUNDLE</code>, <code>NODE_EXTRA_CA_CERTS</code>).</p>\n\n\
         <h2>2. Resolve the mirrored names</h2>\n\
         <p>Point these host names at this server (for example with \
         <code>agm serve --print-dns</code>):</p>\n<ul>\n",
    );
    for host in hosts {
        let _ = writeln!(html, "<li><code>{}</code></li>", escape_html(host));
    }
    html.push_str("</ul>\n\n<h2>3. Set up each repository</h2>\n");
    if sections.is_empty() {
        html.push_str("<p>This site has no cargo or apt repository to configure.</p>\n");
    }
    for section in sections {
        match section {
            Section::Cargo { repository, hosts } => {
                let _ = writeln!(
                    html,
                    "\n<h3>Cargo: {}</h3>\n\
                     <p>Hosts: {}</p>\n\
                     <p>No extra cargo configuration is needed. With the site CA trusted \
                     (step 1), <code>cargo build</code> and <code>cargo fetch</code> use the \
                     mirrored sparse index and crate downloads unchanged.</p>",
                    escape_html(repository),
                    hosts
                        .iter()
                        .map(|host| format!("<code>{}</code>", escape_html(host)))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            Section::Apt(section) => {
                let repository = escape_html(&section.repository);
                let _ = writeln!(html, "\n<h3>apt: {repository}</h3>");
                if let Some(host) = first_host {
                    let host = escape_html(host);
                    let mut commands = String::new();
                    if section.keyring {
                        let _ = writeln!(
                            commands,
                            "sudo install -d /etc/apt/keyrings\n\
                             sudo curl -fsSL https://{host}/.agm/{repository}.keyring -o \
                             /etc/apt/keyrings/agm-{repository}.keyring"
                        );
                    }
                    let _ = writeln!(
                        commands,
                        "sudo curl -fsSL https://{host}/.agm/{repository}.sources -o \
                         /etc/apt/sources.list.d/agm-{repository}.sources\n\
                         sudo apt update"
                    );
                    let _ = writeln!(
                        html,
                        "<p>Save the deb822 sources file{}, then run <code>apt update</code>:</p>\n<pre>{commands}</pre>",
                        if section.keyring {
                            " and the keyring"
                        } else {
                            ""
                        }
                    );
                }
                let _ = write!(
                    html,
                    "<ul>\n<li><a href=\"/.agm/{repository}.sources\">{repository}.sources</a> \
                     &mdash; deb822 sources for {}</li>\n",
                    section
                        .uris
                        .iter()
                        .map(|uri| format!("<code>{}</code>", escape_html(uri)))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                if section.keyring {
                    let _ = writeln!(
                        html,
                        "<li><a href=\"/.agm/{repository}.keyring\">{repository}.keyring</a> \
                         &mdash; the archive keyring; <code>Signed-By</code> names \
                         <code>{APT_KEYRING_DIR}/agm-{repository}.keyring</code></li>"
                    );
                }
                if section.apt_conf {
                    let _ = writeln!(
                        html,
                        "<li><a href=\"/.agm/{repository}.apt.conf\">{repository}.apt.conf</a> \
                         &mdash; save as <code>/etc/apt/apt.conf.d/agm-{repository}.conf</code>: \
                         this repository carries only some <code>Translation-*</code> \
                         languages, and the file sets <code>Acquire::Languages</code> to \
                         those it carries</li>"
                    );
                }
                html.push_str("</ul>\n");
                if section.valid_until_min {
                    let _ = writeln!(
                        html,
                        "<p>The <code>.sources</code> file sets <code>Valid-Until-Min: {VALID_UNTIL_MIN}</code> \
                         ({} days) on suites whose <code>Release</code> carries \
                         <code>Valid-Until</code>; raise it if the channel's cadence times its \
                         overlap window plus transit is longer.</p>",
                        VALID_UNTIL_MIN / 86_400
                    );
                }
            }
        }
    }
    html.push_str("</body>\n</html>\n");
    html
}

/// HTML-escape a dynamic value for text and quoted attributes.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use agm_core::build::{SnapshotFile, SnapshotSpec, build_snapshot};
    use agm_core::root::{Kind, View};
    use agm_core::store::{Hash, Store};

    use super::*;
    use crate::{Lookup, SiteView, TreeView};

    const CREATED: &str = "2026-12-08T19:47:50Z";

    /// A store with one snapshot of `files` (paths and bytes) and its view.
    fn view(
        tag: &str,
        repository: &str,
        kind: Kind,
        view: Option<View>,
        files: &[(&str, &[u8])],
    ) -> (agm_testutil::TestDir, TreeView) {
        let dir = agm_testutil::TestDir::new(&format!("setup-{tag}"));
        let store = Arc::new(Store::open(&dir).unwrap());
        let files = files
            .iter()
            .map(|(path, bytes)| SnapshotFile {
                path: (*path).to_string(),
                hash: store.insert(&Hash::of(bytes), bytes).unwrap(),
                size: bytes.len() as u64,
            })
            .collect();
        let root = build_snapshot(
            &store,
            &SnapshotSpec {
                repository: repository.to_string(),
                kind,
                seq: 1,
                created: CREATED.to_string(),
                upstream_point: "test".to_string(),
                parent: None,
                files,
                view,
            },
        )
        .unwrap();
        let view = TreeView::open(store, root).unwrap();
        (dir, view)
    }

    fn ca() -> agm_pki::Ca {
        agm_pki::Ca::generate("agm setup test CA", 30, None).unwrap()
    }

    fn bytes(response: Response) -> (Vec<u8>, &'static str) {
        match response {
            Response::Bytes {
                bytes,
                content_type,
            } => (bytes.to_vec(), content_type),
            other => panic!("expected generated bytes, got {other:?}"),
        }
    }

    #[test]
    fn a_cargo_site_publishes_the_ca_and_its_names() {
        let (_dir, cargo) = view(
            "cargo",
            "crates-io",
            Kind::Cargo,
            None,
            &[
                ("index.crates.io/config.json", b"{}"),
                ("index.crates.io/3/s/syn", b"{}"),
                ("static.crates.io/crates/syn/3.0.10/download", b"crate"),
            ],
        );
        let ca = ca();
        let setup = Setup::build(&ca, std::slice::from_ref(&cargo)).unwrap();
        let names: Vec<&str> = setup.files().map(|file| file.name.as_str()).collect();
        assert_eq!(names, ["ca.pem", "index.html", "trust-setup.txt"]);
        assert_eq!(
            setup.get("ca.pem").unwrap().bytes.as_ref(),
            ca.certificate_pem().as_bytes()
        );
        assert_eq!(setup.get("ca.pem").unwrap().content_type, CONTENT_TYPE_PEM);
        assert_eq!(
            setup.get("trust-setup.txt").unwrap().bytes.as_ref(),
            ca.trust_setup().as_bytes()
        );
        let index = std::str::from_utf8(&setup.get("index.html").unwrap().bytes).unwrap();
        assert!(index.contains(&ca.fingerprint_sha256()), "{index}");
        assert!(index.contains("index.crates.io"), "{index}");
        assert!(index.contains("static.crates.io"), "{index}");
        assert!(index.contains("cargo build"), "{index}");
        assert!(
            !index.contains("config.toml"),
            "cargo needs no configuration file: {index}"
        );
        assert_eq!(
            setup.get("index.html").unwrap().content_type,
            CONTENT_TYPE_HTML
        );
        // Deterministic: the same inputs give the same bytes.
        assert_eq!(Setup::build(&ca, &[cargo]).unwrap(), setup);
    }

    /// A `Release` listing the given paths and carrying `Valid-Until` when
    /// asked, with the architectures and components the tests expect.
    fn release(extra: &str, paths: &[&str]) -> Vec<u8> {
        let mut text = "Origin: Test\nSuite: stable\nCodename: stable\n\
             Date: Sat, 21 Nov 2026 09:15:44 UTC\n\
             Architectures: amd64 arm64 all\nComponents: main contrib\n\
             SHA256:\n"
            .to_string();
        if !extra.is_empty() {
            text.push_str(extra);
            text.push('\n');
        }
        for path in paths {
            let _ = writeln!(text, "{} 1 {path}", "0".repeat(64));
        }
        text.into_bytes()
    }

    #[test]
    fn an_apt_repository_gets_sources_the_keyring_and_languages() {
        let stable = release(
            "",
            &[
                "main/binary-amd64/Packages.xz",
                "main/i18n/Translation-en.xz",
                "main/i18n/Translation-de.xz",
            ],
        );
        let updates = release(
            "Valid-Until: Sat, 28 Nov 2026 09:15:44 UTC",
            &[
                "main/binary-amd64/Packages.xz",
                "main/i18n/Translation-en.xz",
            ],
        );
        let (_dir, apt) = view(
            "apt",
            "debian",
            Kind::Apt,
            Some(View {
                upstream: "debian".to_string(),
                suites: vec![
                    "https://deb.example.org/debian/dists/stable".to_string(),
                    "https://deb.example.org/debian/dists/stable-updates".to_string(),
                ],
                repositories: Vec::new(),
            }),
            &[
                (
                    "deb.example.org/debian/.agm-keyring",
                    b"archive keyring bytes",
                ),
                (
                    "deb.example.org/debian/dists/stable/Release",
                    stable.as_slice(),
                ),
                (
                    "deb.example.org/debian/dists/stable/main/binary-amd64/Packages.xz",
                    b"packages",
                ),
                (
                    "deb.example.org/debian/dists/stable/main/binary-all/Packages.xz",
                    b"all",
                ),
                (
                    "deb.example.org/debian/dists/stable/main/i18n/Translation-en.xz",
                    b"translation",
                ),
                (
                    "deb.example.org/debian/dists/stable-updates/Release",
                    updates.as_slice(),
                ),
                (
                    "deb.example.org/debian/dists/stable-updates/main/binary-amd64/Packages.xz",
                    b"packages updates",
                ),
                (
                    "deb.example.org/debian/dists/stable-updates/main/i18n/Translation-en.xz",
                    b"translation updates",
                ),
            ],
        );
        let ca = ca();
        let setup = Setup::build(&ca, &[apt]).unwrap();
        assert_eq!(
            setup.get("debian.keyring").unwrap().bytes.as_ref(),
            b"archive keyring bytes"
        );
        assert_eq!(
            setup.get("debian.keyring").unwrap().content_type,
            CONTENT_TYPE_KEYRING
        );
        let sources = std::str::from_utf8(&setup.get("debian.sources").unwrap().bytes).unwrap();
        assert_eq!(
            sources,
            "Types: deb\n\
             URIs: https://deb.example.org/debian\n\
             Suites: stable\n\
             Components: main\n\
             Architectures: amd64\n\
             Signed-By: /etc/apt/keyrings/agm-debian.keyring\n\
             \n\
             Types: deb\n\
             URIs: https://deb.example.org/debian\n\
             Suites: stable-updates\n\
             Components: main\n\
             Architectures: amd64\n\
             Signed-By: /etc/apt/keyrings/agm-debian.keyring\n\
             Valid-Until-Min: 2678400\n"
        );
        let apt_conf = std::str::from_utf8(&setup.get("debian.apt.conf").unwrap().bytes).unwrap();
        assert_eq!(apt_conf, "Acquire::Languages { \"en\"; };\n");
        let index = std::str::from_utf8(&setup.get("index.html").unwrap().bytes).unwrap();
        assert!(index.contains("debian.sources"), "{index}");
        assert!(index.contains("debian.keyring"), "{index}");
        assert!(index.contains("debian.apt.conf"), "{index}");
        assert!(index.contains("Valid-Until-Min: 2678400"), "{index}");
    }

    #[test]
    fn two_archives_sharing_a_suite_name_are_both_published() {
        let rel = release(
            "",
            &[
                "main/binary-amd64/Packages.xz",
                "main/binary-arm64/Packages.xz",
            ],
        );
        let (_dir, ubuntu) = view(
            "apt-two-archives",
            "ubuntu",
            Kind::Apt,
            Some(View {
                upstream: "ubuntu".to_string(),
                suites: vec![
                    "https://archive.ubuntu.com/ubuntu/dists/resolute".to_string(),
                    "https://ports.ubuntu.com/ubuntu-ports/dists/resolute".to_string(),
                ],
                repositories: Vec::new(),
            }),
            &[
                ("archive.ubuntu.com/ubuntu/.agm-keyring", b"ubuntu keyring"),
                (
                    "ports.ubuntu.com/ubuntu-ports/.agm-keyring",
                    b"ubuntu keyring",
                ),
                (
                    "archive.ubuntu.com/ubuntu/dists/resolute/Release",
                    rel.as_slice(),
                ),
                (
                    "archive.ubuntu.com/ubuntu/dists/resolute/main/binary-amd64/Packages.xz",
                    b"amd64 packages",
                ),
                (
                    "ports.ubuntu.com/ubuntu-ports/dists/resolute/Release",
                    rel.as_slice(),
                ),
                (
                    "ports.ubuntu.com/ubuntu-ports/dists/resolute/main/binary-arm64/Packages.xz",
                    b"arm64 packages",
                ),
            ],
        );
        let setup = Setup::build(&ca(), &[ubuntu]).unwrap();
        let sources = std::str::from_utf8(&setup.get("ubuntu.sources").unwrap().bytes).unwrap();
        assert_eq!(
            sources,
            "Types: deb\n\
             URIs: https://archive.ubuntu.com/ubuntu\n\
             Suites: resolute\n\
             Components: main\n\
             Architectures: amd64\n\
             Signed-By: /etc/apt/keyrings/agm-ubuntu.keyring\n\
             \n\
             Types: deb\n\
             URIs: https://ports.ubuntu.com/ubuntu-ports\n\
             Suites: resolute\n\
             Components: main\n\
             Architectures: arm64\n\
             Signed-By: /etc/apt/keyrings/agm-ubuntu.keyring\n"
        );
    }

    #[test]
    fn mirror_archives_with_different_keyrings_are_refused() {
        let rel = release("", &["main/binary-amd64/Packages.xz"]);
        let (_dir, apt) = view(
            "apt-mirror-keyrings",
            "vendor",
            Kind::Apt,
            Some(View {
                upstream: "vendor".to_string(),
                suites: vec![
                    "https://a.example.org/repo/dists/stable".to_string(),
                    "https://b.example.org/repo/dists/stable".to_string(),
                ],
                repositories: Vec::new(),
            }),
            &[
                ("a.example.org/repo/.agm-keyring", b"keyring a"),
                ("b.example.org/repo/.agm-keyring", b"keyring b"),
                ("a.example.org/repo/dists/stable/Release", rel.as_slice()),
                (
                    "a.example.org/repo/dists/stable/main/binary-amd64/Packages.xz",
                    b"packages",
                ),
                ("b.example.org/repo/dists/stable/Release", rel.as_slice()),
                (
                    "b.example.org/repo/dists/stable/main/binary-amd64/Packages.xz",
                    b"packages",
                ),
            ],
        );
        let error = Setup::build(&ca(), &[apt]).unwrap_err();
        assert!(error.contains("keyrings differ"), "{error}");
    }

    #[test]
    fn an_apt_snapshot_without_release_or_keyring_still_gets_sources() {
        let (_dir, apt) = view(
            "apt-bare",
            "vendor",
            Kind::Apt,
            Some(View {
                upstream: "vendor".to_string(),
                suites: vec!["https://vendor.example.org/repo/dists/stable".to_string()],
                repositories: Vec::new(),
            }),
            &[(
                "vendor.example.org/repo/dists/stable/main/binary-amd64/Packages.xz",
                b"packages",
            )],
        );
        let setup = Setup::build(&ca(), &[apt]).unwrap();
        let sources = std::str::from_utf8(&setup.get("vendor.sources").unwrap().bytes).unwrap();
        assert_eq!(
            sources,
            "Types: deb\n\
             URIs: https://vendor.example.org/repo\n\
             Suites: stable\n\
             Components: main\n\
             Architectures: amd64\n"
        );
        assert!(setup.get("vendor.keyring").is_none());
        assert!(setup.get("vendor.apt.conf").is_none());
    }

    #[test]
    fn dynamic_values_are_html_escaped() {
        let (_dir, cargo) = view(
            "escape",
            "crates-io",
            Kind::Cargo,
            None,
            &[("evil<script>.test/config.json", b"{}")],
        );
        let setup = Setup::build(&ca(), &[cargo]).unwrap();
        let index = std::str::from_utf8(&setup.get("index.html").unwrap().bytes).unwrap();
        assert!(index.contains("evil&lt;script&gt;.test"), "{index}");
        assert!(!index.contains("<script>"), "{index}");
    }

    #[test]
    fn setup_paths_answer_on_every_host_and_root_on_unserved_names() {
        let (_cargo_dir, cargo) = view(
            "route-cargo",
            "crates-io",
            Kind::Cargo,
            None,
            &[("index.crates.io/config.json", b"{}")],
        );
        let (_apt_dir, apt) = view(
            "route-apt",
            "debian",
            Kind::Apt,
            Some(View {
                upstream: "debian".to_string(),
                suites: vec!["https://deb.example.org/debian/dists/stable".to_string()],
                repositories: Vec::new(),
            }),
            &[(
                "deb.example.org/debian/dists/stable/main/binary-amd64/Packages.xz",
                b"packages",
            )],
        );
        let ca = ca();
        let setup = Setup::build(&ca, &[cargo.clone(), apt.clone()]).unwrap();
        let site = SiteView::new(vec![cargo, apt]).with_setup(setup);
        let index = site.setup().get("index.html").unwrap().bytes.to_vec();
        let ca_pem = site.setup().get("ca.pem").unwrap().bytes.to_vec();
        // `/.agm/` and its files answer on every served name, HTTPS or not.
        for host in ["index.crates.io", "deb.example.org"] {
            let (body, content_type) = bytes(site.lookup(host, "/.agm/").unwrap());
            assert_eq!(body, index, "{host}");
            assert_eq!(content_type, CONTENT_TYPE_HTML);
            let (body, content_type) = bytes(site.lookup(host, "/.agm/ca.pem").unwrap());
            assert_eq!(body, ca_pem, "{host}");
            assert_eq!(content_type, CONTENT_TYPE_PEM);
            assert_eq!(
                site.lookup(host, "/.agm").unwrap(),
                Response::Redirect {
                    location: "/.agm/".to_string()
                }
            );
        }
        // `/` on a name the site does not serve is the setup index.
        let (body, _) = bytes(site.lookup("unknown.test", "/").unwrap());
        assert_eq!(body, index);
        // A served name keeps its snapshot's answer at `/`.
        assert_eq!(
            site.lookup("index.crates.io", "/").unwrap(),
            Response::NotFound
        );
        // Plain HTTP: apt content only, setup on every served name, and `/`
        // on names it does not serve as apt hosts.
        let plain = site.only(|kind| kind == Kind::Apt);
        let (body, _) = bytes(plain.lookup("index.crates.io", "/.agm/ca.pem").unwrap());
        assert_eq!(body, ca_pem);
        let (body, _) = bytes(plain.lookup("index.crates.io", "/").unwrap());
        assert_eq!(body, index);
        let (body, _) = bytes(plain.lookup("unknown.test", "/").unwrap());
        assert_eq!(body, index);
        assert_eq!(
            plain.lookup("deb.example.org", "/").unwrap(),
            Response::NotFound
        );
        let (body, _) = bytes(plain.lookup("deb.example.org", "/.agm/").unwrap());
        assert_eq!(body, index);
        // Internal `.agm-` names stay hidden.
        assert_eq!(
            site.lookup("index.crates.io", "/.agm-names").unwrap(),
            Response::NotFound
        );
    }
}
