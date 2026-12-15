//! Trust statements (protocol §9.3): made and signed online, carried by
//! every volume, applied offline before the volume's own signatures are
//! checked.
//!
//! Online, `<online>/trust-statements.json` lists every statement since
//! epoch 1. `agm statement add` appends an unsigned one at the next epoch,
//! `agm statement sign` adds a signature to it, and `agm export` carries
//! the statements up to the first unsigned one.
//!
//! Offline, the trust index, the groups and the policy are three files.
//! A change to them is first written whole to `trust/applying.json` and
//! removed once the three files are written, so a crash in between is
//! finished by the next read instead of leaving the epoch and the policy
//! out of step. A loosening `set-policy` waits in `trust/pending.json`
//! until `agm trust accept-policy`.

use std::fs;
use std::path::{Path, PathBuf};

use agm_sign::{Chain, SigningKey, Statement, TrustState};
use serde_json::{Map, Value};

use crate::{TRUST_DIR, read_policy, read_trust, save_policy, save_trust};

/// The statement list in the online directory.
const STATEMENTS_FILE: &str = "trust-statements.json";

/// The format tag of the statement list.
const STATEMENTS_FORMAT: &str = "trust-statements/1";

/// The journal of a trust change, below [`TRUST_DIR`].
const JOURNAL_FILE: &str = "applying.json";

/// The statement waiting for the operator, below [`TRUST_DIR`].
const PENDING_FILE: &str = "pending.json";

// ---- Online ----

fn statements_path(online_dir: &Path) -> PathBuf {
    online_dir.join(STATEMENTS_FILE)
}

/// Every statement of the online directory, by epoch.
///
/// # Errors
/// Returns the message for stderr when the list cannot be read or parsed.
pub(crate) fn statements(online_dir: &Path) -> Result<Vec<Statement>, String> {
    let path = statements_path(online_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("reading {}: {error}", path.display())),
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    let (Some(STATEMENTS_FORMAT), Some(Value::Array(items)), 2) = (
        value.get("agm").and_then(Value::as_str),
        value.get("statements"),
        value.as_object().map_or(0, Map::len),
    ) else {
        return Err(format!(
            "{}: not a {STATEMENTS_FORMAT} list",
            path.display()
        ));
    };
    let list = agm_sign::parse_statements(items)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    for (index, statement) in list.iter().enumerate() {
        if statement.epoch != index as u64 + 1 {
            return Err(format!(
                "{}: the epochs must run 1, 2, …; found {}",
                path.display(),
                statement.epoch
            ));
        }
    }
    Ok(list)
}

fn save_statements(online_dir: &Path, list: &[Statement]) -> Result<(), String> {
    let items = list
        .iter()
        .map(Statement::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let mut object = Map::new();
    object.insert("agm".to_string(), Value::from(STATEMENTS_FORMAT));
    object.insert("statements".to_string(), Value::Array(items));
    let mut text =
        serde_json::to_string_pretty(&Value::Object(object)).map_err(|error| error.to_string())?;
    text.push('\n');
    let path = statements_path(online_dir);
    agm_core::fsio::write_atomic(&path, text.as_bytes())
        .map_err(|error| format!("writing {}: {error}", path.display()))
}

/// Append an unsigned statement at the next epoch, and return it.
///
/// # Errors
/// Returns the message for stderr when the previous statement is not
/// signed yet, or the statement is incomplete.
pub(crate) fn add(online_dir: &Path, mut statement: Statement) -> Result<Statement, String> {
    let mut list = statements(online_dir)?;
    if list.last().is_some_and(|last| last.sigs.is_empty()) {
        return Err("the last statement is not signed yet; `agm statement sign` it first".into());
    }
    statement.epoch = list.len() as u64 + 1;
    statement.sigs.clear();
    statement.signed_body().map_err(|error| error.to_string())?;
    list.push(statement.clone());
    save_statements(online_dir, &list)?;
    Ok(statement)
}

/// Sign the statement at `epoch` with `key`, once per key.
///
/// # Errors
/// Returns the message for stderr when there is no such statement, the key
/// signed it already, or the signature file would grow past its bound.
pub(crate) fn sign(online_dir: &Path, epoch: u64, key: &SigningKey) -> Result<(), String> {
    let mut list = statements(online_dir)?;
    let statement = list
        .iter_mut()
        .find(|statement| statement.epoch == epoch)
        .ok_or_else(|| format!("no statement at epoch {epoch}"))?;
    let body = statement.signed_body().map_err(|error| error.to_string())?;
    if !statement.sigs.is_empty() {
        let certificate = key
            .certificate_armored()
            .map_err(|error| error.to_string())?;
        match agm_sign::verify_detached(&statement.sigs, &body, &certificate, &[]) {
            Ok(_) => return Err(format!("{} signed it already", key.fingerprint())),
            Err(agm_sign::Error::NotSignedByCertificate) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    statement.sigs.extend(
        key.sign_detached(&body)
            .map_err(|error| error.to_string())?,
    );
    if statement.sigs.len() > agm_sign::MAX_SIGNATURE {
        return Err(format!(
            "the signatures would exceed {} bytes",
            agm_sign::MAX_SIGNATURE
        ));
    }
    save_statements(online_dir, &list)
}

/// What a volume carries: the statements up to the first unsigned one, as
/// `volume.json` values.
///
/// # Errors
/// Returns the message for stderr when the list cannot be read.
pub(crate) fn carried(online_dir: &Path) -> Result<Vec<Value>, String> {
    statements(online_dir)?
        .iter()
        .take_while(|statement| !statement.sigs.is_empty())
        .map(|statement| statement.to_value().map_err(|error| error.to_string()))
        .collect()
}

// ---- Offline ----

/// The site's trust state, finishing a change a crash interrupted.
///
/// # Errors
/// Returns the message for stderr when a file cannot be read or parsed.
pub(crate) fn read_state(store_dir: &Path) -> Result<TrustState, String> {
    let journal = store_dir.join(TRUST_DIR).join(JOURNAL_FILE);
    if let Ok(text) = fs::read_to_string(&journal) {
        let state =
            parse_journal(&text).map_err(|error| format!("{}: {error}", journal.display()))?;
        write_state(store_dir, &state)?;
        fs::remove_file(&journal)
            .map_err(|error| format!("removing {}: {error}", journal.display()))?;
    }
    let trust = read_trust(store_dir)?;
    let (groups, policy) = read_policy(store_dir)?;
    Ok(TrustState {
        trust,
        groups,
        policy,
    })
}

/// Replace the site's trust state: journal, files, then no journal.
///
/// # Errors
/// Returns the message for stderr when a file cannot be written.
pub(crate) fn save_state(store_dir: &Path, state: &TrustState) -> Result<(), String> {
    let dir = store_dir.join(TRUST_DIR);
    fs::create_dir_all(&dir).map_err(|error| format!("creating {}: {error}", dir.display()))?;
    let journal = dir.join(JOURNAL_FILE);
    let mut object = Map::new();
    for (name, text) in [
        ("trust", state.trust.to_cjson()),
        ("groups", state.groups.to_cjson()),
        ("policy", state.policy.to_cjson()),
    ] {
        object.insert(
            name.to_string(),
            Value::from(text.map_err(|error| error.to_string())?),
        );
    }
    agm_core::fsio::write_atomic(&journal, Value::Object(object).to_string().as_bytes())
        .map_err(|error| format!("writing {}: {error}", journal.display()))?;
    write_state(store_dir, state)?;
    fs::remove_file(&journal).map_err(|error| format!("removing {}: {error}", journal.display()))
}

fn write_state(store_dir: &Path, state: &TrustState) -> Result<(), String> {
    save_policy(store_dir, &state.groups, &state.policy)?;
    save_trust(store_dir, &state.trust)
}

fn parse_journal(text: &str) -> Result<TrustState, String> {
    let value: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let field = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{name} is missing"))
    };
    Ok(TrustState {
        trust: agm_sign::TrustStore::from_cjson(field("trust")?)
            .map_err(|error| error.to_string())?,
        groups: agm_sign::Groups::from_json(field("groups")?).map_err(|error| error.to_string())?,
        policy: agm_sign::Policy::from_json(field("policy")?).map_err(|error| error.to_string())?,
    })
}

/// Apply the statements of a volume's manifest to the site's trust state
/// (protocol §9.3), stamping changes with the volume's `created`.
///
/// Returns the state to verify the volume's signatures with, whether it
/// changed, and a note for stderr when the chain waits for the operator.
/// Nothing is written: the caller saves the state once the volume's own
/// signatures are accepted.
///
/// # Errors
/// Returns the message, with its protocol §6.5 code, when a statement is
/// invalid.
pub(crate) fn apply(
    store_dir: &Path,
    manifest: &[u8],
) -> Result<(TrustState, bool, Option<String>), String> {
    /// The two fields of `volume.json` read here; the rest, which can
    /// list a million files, is skipped without being kept (check C5).
    #[derive(serde::Deserialize)]
    struct TrustPart {
        #[serde(default)]
        trust: Vec<Value>,
        #[serde(default)]
        created: String,
    }
    let mut state = read_state(store_dir)?;
    let TrustPart {
        trust: items,
        created,
    } = serde_json::from_slice(manifest)
        .map_err(|error| format!("parse-error: volume.json: {error}"))?;
    if items.is_empty() {
        return Ok((state, false, None));
    }
    let list = agm_sign::parse_statements(&items)
        .map_err(|error| format!("trust-statement-invalid: {error}"))?;
    let before = state.trust.epoch();
    let chain = agm_sign::apply_chain(&mut state, &list, &created, None)
        .map_err(|error| format!("trust-statement-invalid: {error}"))?;
    let note = match chain {
        Chain::Done { .. } => None,
        Chain::Waiting { statement, .. } => {
            save_pending(store_dir, &statement, &created)?;
            Some(format!(
                "the policy change at epoch {} loosens the policy; it waits for `agm trust accept-policy`",
                statement.epoch
            ))
        }
    };
    Ok((state.clone(), state.trust.epoch() != before, note))
}

fn save_pending(store_dir: &Path, statement: &Statement, at: &str) -> Result<(), String> {
    let dir = store_dir.join(TRUST_DIR);
    fs::create_dir_all(&dir).map_err(|error| format!("creating {}: {error}", dir.display()))?;
    let mut object = Map::new();
    object.insert("at".to_string(), Value::from(at));
    object.insert(
        "statement".to_string(),
        statement.to_value().map_err(|error| error.to_string())?,
    );
    let path = dir.join(PENDING_FILE);
    agm_core::fsio::write_atomic(&path, Value::Object(object).to_string().as_bytes())
        .map_err(|error| format!("writing {}: {error}", path.display()))
}

/// The statement waiting for the operator, with the time to stamp it with.
///
/// # Errors
/// Returns the message for stderr when the file cannot be read or parsed.
pub(crate) fn pending(store_dir: &Path) -> Result<Option<(Statement, String)>, String> {
    let path = store_dir.join(TRUST_DIR).join(PENDING_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("reading {}: {error}", path.display())),
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    let at = value
        .get("at")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{}: at is missing", path.display()))?
        .to_string();
    let statement = value
        .get("statement")
        .ok_or_else(|| format!("{}: statement is missing", path.display()))
        .and_then(|item| {
            Statement::from_value(item).map_err(|error| format!("{}: {error}", path.display()))
        })?;
    Ok(Some((statement, at)))
}

/// Accept the policy change waiting for the operator: apply it and return
/// the new epoch and policy.
///
/// # Errors
/// Returns the message for stderr when nothing waits, or the statement no
/// longer applies.
pub(crate) fn accept_policy(store_dir: &Path) -> Result<(u64, String), String> {
    let (statement, at) =
        pending(store_dir)?.ok_or_else(|| "no policy change is waiting".to_string())?;
    let mut state = read_state(store_dir)?;
    let accepted = statement.policy.clone();
    match agm_sign::apply_chain(&mut state, &[statement], &at, accepted.as_ref())
        .map_err(|error| error.to_string())?
    {
        Chain::Done { applied: 1 } => {}
        _ => return Err("the waiting statement does not apply any more".to_string()),
    }
    save_state(store_dir, &state)?;
    let path = store_dir.join(TRUST_DIR).join(PENDING_FILE);
    fs::remove_file(&path).map_err(|error| format!("removing {}: {error}", path.display()))?;
    Ok((
        state.trust.epoch(),
        state.policy.to_cjson().map_err(|error| error.to_string())?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupted_change_is_finished_by_the_next_read() {
        let store = std::env::temp_dir().join(format!("agm-trust-journal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&store);
        crate::test_signing::trust(&store);
        let mut state = read_state(&store).unwrap();
        assert_eq!(state.trust.epoch(), 0);
        // The journal of epoch 3 with a stricter policy is written, and the
        // process stops before the files are.
        state.trust.set_epoch(3);
        state.policy = agm_sign::Policy::from_json(
            r#"{"agm":"trust-policy/1","accept":[{"all":[{"signers":2,"algorithms":[30]}]}]}"#,
        )
        .unwrap();
        let dir = store.join(TRUST_DIR);
        fs::create_dir_all(&dir).unwrap();
        let mut object = Map::new();
        object.insert("trust".into(), Value::from(state.trust.to_cjson().unwrap()));
        object.insert(
            "groups".into(),
            Value::from(state.groups.to_cjson().unwrap()),
        );
        object.insert(
            "policy".into(),
            Value::from(state.policy.to_cjson().unwrap()),
        );
        fs::write(dir.join(JOURNAL_FILE), Value::Object(object).to_string()).unwrap();
        assert_eq!(crate::read_trust(&store).unwrap().epoch(), 0);

        assert_eq!(read_state(&store).unwrap(), state);
        assert!(!dir.join(JOURNAL_FILE).exists());
        assert_eq!(crate::read_trust(&store).unwrap().epoch(), 3);
        assert_eq!(crate::read_policy(&store).unwrap().1, state.policy);
        let _ = fs::remove_dir_all(&store);
    }
}
