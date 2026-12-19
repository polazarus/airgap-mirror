//! `agm static web-config --nginx`: the example configuration of nginx
//! over a static tree (proposal §5.2, A17).
//!
//! The configuration names one generation, the one `current` points at,
//! and turns its `.agm/` lists into nginx: the holes into a `map` answered
//! `410`, the types a node sets into exact locations. A generation's files
//! and lists therefore always go together: after each `agm static`, this
//! runs again and `nginx -s reload` is the switch. Requests already
//! running finish on the old generation, which `agm static --keep` keeps.
//!
//! For each host it writes, when absent, a certificate and key issued by
//! the site CA into the certificates directory: the own-mode part of
//! `agm ca export` (proposal §7), which nginx cannot ask for by SNI as
//! `agm serve` does.

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use agm_serve::{CONTENT_TYPES, DEFAULT_CONTENT_TYPE};

use crate::static_tree::INDEX_NAME;

/// What the configuration needs to know.
pub struct Nginx<'a> {
    /// The site, whose CA issues the certificates.
    pub store: &'a Path,
    /// The static tree written by `agm static`.
    pub to: &'a Path,
    /// Where the certificates and keys go, `<host>.pem` and `<host>.key`.
    pub certs: &'a Path,
    /// nginx's `listen` parameter: a port, or an address and a port.
    pub listen: &'a str,
    /// The same for plain HTTP, which the apt hosts answer too (decision
    /// 33); `None` for HTTPS alone.
    pub listen_http: Option<&'a str>,
    /// The access log every server writes, in the `agm_vhost` format that
    /// `agm wishlist --from-log` reads.
    pub access_log: Option<&'a Path>,
}

/// What one run produced.
pub struct Config {
    /// The configuration, for nginx's `http` context.
    pub text: String,
    /// The certificates issued by this run.
    pub issued: Vec<String>,
}

/// The nginx configuration of the generation `current` names.
///
/// # Errors
/// Returns [`Error::StaticTree`](crate::Error::StaticTree) when the tree has no current
/// generation, a list cannot be read, a path cannot be written in nginx's
/// syntax, or a certificate cannot be issued or written.
pub fn nginx(input: &Nginx<'_>) -> Result<Config, crate::Error> {
    nginx_text(input).map_err(crate::Error::StaticTree)
}

/// [`nginx`], its errors as text.
fn nginx_text(input: &Nginx<'_>) -> Result<Config, String> {
    let to = fs::canonicalize(input.to).map_err(|error| io(input.to, &error))?;
    let current = to.join("current.txt");
    let generation = fs::read_to_string(&current).map_err(|error| io(&current, &error))?;
    let generation = generation.trim_end();
    let dir = to.join(generation);
    let list = |name: &str| -> Result<String, String> {
        let path = dir.join(".agm").join(name);
        fs::read_to_string(&path).map_err(|error| io(&path, &error))
    };
    let hosts = list("hosts.txt")?;
    let http_hosts = list("http-hosts.txt")
        .map_err(|error| format!("{error}: written by an older agm; run `agm static` again"))?;
    let http_hosts: Vec<&str> = http_hosts
        .lines()
        .filter(|_| input.listen_http.is_some())
        .collect();
    let holes = list("holes.txt")?;
    let types = list("types.txt")?;

    fs::create_dir_all(input.certs).map_err(|error| io(input.certs, &error))?;
    let certs = fs::canonicalize(input.certs).map_err(|error| io(input.certs, &error))?;
    let issued = issue_missing(input.store, &certs, &hosts)?;

    let mut text = String::new();
    let _ = writeln!(
        text,
        "# agm static web-config --nginx: generation {generation} of {}.\n\
         # It names the generation: after each `agm static`, run it again, then\n\
         # `nginx -s reload`, which is the switch. Include it in nginx's http block.\n",
        to.display()
    );
    text.push_str(&preamble(&holes)?);
    let access_log = match input.access_log {
        Some(path) => format!("access_log {} agm_vhost;\n    ", quote_file(path)?),
        None => String::new(),
    };

    // A name the site does not serve has no certificate: the handshake is
    // refused, where `agm serve` issues one and answers `404`.
    let _ = writeln!(
        text,
        "\nserver {{\n    listen {} ssl default_server;\n    ssl_reject_handshake on;\n}}",
        input.listen
    );
    text.push_str(&plain_default(input.listen_http, &dir, &hosts, &types)?);

    let mut extensions = String::new();
    for (extension, media_type) in CONTENT_TYPES {
        let _ = writeln!(extensions, "        {media_type} {extension};");
    }
    for host in hosts.lines() {
        let (pem, key) = cert_paths(&certs, host);
        let plain = match input.listen_http {
            Some(listen_http) if http_hosts.contains(&host) => {
                format!("listen {listen_http};\n    ")
            }
            _ => String::new(),
        };
        let _ = write!(
            text,
            "\nserver {{\n    \
             listen {listen} ssl;\n    \
             {plain}\
             server_name {name};\n    \
             ssl_certificate {pem};\n    \
             ssl_certificate_key {key};\n    \
             root {root};\n    \
             {access_log}\
             index {INDEX_NAME};\n    \
             # The types of protocol §12, which nginx's mime.types does not give.\n    \
             types {{\n{extensions}    }}\n    \
             default_type {DEFAULT_CONTENT_TYPE};\n    \
             if ($agm_hole) {{\n        return 410;\n    }}\n    \
             # A directory without an index is a 404, as from agm serve.\n    \
             error_page 403 = @agm_not_found;\n    \
             location @agm_not_found {{\n        return 404;\n    }}\n    \
             location / {{\n    }}\n    \
             # .agm- names are agm's own: reached only by the index above.\n    \
             location ~ \"/\\.agm-\" {{\n        internal;\n    }}\n",
            listen = input.listen,
            name = quote(host)?,
            pem = quote_file(&pem)?,
            key = quote_file(&key)?,
            root = quote_file(&dir.join(host))?,
        );
        text.push_str(&type_locations(&types, host, generation)?);
        text.push_str("}\n");
    }
    Ok(Config { text, issued })
}

/// The `location` of each file of `host` whose tree node sets its type.
fn type_locations(types: &str, host: &str, generation: &str) -> Result<String, String> {
    let mut text = String::new();
    for line in types.lines() {
        let (path, media_type) = line
            .split_once(' ')
            .ok_or_else(|| format!("{generation}/.agm/types.txt: {line:?}"))?;
        let Some(path) = path.strip_prefix(host).filter(|rest| rest.starts_with('/')) else {
            continue;
        };
        let internal = if path.ends_with(INDEX_NAME) {
            "internal; "
        } else {
            ""
        };
        let _ = writeln!(
            text,
            "    location = {} {{ {internal}types {{ }} default_type {}; }}",
            quote(path)?,
            quote(media_type)?
        );
    }
    Ok(text)
}

/// The plain-HTTP default server (decisions 33 and 34): every name the
/// site does not answer as an apt host gets the setup page at `/` and
/// `/.agm/`, from the generation's `.agm/setup/` directory. Nothing
/// without plain HTTP.
fn plain_default(
    listen_http: Option<&str>,
    dir: &Path,
    hosts: &str,
    types: &str,
) -> Result<String, String> {
    let Some(listen_http) = listen_http else {
        return Ok(String::new());
    };
    let setup = dir.join(".agm").join("setup");
    let mut text = String::new();
    let _ = write!(
        text,
        "\n# Plain HTTP: the apt hosts answer their content below; every other\n\
         # name gets the setup page at / and /.agm/.\n\
         server {{\n    \
         listen {listen_http} default_server;\n    \
         root {};\n    \
         index index.html;\n    \
         default_type {DEFAULT_CONTENT_TYPE};\n",
        quote_file(&setup)?
    );
    text.push_str(&setup_type_locations(types, hosts, &setup)?);
    text.push_str("}\n");
    Ok(text)
}

/// The exact locations of the default setup directory's files, whose
/// types `types.txt` lists under each served host as `<host>/.agm/<name>`.
fn setup_type_locations(types: &str, hosts: &str, _setup: &Path) -> Result<String, String> {
    let host_list: Vec<&str> = hosts.lines().collect();
    let mut files: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for line in types.lines() {
        let (path, media_type) = line
            .split_once(' ')
            .ok_or_else(|| format!("types.txt: {line:?}"))?;
        let Some(host) = host_list
            .iter()
            .find(|host| path.starts_with(&format!("{host}/.agm/")))
        else {
            continue;
        };
        let rest = &path[host.len() + 1..];
        if rest == format!(".agm/{INDEX_NAME}") {
            continue;
        }
        files
            .entry(rest.to_string())
            .or_insert_with(|| media_type.to_string());
    }
    let index_type = files.get(".agm/index.html").cloned();
    if let Some(media_type) = &index_type {
        files
            .entry("index.html".to_string())
            .or_insert_with(|| media_type.clone());
    }
    let mut text = String::new();
    for (path, media_type) in files {
        let _ = writeln!(
            text,
            "    location = {} {{ types {{ }} default_type {}; }}",
            quote(&format!("/{path}"))?,
            quote(&media_type)?
        );
    }
    Ok(text)
}

/// Issue, with the site CA of `store`, the certificate and key of each
/// host whose pair is not complete in `certs`; the hosts issued.
fn issue_missing(store: &Path, certs: &Path, hosts: &str) -> Result<Vec<String>, String> {
    let mut issued = Vec::new();
    let mut ca = None;
    for host in hosts.lines() {
        let (pem, key) = cert_paths(certs, host);
        if pem.exists() && key.exists() {
            continue;
        }
        // One without the other is replaced.
        let _ = fs::remove_file(&pem);
        let _ = fs::remove_file(&key);
        if ca.is_none() {
            ca = Some(crate::site::site_ca(store)?);
        }
        let leaf = ca
            .as_ref()
            .expect("set above")
            .issue(host, crate::site::LEAF_DAYS)
            .map_err(|error| format!("{host}: {error}"))?;
        write_file(&key, leaf.key_pem.as_bytes(), 0o600)?;
        write_file(&pem, leaf.certificate_pem.as_bytes(), 0o644)?;
        issued.push(host.to_string());
    }

    Ok(issued)
}

/// The `http`-level part: the access log format, and the map of holes.
fn preamble(holes: &str) -> Result<String, String> {
    let mut text = String::new();
    // A directory URL's `.` entry is listed under its index name; the
    // request names the directory.
    let hole_urls: Vec<&str> = holes
        .lines()
        .map(|hole| hole.strip_suffix(INDEX_NAME).unwrap_or(hole))
        .collect();
    // A bucket holds a key and its value; nginx's default, 64 bytes, is
    // too small for long paths.
    let longest = hole_urls.iter().map(|url| url.len()).max().unwrap_or(0);
    // The combined format with the host first, as Apache's
    // vhost_combined: what `agm wishlist --from-log` reads (A18).
    text.push_str(
        "log_format agm_vhost '$host:$server_port $remote_addr - $remote_user [$time_local] \
         \"$request\" $status $body_bytes_sent \"$http_referer\" \"$http_user_agent\"';\n",
    );
    let _ = writeln!(
        text,
        "map_hash_bucket_size {};\nmap $host$uri $agm_hole {{\n    default 0;",
        (longest + 32).next_power_of_two().max(64)
    );
    for url in hole_urls {
        let _ = writeln!(text, "    {} 1;", quote(url)?);
    }
    text.push_str("}\n");
    Ok(text)
}

fn cert_paths(certs: &Path, host: &str) -> (PathBuf, PathBuf) {
    (
        certs.join(format!("{host}.pem")),
        certs.join(format!("{host}.key")),
    )
}

/// `value` as an nginx quoted string. A control character has no place in
/// a served path, and nginx has no escape for one.
fn quote(value: &str) -> Result<String, String> {
    if value.chars().any(char::is_control) {
        return Err(format!(
            "{value:?}: a control character, which nginx cannot read"
        ));
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// A file name for a directive where nginx reads `$` as a variable, with
/// no escape for it.
fn quote_file(path: &Path) -> Result<String, String> {
    let text = path
        .to_str()
        .ok_or_else(|| format!("{}: not UTF-8", path.display()))?;
    if text.contains('$') {
        return Err(format!(
            "{text}: nginx reads `$` in a file name as a variable; use a directory without one"
        ));
    }
    quote(text)
}

fn write_file(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(|error| io(path, &error))?;
    file.write_all(bytes).map_err(|error| io(path, &error))
}

fn io(path: &Path, error: &std::io::Error) -> String {
    format!("{}: {error}", path.display())
}

#[cfg(test)]
mod tests {
    use super::{Nginx, nginx, quote};

    const EXPECTED: &str = r#"# agm static web-config --nginx: generation g000007 of /R/tree.
# It names the generation: after each `agm static`, run it again, then
# `nginx -s reload`, which is the switch. Include it in nginx's http block.

log_format agm_vhost '$host:$server_port $remote_addr - $remote_user [$time_local] "$request" $status $body_bytes_sent "$http_referer" "$http_user_agent"';
map_hash_bucket_size 64;
map $host$uri $agm_hole {
    default 0;
    "a.test/gone.txt" 1;
    "a.test/d/" 1;
}

server {
    listen 443 ssl default_server;
    ssl_reject_handshake on;
}

# Plain HTTP: the apt hosts answer their content below; every other
# name gets the setup page at / and /.agm/.
server {
    listen 80 default_server;
    root "/R/tree/g000007/.agm/setup";
    index index.html;
    default_type application/octet-stream;
    location = "/.agm/ca.pem" { types { } default_type "application/x-pem-file"; }
    location = "/.agm/index.html" { types { } default_type "text/html; charset=utf-8"; }
    location = "/index.html" { types { } default_type "text/html; charset=utf-8"; }
}

server {
    listen 443 ssl;
    listen 80;
    server_name "a.test";
    ssl_certificate "/R/certs/a.test.pem";
    ssl_certificate_key "/R/certs/a.test.key";
    root "/R/tree/g000007/a.test";
    index .agm-index;
    # The types of protocol §12, which nginx's mime.types does not give.
    types {
        application/json json;
        text/html html;
        application/x-pem-file pem;
        text/plain txt;
        application/gzip gz;
        application/x-xz xz;
        application/zstd zst;
        application/vnd.debian.binary-package deb;
        application/x-tar crate;
        application/zip whl;
    }
    default_type application/octet-stream;
    if ($agm_hole) {
        return 410;
    }
    # A directory without an index is a 404, as from agm serve.
    error_page 403 = @agm_not_found;
    location @agm_not_found {
        return 404;
    }
    location / {
    }
    # .agm- names are agm's own: reached only by the index above.
    location ~ "/\.agm-" {
        internal;
    }
    location = "/.agm/.agm-index" { internal; types { } default_type "text/html; charset=utf-8"; }
    location = "/.agm/ca.pem" { types { } default_type "application/x-pem-file"; }
    location = "/.agm/index.html" { types { } default_type "text/html; charset=utf-8"; }
    location = "/d/.agm-index" { internal; types { } default_type "text/html; charset=utf-8"; }
}

server {
    listen 443 ssl;
    server_name "b.test";
    ssl_certificate "/R/certs/b.test.pem";
    ssl_certificate_key "/R/certs/b.test.key";
    root "/R/tree/g000007/b.test";
    index .agm-index;
    # The types of protocol §12, which nginx's mime.types does not give.
    types {
        application/json json;
        text/html html;
        application/x-pem-file pem;
        text/plain txt;
        application/gzip gz;
        application/x-xz xz;
        application/zstd zst;
        application/vnd.debian.binary-package deb;
        application/x-tar crate;
        application/zip whl;
    }
    default_type application/octet-stream;
    if ($agm_hole) {
        return 410;
    }
    # A directory without an index is a 404, as from agm serve.
    error_page 403 = @agm_not_found;
    location @agm_not_found {
        return 404;
    }
    location / {
    }
    # .agm- names are agm's own: reached only by the index above.
    location ~ "/\.agm-" {
        internal;
    }
}
"#;

    /// The whole configuration of a generation with a hole, a hole at a
    /// directory URL, and a file whose node sets its type; the
    /// certificates exist, so no CA is needed.
    #[test]
    fn the_nginx_configuration_of_a_generation() {
        let dir = agm_testutil::TestDir::new("web-config");
        let to = dir.join("tree");
        let meta = to.join("g000007/.agm");
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::write(to.join("current.txt"), "g000007\n").unwrap();
        std::fs::write(meta.join("hosts.txt"), "a.test\nb.test\n").unwrap();
        std::fs::write(meta.join("http-hosts.txt"), "a.test\n").unwrap();
        std::fs::write(
            meta.join("holes.txt"),
            "a.test/gone.txt\na.test/d/.agm-index\n",
        )
        .unwrap();
        std::fs::write(
            meta.join("types.txt"),
            "a.test/.agm/.agm-index text/html; charset=utf-8\n\
             a.test/.agm/ca.pem application/x-pem-file\n\
             a.test/.agm/index.html text/html; charset=utf-8\n\
             a.test/d/.agm-index text/html; charset=utf-8\n",
        )
        .unwrap();
        let certs = dir.join("certs");
        std::fs::create_dir_all(&certs).unwrap();
        std::fs::write(certs.join("a.test.pem"), "").unwrap();
        std::fs::write(certs.join("a.test.key"), "").unwrap();
        std::fs::write(certs.join("b.test.pem"), "").unwrap();
        std::fs::write(certs.join("b.test.key"), "").unwrap();
        let config = nginx(&Nginx {
            store: &dir.join("no-store"),
            to: &to,
            certs: &certs,
            listen: "443",
            listen_http: Some("80"),
            access_log: None,
        })
        .unwrap();
        assert_eq!(config.issued, Vec::<String>::new());
        let root = std::fs::canonicalize(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            config.text.replace(&root.display().to_string(), "/R"),
            EXPECTED
        );
    }

    #[test]
    fn quoting_escapes_what_nginx_reads_and_refuses_control_characters() {
        assert_eq!(quote(r#"a "b" \c"#).unwrap(), r#""a \"b\" \\c""#);
        assert!(quote("a\nb").is_err());
    }
}
