//! Bootstrap and self-update (protocol §9.4).
//!
//! - **`agm bootstrap --to <medium> --key <key>`** (online) writes
//!   `<medium>/bootstrap/`: an `agm` binary per offline platform,
//!   `signer.pgp`, `SHA256SUMS` signed into `SHA256SUMS.sig`, and
//!   `README.txt` with the steps and the values to confirm out of band.
//!   Anyone can check the sums with a current verifier:
//!   `sqv --keyring signer.pgp SHA256SUMS.sig SHA256SUMS`.
//! - **`agm self-update`** (offline) replaces the running binary with
//!   `agm-<arch>-<os>` from the live snapshot of the `agm` repository, an
//!   ordinary `http` source. Its bytes came in signed volumes and are
//!   stored by hash, so nothing more is checked than the hash on reading.

use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use agm_core::root::Root;
use agm_core::store::{Hash, Store};
use agm_core::tree::{EntryKind, Node};
use agm_sign::SigningKey;

/// The directory on the first medium.
pub const BOOTSTRAP_DIR: &str = "bootstrap";

/// The signed list of hashes, in `sha256sum` format.
pub const SUMS_FILE: &str = "SHA256SUMS";

/// Its detached signature.
const SUMS_SIGNATURE: &str = "SHA256SUMS.sig";

/// The signer's certificate.
const SIGNER_FILE: &str = "signer.pgp";

/// The repository `agm self-update` reads by default.
pub const DEFAULT_REPOSITORY: &str = "agm";

/// This platform as `<arch>-<os>`, such as `x86_64-linux`.
#[must_use]
pub fn platform() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

/// The file name of the `agm` binary for `platform`.
#[must_use]
pub fn binary_name(platform: &str) -> String {
    let extension = if platform.ends_with("-windows") {
        ".exe"
    } else {
        ""
    };
    format!("agm-{platform}{extension}")
}

/// What [`write`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    /// The `bootstrap/` directory.
    pub dir: PathBuf,
    /// Each file of `SHA256SUMS` and its hash.
    pub sums: Vec<(String, Hash)>,
    /// The signer's fingerprint.
    pub fingerprint: String,
}

/// Write `<to>/bootstrap/` with `binaries` (platform, path), signed by
/// `key`.
///
/// # Errors
/// Returns [`Error::Bootstrap`](crate::Error::Bootstrap) when a binary cannot be read, a file
/// cannot be written, or signing fails.
pub fn write(
    to: &Path,
    key: &SigningKey,
    binaries: &[(String, PathBuf)],
) -> Result<Written, crate::Error> {
    write_text(to, key, binaries).map_err(crate::Error::Bootstrap)
}

/// [`write`], its errors as text.
fn write_text(
    to: &Path,
    key: &SigningKey,
    binaries: &[(String, PathBuf)],
) -> Result<Written, String> {
    let dir = to.join(BOOTSTRAP_DIR);
    fs::create_dir_all(&dir).map_err(|error| format!("creating {}: {error}", dir.display()))?;
    let mut sums = Vec::new();
    for (platform, path) in binaries {
        let name = binary_name(platform);
        let hash = copy_executable(path, &dir.join(&name))?;
        sums.push((name, hash));
    }
    let certificate = key
        .certificate_armored()
        .map_err(|error| error.to_string())?;
    write_file(&dir.join(SIGNER_FILE), certificate.as_bytes())?;
    sums.push((SIGNER_FILE.to_string(), Hash::of(certificate.as_bytes())));
    sums.sort();
    let mut text = String::new();
    for (name, hash) in &sums {
        let _ = writeln!(text, "{}  {name}", hash.to_hex());
    }
    let signature = key
        .sign_detached(text.as_bytes())
        .map_err(|error| error.to_string())?;
    write_file(&dir.join(SUMS_FILE), text.as_bytes())?;
    write_file(&dir.join(SUMS_SIGNATURE), &signature)?;
    let fingerprint = key.fingerprint();
    write_file(
        &dir.join("README.txt"),
        readme(&sums, &fingerprint).as_bytes(),
    )?;
    Ok(Written {
        dir,
        sums,
        fingerprint,
    })
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    agm_core::fsio::write_atomic(path, bytes)
        .map_err(|error| format!("writing {}: {error}", path.display()))
}

/// Copy `from` to `to` as an executable, through a temporary file, and
/// return the hash of what was written.
fn copy_executable(from: &Path, to: &Path) -> Result<Hash, String> {
    let mut temporary = to.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let result = (|| -> std::io::Result<Hash> {
        let mut sink = fs::File::create(&temporary)?;
        let (hash, _) = Hash::of_reader(Tee {
            reader: fs::File::open(from)?,
            sink: &mut sink,
        })?;
        sink.sync_all()?;
        make_executable(&temporary)?;
        fs::rename(&temporary, to)?;
        Ok(hash)
    })();
    result.map_err(|error| {
        let _ = fs::remove_file(&temporary);
        format!("copying {} to {}: {error}", from.display(), to.display())
    })
}

#[cfg(unix)]
fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// A reader that copies what it yields to a sink.
struct Tee<R, W> {
    reader: R,
    sink: W,
}

impl<R: Read, W: std::io::Write> Read for Tee<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.reader.read(buf)?;
        self.sink.write_all(&buf[..read])?;
        Ok(read)
    }
}

/// The instructions of the bootstrap directory (protocol §9.4).
fn readme(sums: &[(String, Hash)], fingerprint: &str) -> String {
    let mut text = String::from(
        "agm bootstrap\n\
         =============\n\
         \n\
         This directory starts an offline site. Every value below must also\n\
         reach you out of band (by phone, on paper): this medium alone proves\n\
         nothing.\n\
         \n\
         1. Check the binary for your platform: its SHA-256 must be the value\n\
         \x20  you received out of band.\n\
         \n",
    );
    for (name, hash) in sums {
        let _ = writeln!(text, "     {}  {name}", hash.to_hex());
    }
    let _ = write!(
        text,
        "\n\
         2. Create the store, the local CA and the trust store:\n\
         \n\
         \x20    agm init --site <label> --store <store>\n\
         \n\
         3. Trust the signer, and confirm its fingerprint out of band:\n\
         \n\
         \x20    agm trust add --store <store> --label <signer> --at <now, RFC 3339 UTC> \\\n\
         \x20        {BOOTSTRAP_DIR}/{SIGNER_FILE}\n\
         \n\
         \x20  The fingerprint is {fingerprint}.\n\
         \n\
         4. Import the volumes of this medium:\n\
         \n\
         \x20    agm import --store <store> <volume directory>\n\
         \n\
         The other files can be checked against the signed list with an\n\
         OpenPGP verifier that knows ML-DSA (for example sqv 1.6 or later):\n\
         \n\
         \x20    sqv --keyring {SIGNER_FILE} {SUMS_SIGNATURE} {SUMS_FILE} && sha256sum -c {SUMS_FILE}\n\
         \n\
         Later versions of agm travel as the repository `agm`; install one\n\
         with `agm self-update`.\n"
    );
    text
}

/// What [`self_update`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Updated {
    /// The target already is that binary.
    Current(Hash),
    /// The target was replaced.
    Replaced {
        /// The path in the snapshot it came from.
        path: String,
        /// Its hash.
        hash: Hash,
    },
}

/// Replace `target` with the `agm` binary for `platform` from the live
/// snapshot of `repository`: the one at `path` (host and URL path), or
/// else the only leaf named for the platform.
///
/// # Errors
/// Returns [`Error::Bootstrap`](crate::Error::Bootstrap) when the repository has no live
/// snapshot, the binary is not in it, several are (give `path`), it is a
/// hole, or the target cannot be replaced.
pub fn self_update(
    store_dir: &Path,
    repository: &str,
    path: Option<&str>,
    platform: &str,
    target: &Path,
) -> Result<Updated, crate::Error> {
    self_update_text(store_dir, repository, path, platform, target).map_err(crate::Error::Bootstrap)
}

/// [`self_update`], its errors as text.
fn self_update_text(
    store_dir: &Path,
    repository: &str,
    path: Option<&str>,
    platform: &str,
    target: &Path,
) -> Result<Updated, String> {
    let imported = agm_import::ImportStore::open(store_dir).map_err(|error| error.to_string())?;
    let store = imported.store();
    let root = imported
        .live_root(repository)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{repository} has no live snapshot; import it first"))?;
    let root_text = store
        .get(&root)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the root {root} is not in the store"))?;
    let root = Root::from_cjson(&String::from_utf8_lossy(&root_text))
        .map_err(|error| format!("the root of {repository}: {error}"))?;
    let name = binary_name(platform);
    let mut found = Vec::new();
    leaves(store, root.tree, "", &mut found)?;
    let candidates: Vec<&(String, Hash)> = found
        .iter()
        .filter(|(leaf, _)| match path {
            Some(path) => leaf == path.trim_start_matches('/'),
            None => leaf.rsplit('/').next() == Some(name.as_str()),
        })
        .collect();
    let (leaf, hash) = match candidates.as_slice() {
        [one] => (*one).clone(),
        [] => {
            return Err(match path {
                Some(path) => format!("{repository} has no file {path}"),
                None => format!("{repository} has no file named {name}"),
            });
        }
        several => {
            let paths: Vec<&str> = several.iter().map(|(leaf, _)| leaf.as_str()).collect();
            return Err(format!(
                "{repository} has several {name}: {}; choose one with --path",
                paths.join(", ")
            ));
        }
    };
    if fs::File::open(target)
        .and_then(Hash::of_reader)
        .is_ok_and(|(current, _)| current == hash)
    {
        return Ok(Updated::Current(hash));
    }
    let mut reader = store
        .open_blob(&hash)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{leaf} is a hole: it did not arrive yet"))?;
    let mut temporary = target.as_os_str().to_owned();
    temporary.push(".new");
    let temporary = PathBuf::from(temporary);
    let result = (|| -> std::io::Result<Hash> {
        let mut sink = fs::File::create(&temporary)?;
        let (written, _) = Hash::of_reader(Tee {
            reader: &mut reader,
            sink: &mut sink,
        })?;
        sink.sync_all()?;
        make_executable(&temporary)?;
        Ok(written)
    })();
    match result {
        Ok(written) if written == hash => {}
        Ok(written) => {
            let _ = fs::remove_file(&temporary);
            return Err(format!(
                "{leaf} reads back as {written}, not {hash}; run agm verify"
            ));
        }
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            return Err(format!("writing {}: {error}", temporary.display()));
        }
    }
    fs::rename(&temporary, target)
        .map_err(|error| format!("replacing {}: {error}", target.display()))?;
    Ok(Updated::Replaced { path: leaf, hash })
}

/// Every file leaf below `node`, as `<host>/<path>`.
fn leaves(
    store: &Store,
    node: Hash,
    prefix: &str,
    out: &mut Vec<(String, Hash)>,
) -> Result<(), String> {
    let blob = store
        .get(&node)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the tree node {node} is not in the store"))?;
    match Node::decode(&blob).map_err(|error| format!("tree node {node}: {error}"))? {
        Node::Directory(entries) => {
            for entry in entries {
                let path = if prefix.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{prefix}/{}", entry.name)
                };
                match entry.kind {
                    EntryKind::File => out.push((path, entry.hash)),
                    EntryKind::Tree => leaves(store, entry.hash, &path, out)?,
                }
            }
        }
        Node::Bucket { children, .. } => {
            for child in children {
                leaves(store, child.hash, prefix, out)?;
            }
        }
    }
    Ok(())
}
