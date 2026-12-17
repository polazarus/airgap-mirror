//! The site's trust store, signer groups and verification policy (protocol
//! §9.2, §9.4): `agm trust add`, `set-policy`, `list` and `revoke`.

use std::fs;
use std::io;
use std::path::Path;

use agm_sign::{Groups, Policy, TrustStore, TrustedKey};

use crate::{Error, TRUST_FILE};

/// The directory of the site's groups and policy (protocol §9.2).
pub const TRUST_DIR: &str = "trust";

/// The groups file below [`TRUST_DIR`].
const GROUPS_FILE: &str = "groups.json";

/// The policy file below [`TRUST_DIR`].
const POLICY_FILE: &str = "policy.json";

/// Read the trust store document below `store_dir`; a missing file is an
/// empty store, so a site that has not bootstrapped yet lists nothing.
///
/// # Errors
/// Returns [`Error::Trust`] when the document cannot be read or does not
/// parse.
pub fn read_trust(store_dir: &Path) -> Result<TrustStore, Error> {
    let path = store_dir.join(TRUST_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(TrustStore::new()),
        Err(error) => return Err(Error::Trust(format!("reading {}: {error}", path.display()))),
    };
    TrustStore::from_cjson(&text).map_err(|error| Error::Trust(error.to_string()))
}

/// Read the site's signer groups and verification policy: no groups, and
/// one signer with algorithm 30, when the files are absent.
///
/// # Errors
/// Returns [`Error::Trust`] when a file cannot be read or parsed.
pub fn read_policy(store_dir: &Path) -> Result<(Groups, Policy), Error> {
    let read = |name: &str| {
        let path = store_dir.join(TRUST_DIR).join(name);
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Some((path, text))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(Error::Trust(format!("reading {}: {error}", path.display()))),
        }
    };
    let groups = match read(GROUPS_FILE)? {
        Some((path, text)) => Groups::from_json(&text)
            .map_err(|error| Error::Trust(format!("{}: {error}", path.display())))?,
        None => Groups::default(),
    };
    let policy = match read(POLICY_FILE)? {
        Some((path, text)) => Policy::from_json(&text)
            .map_err(|error| Error::Trust(format!("{}: {error}", path.display())))?,
        None => Policy::default(),
    };
    Ok((groups, policy))
}

/// Write the site's groups and policy below `store_dir`.
///
/// # Errors
/// Returns [`Error::Trust`] when a file cannot be written.
pub fn save_policy(store_dir: &Path, groups: &Groups, policy: &Policy) -> Result<(), Error> {
    let dir = store_dir.join(TRUST_DIR);
    fs::create_dir_all(&dir)
        .map_err(|error| Error::Trust(format!("creating {}: {error}", dir.display())))?;
    for (name, text) in [
        (GROUPS_FILE, groups.to_cjson()),
        (POLICY_FILE, policy.to_cjson()),
    ] {
        let text = text.map_err(|error| Error::Trust(error.to_string()))?;
        let path = dir.join(name);
        agm_core::fsio::write_atomic(&path, text.as_bytes())
            .map_err(|error| Error::Trust(format!("writing {}: {error}", path.display())))?;
    }
    Ok(())
}

/// Write the trust store document below `store_dir`, creating the store
/// directory, through a temporary file and a rename.
///
/// # Errors
/// Returns [`Error::Trust`] when it cannot be written.
pub fn save_trust(store_dir: &Path, trust: &TrustStore) -> Result<(), Error> {
    let path = store_dir.join(TRUST_FILE);
    let text = trust
        .to_cjson()
        .map_err(|error| Error::Trust(error.to_string()))?;
    fs::create_dir_all(store_dir)
        .map_err(|error| Error::Trust(format!("creating {}: {error}", store_dir.display())))?;
    agm_core::fsio::write_atomic(&path, text.as_bytes())
        .map_err(|error| Error::Trust(format!("writing {}: {error}", path.display())))
}

/// Add the certificate at `path` to the trust store, under `label`, added
/// at `at`, and in each of `groups`: its fingerprint, for the operator to
/// confirm out of band (protocol §9.4).
///
/// # Errors
/// Returns [`Error::Trust`] when the certificate cannot be read or does
/// not verify, a group name is not valid, or a file cannot be read or
/// written.
pub fn add(
    store_dir: &Path,
    path: &Path,
    label: &str,
    at: &str,
    groups: &[String],
) -> Result<String, Error> {
    let trust_error = |error: agm_sign::Error| Error::Trust(error.to_string());
    let certificate = fs::read_to_string(path)
        .map_err(|error| Error::Trust(format!("reading {}: {error}", path.display())))?;
    // Parsing the certificate here is what verifies it: a file that is not
    // an armored v6 certificate whose self-signatures verify is refused.
    let key = TrustedKey::from_certificate(&certificate, label, at).map_err(trust_error)?;
    let mut trust = read_trust(store_dir)?;
    let fingerprint = key.fingerprint.clone();
    trust.add(key).map_err(trust_error)?;
    // The groups first: a group name is checked before the signer counts.
    if !groups.is_empty() {
        let (mut current, policy) = read_policy(store_dir)?;
        for group in groups {
            current
                .groups
                .entry(group.clone())
                .or_default()
                .insert(fingerprint.clone());
        }
        // A round trip through the document checks the names.
        let checked = current
            .to_cjson()
            .and_then(|text| Groups::from_json(&text))
            .map_err(trust_error)?;
        save_policy(store_dir, &checked, &policy)?;
    }
    save_trust(store_dir, &trust)?;
    Ok(fingerprint)
}

/// What `agm trust set-policy` installed.
pub struct PolicySet {
    /// The policy, as its document.
    pub text: String,
    /// The groups it names that no signer is in yet.
    pub empty_groups: Vec<String>,
}

/// Install the verification policy in `path`, after checking it.
///
/// # Errors
/// Returns [`Error::Trust`] when the policy cannot be read or parsed, or
/// the files cannot be written.
pub fn set_policy(store_dir: &Path, path: &Path) -> Result<PolicySet, Error> {
    let text = fs::read_to_string(path)
        .map_err(|error| Error::Trust(format!("reading {}: {error}", path.display())))?;
    let policy = Policy::from_json(&text)
        .map_err(|error| Error::Trust(format!("{}: {error}", path.display())))?;
    let (groups, _) = read_policy(store_dir)?;
    let empty_groups = policy
        .accept
        .iter()
        .flat_map(|entry| &entry.all)
        .filter_map(|clause| clause.group.as_ref())
        .filter(|group| !groups.groups.contains_key(*group))
        .cloned()
        .collect();
    save_policy(store_dir, &groups, &policy)?;
    let text = policy
        .to_cjson()
        .map_err(|error| Error::Trust(error.to_string()))?;
    Ok(PolicySet { text, empty_groups })
}

/// `agm trust list`: one line per signer, sorted by fingerprint
/// (`<fingerprint> <label> revoked|ok`), one per group, the policy, the
/// epoch, and the statement waiting for `agm trust accept-policy`.
///
/// # Errors
/// Returns [`Error::Trust`] when a file cannot be read.
pub fn list(store_dir: &Path) -> Result<Vec<String>, Error> {
    let trust = read_trust(store_dir)?;
    let (groups, policy) = read_policy(store_dir)?;
    let mut lines = Vec::new();
    for fingerprint in trust.fingerprints() {
        let Some(entry) = trust.get(fingerprint) else {
            continue;
        };
        let state = if entry.revoked_at.is_some() {
            "revoked"
        } else {
            "ok"
        };
        lines.push(format!("{fingerprint} {} {state}", entry.label));
    }
    for (name, members) in &groups.groups {
        let members: Vec<&str> = members.iter().map(String::as_str).collect();
        lines.push(format!("group {name}: {}", members.join(" ")));
    }
    let policy = policy
        .to_cjson()
        .map_err(|error| Error::Trust(error.to_string()))?;
    lines.push(format!("policy {policy}"));
    lines.push(format!("epoch {}", trust.epoch()));
    if let Some((statement, _)) = crate::trust_chain::pending(store_dir)? {
        lines.push(format!(
            "waiting: the {} at epoch {}; `agm trust accept-policy` to apply it",
            statement.action.name(),
            statement.epoch
        ));
    }
    Ok(lines)
}

/// Revoke the signer `fingerprint`, at `at`.
///
/// # Errors
/// Returns [`Error::Trust`] when the store cannot be read or written, or
/// has no such signer.
pub fn revoke(store_dir: &Path, fingerprint: &str, at: &str) -> Result<(), Error> {
    let mut trust = read_trust(store_dir)?;
    trust
        .revoke(fingerprint, at)
        .map_err(|error| Error::Trust(error.to_string()))?;
    save_trust(store_dir, &trust)
}
