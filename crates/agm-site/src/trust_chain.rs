//! Trust statements (protocol §9.3), offline: applied before the volume's
//! own signatures are checked. They are made and signed online
//! (`agm_online::statements`) and carried by every volume.
//!
//! Offline, the trust index, the groups and the policy are three files.
//! A change to them is first written whole to `trust/applying.json` and
//! removed once the three files are written, so a crash in between is
//! finished by the next read instead of leaving the epoch and the policy
//! out of step. A loosening `set-policy` waits in `trust/pending.json`
//! until `agm trust accept-policy`.

use std::fs;
use std::path::Path;

use agm_sign::{Chain, Statement, TrustState};
use serde_json::{Map, Value};

use crate::trust::{TRUST_DIR, read_policy, read_trust, save_policy, save_trust};

/// The journal of a trust change, below [`TRUST_DIR`].
const JOURNAL_FILE: &str = "applying.json";

/// The statement waiting for the operator, below [`TRUST_DIR`].
const PENDING_FILE: &str = "pending.json";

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
    Ok(save_trust(store_dir, &state.trust)?)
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
    manifest: &Path,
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
    } = std::fs::File::open(manifest)
        .map_err(|error| error.to_string())
        .and_then(|file| {
            // Read as a stream: the transitions are skipped, not kept
            // (R74). The copy was bounded when it was made.
            serde_json::from_reader(std::io::BufReader::with_capacity(1 << 16, file))
                .map_err(|error| error.to_string())
        })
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
/// Returns [`Error::Trust`](crate::Error::Trust) when the file cannot be read or parsed.
pub fn pending(store_dir: &Path) -> Result<Option<(Statement, String)>, crate::Error> {
    pending_text(store_dir).map_err(crate::Error::Trust)
}

/// [`pending`], its errors as text.
fn pending_text(store_dir: &Path) -> Result<Option<(Statement, String)>, String> {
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
/// Returns [`Error::Trust`](crate::Error::Trust) when nothing waits, or the statement no
/// longer applies.
pub fn accept_policy(store_dir: &Path) -> Result<(u64, String), crate::Error> {
    accept_policy_text(store_dir).map_err(crate::Error::Trust)
}

/// [`accept_policy`], its errors as text.
fn accept_policy_text(store_dir: &Path) -> Result<(u64, String), String> {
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
        let store = agm_testutil::TestDir::new("trust-journal");
        crate::testing::trust(&store);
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
        assert_eq!(crate::trust::read_trust(&store).unwrap().epoch(), 0);

        assert_eq!(read_state(&store).unwrap(), state);
        assert!(!dir.join(JOURNAL_FILE).exists());
        assert_eq!(crate::trust::read_trust(&store).unwrap().epoch(), 3);
        assert_eq!(crate::trust::read_policy(&store).unwrap().1, state.policy);
    }
}
