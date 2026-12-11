//! Trust statements: changes to the trust store that travel in volumes
//! (protocol §9.3).
//!
//! A [`Statement`] adds or revokes a signer, or replaces the groups or the
//! policy, at one `epoch`. Its `sigs` sign the CJSON of
//! [`Statement::signed_body`], and they must satisfy the policy in force at
//! that epoch, exactly as a volume's signatures do. [`apply_chain`] applies
//! the statements of a volume to a [`TrustState`] in epoch order: one at or
//! below the current epoch is already applied and skipped, the next one
//! must be exactly current + 1, and a `set-policy` that loosens the policy
//! waits until an operator accepts it (`agm trust accept-policy`).

use std::collections::BTreeMap;

use agm_core::cjson;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use pgp::composed::{ArmorOptions, Deserializable, SignedPublicKey};
use pgp::types::KeyDetails;
use serde_json::{Map, Value};

use crate::policy::{Clause, Groups, Policy};
use crate::{Error, TrustStore, TrustedKey, verify_volume};

/// The format tag of a statement's signed body.
pub const STATEMENT_FORMAT: &str = "trust-statement/1";

/// The fields a statement may have.
const FIELDS: [&str; 6] = ["action", "cert", "epoch", "groups", "policy", "sigs"];

/// What a statement changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Trust a new signer, given by `cert`.
    Add,
    /// Revoke the signer `cert` names.
    Revoke,
    /// Replace the groups.
    SetGroups,
    /// Replace the policy.
    SetPolicy,
}

impl Action {
    /// The action's name in the document.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Action::Add => "add",
            Action::Revoke => "revoke",
            Action::SetGroups => "set-groups",
            Action::SetPolicy => "set-policy",
        }
    }

    fn parse(name: &str) -> Result<Self, Error> {
        match name {
            "add" => Ok(Action::Add),
            "revoke" => Ok(Action::Revoke),
            "set-groups" => Ok(Action::SetGroups),
            "set-policy" => Ok(Action::SetPolicy),
            _ => Err(Error::Trust(format!("{name:?} is not a statement action"))),
        }
    }
}

/// One trust statement (protocol §9.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    /// The epoch it moves the trust store to.
    pub epoch: u64,
    /// What it changes.
    pub action: Action,
    /// The signer's certificate, armored: for `add` and `revoke`.
    pub cert: Option<String>,
    /// The new groups: for `set-groups`.
    pub groups: Option<Groups>,
    /// The new policy: for `set-policy`.
    pub policy: Option<Policy>,
    /// The signature file over [`Statement::signed_body`]; empty until
    /// signed.
    pub sigs: Vec<u8>,
}

impl Statement {
    /// A statement of `action` at `epoch`, unsigned; the field the action
    /// needs is the caller's to set.
    #[must_use]
    pub fn new(epoch: u64, action: Action) -> Self {
        Self {
            epoch,
            action,
            cert: None,
            groups: None,
            policy: None,
            sigs: Vec::new(),
        }
    }

    /// The fingerprint of `cert`, for `add` and `revoke`.
    ///
    /// # Errors
    /// Returns [`Error::Certificate`] when the certificate is missing or
    /// does not verify.
    pub fn fingerprint(&self) -> Result<String, Error> {
        let cert = self
            .cert
            .as_deref()
            .ok_or_else(|| Error::Certificate(format!("{} needs a cert", self.action.name())))?;
        Ok(crate::parse_certificate(cert)?.fingerprint().to_string())
    }

    /// The CJSON the signatures sign: the format tag, the epoch, the action
    /// and only the field the action uses (`fingerprint`, `groups` or
    /// `policy`).
    ///
    /// # Errors
    /// Returns an error when the field the action needs is missing or
    /// invalid.
    pub fn signed_body(&self) -> Result<Vec<u8>, Error> {
        let mut object = Map::new();
        object.insert("agm".to_string(), Value::from(STATEMENT_FORMAT));
        object.insert("epoch".to_string(), Value::from(self.epoch));
        object.insert("action".to_string(), Value::from(self.action.name()));
        match self.action {
            Action::Add | Action::Revoke => {
                object.insert("fingerprint".to_string(), Value::from(self.fingerprint()?));
            }
            Action::SetGroups => {
                object.insert("groups".to_string(), groups_value(self.needs_groups()?));
            }
            Action::SetPolicy => {
                object.insert("policy".to_string(), policy_value(self.needs_policy()?));
            }
        }
        Ok(cjson::to_cjson_vec(&Value::Object(object))?)
    }

    /// The statement as it goes into `volume.json`'s `trust` array.
    ///
    /// # Errors
    /// Returns an error when a certificate cannot be dearmored.
    pub fn to_value(&self) -> Result<Value, Error> {
        let mut object = Map::new();
        object.insert("epoch".to_string(), Value::from(self.epoch));
        object.insert("action".to_string(), Value::from(self.action.name()));
        if let Some(cert) = &self.cert {
            let (key, _) = SignedPublicKey::from_string(cert)
                .map_err(|error| Error::Certificate(format!("parsing: {error}")))?;
            let bytes = pgp::ser::Serialize::to_bytes(&key)
                .map_err(|error| Error::Certificate(format!("writing: {error}")))?;
            object.insert("cert".to_string(), Value::from(BASE64.encode(bytes)));
        }
        if let Some(groups) = &self.groups {
            object.insert("groups".to_string(), groups_value(groups));
        }
        if let Some(policy) = &self.policy {
            object.insert("policy".to_string(), policy_value(policy));
        }
        object.insert("sigs".to_string(), Value::from(BASE64.encode(&self.sigs)));
        Ok(Value::Object(object))
    }

    /// Parse one entry of `volume.json`'s `trust` array, strictly.
    ///
    /// # Errors
    /// Returns [`Error::Trust`] for an unknown or missing field, a field the
    /// action does not use, invalid base64, or a value out of its bounds.
    pub fn from_value(value: &Value) -> Result<Self, Error> {
        let invalid = |message: String| Error::Trust(format!("trust statement: {message}"));
        let Value::Object(object) = value else {
            return Err(invalid("not an object".to_string()));
        };
        if let Some(field) = object.keys().find(|key| !FIELDS.contains(&key.as_str())) {
            return Err(invalid(format!("unknown field {field:?}")));
        }
        let epoch = object
            .get("epoch")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("epoch must be a non-negative integer".to_string()))?;
        let action = Action::parse(
            object
                .get("action")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("action is missing".to_string()))?,
        )?;
        let decode = |name: &str, limit: usize| -> Result<Option<Vec<u8>>, Error> {
            let Some(value) = object.get(name) else {
                return Ok(None);
            };
            let text = value
                .as_str()
                .ok_or_else(|| invalid(format!("{name} must be a string")))?;
            if text.len() > limit / 3 * 4 + 4 {
                return Err(invalid(format!("{name} is larger than {limit} bytes")));
            }
            BASE64
                .decode(text)
                .map(Some)
                .map_err(|error| invalid(format!("{name}: {error}")))
        };
        let sigs = decode("sigs", crate::MAX_SIGNATURE)?
            .ok_or_else(|| invalid("sigs is missing".to_string()))?;
        let cert = match decode("cert", crate::MAX_CERTIFICATE)? {
            Some(bytes) => {
                let key = SignedPublicKey::from_bytes(bytes.as_slice())
                    .map_err(|error| Error::Certificate(format!("parsing: {error}")))?;
                Some(
                    key.to_armored_string(ArmorOptions::default())
                        .map_err(|error| Error::Certificate(format!("armoring: {error}")))?,
                )
            }
            None => None,
        };
        let groups = match object.get("groups") {
            Some(value) => {
                let mut document = Map::new();
                document.insert("agm".to_string(), Value::from(crate::policy::GROUPS_FORMAT));
                document.insert("groups".to_string(), value.clone());
                Some(Groups::from_json(&Value::Object(document).to_string())?)
            }
            None => None,
        };
        let policy = match object.get("policy") {
            Some(Value::Object(fields)) => {
                let mut document = fields.clone();
                document.insert("agm".to_string(), Value::from(crate::policy::POLICY_FORMAT));
                Some(Policy::from_json(&Value::Object(document).to_string())?)
            }
            Some(_) => return Err(invalid("policy must be an object".to_string())),
            None => None,
        };
        let statement = Self {
            epoch,
            action,
            cert,
            groups,
            policy,
            sigs,
        };
        let fits = match action {
            Action::Add | Action::Revoke => {
                statement.cert.is_some() && statement.groups.is_none() && statement.policy.is_none()
            }
            Action::SetGroups => {
                statement.groups.is_some() && statement.cert.is_none() && statement.policy.is_none()
            }
            Action::SetPolicy => {
                statement.policy.is_some() && statement.cert.is_none() && statement.groups.is_none()
            }
        };
        if !fits {
            return Err(invalid(format!(
                "{} takes exactly the field it changes",
                action.name()
            )));
        }
        Ok(statement)
    }

    fn needs_groups(&self) -> Result<&Groups, Error> {
        self.groups
            .as_ref()
            .ok_or_else(|| Error::Trust("set-groups needs groups".to_string()))
    }

    fn needs_policy(&self) -> Result<&Policy, Error> {
        self.policy
            .as_ref()
            .ok_or_else(|| Error::Trust("set-policy needs a policy".to_string()))
    }
}

/// The groups map without its format tag, as a statement carries it.
fn groups_value(groups: &Groups) -> Value {
    let map: Map<String, Value> = groups
        .groups
        .iter()
        .map(|(name, members)| {
            (
                name.clone(),
                Value::Array(members.iter().cloned().map(Value::String).collect()),
            )
        })
        .collect();
    Value::Object(map)
}

/// The policy without its format tag, as a statement carries it.
fn policy_value(policy: &Policy) -> Value {
    let mut value = policy.to_value();
    if let Value::Object(object) = &mut value {
        object.remove("agm");
    }
    value
}

/// The site's trust: signers, groups and policy, at the store's epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustState {
    /// The signers and the epoch.
    pub trust: TrustStore,
    /// The groups.
    pub groups: Groups,
    /// The policy.
    pub policy: Policy,
}

/// How far [`apply_chain`] got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Chain {
    /// Every statement is applied; `applied` of them in this run.
    Done {
        /// How many statements moved the epoch.
        applied: u64,
    },
    /// The chain waits at a `set-policy` that loosens the policy, until an
    /// operator accepts it.
    Waiting {
        /// How many statements moved the epoch before it.
        applied: u64,
        /// The waiting statement.
        statement: Box<Statement>,
    },
}

/// Apply `statements` to `state` in epoch order (protocol §9.3), stamping
/// added and revoked keys with `at`.
///
/// `accepted` is a loosening policy the operator confirmed: a `set-policy`
/// whose policy equals it applies; any other loosening one makes the chain
/// wait. On an error, `state` may hold the statements before the failing
/// one; callers keep it only on success.
///
/// # Errors
/// Returns [`Error::StatementInvalid`] for a gap in the epochs, a statement
/// whose signatures do not satisfy the policy in force, or one that cannot
/// apply (adding a signer already trusted, revoking an unknown one).
pub fn apply_chain(
    state: &mut TrustState,
    statements: &[Statement],
    at: &str,
    accepted: Option<&Policy>,
) -> Result<Chain, Error> {
    let mut ordered: Vec<&Statement> = statements.iter().collect();
    ordered.sort_by_key(|statement| statement.epoch);
    let mut applied = 0;
    for statement in ordered {
        let current = state.trust.epoch();
        if statement.epoch <= current {
            continue;
        }
        let invalid = |reason: String| Error::StatementInvalid {
            epoch: statement.epoch,
            reason,
        };
        if statement.epoch != current + 1 {
            return Err(invalid(format!("the store is at epoch {current}")));
        }
        let body = statement
            .signed_body()
            .map_err(|error| invalid(error.to_string()))?;
        verify_volume(
            &statement.sigs,
            &body,
            &state.trust,
            &state.groups,
            &state.policy,
            None,
        )
        .map_err(|error| invalid(error.to_string()))?;
        match statement.action {
            Action::Add => {
                let cert = statement.cert.as_deref().unwrap_or_default();
                let key =
                    TrustedKey::from_certificate(cert, &format!("epoch-{}", statement.epoch), at)
                        .map_err(|error| invalid(error.to_string()))?;
                state
                    .trust
                    .add(key)
                    .map_err(|error| invalid(error.to_string()))?;
            }
            Action::Revoke => {
                let fingerprint = statement
                    .fingerprint()
                    .map_err(|error| invalid(error.to_string()))?;
                state
                    .trust
                    .revoke(&fingerprint, at)
                    .map_err(|error| invalid(error.to_string()))?;
            }
            Action::SetGroups => {
                state.groups = statement
                    .needs_groups()
                    .map_err(|error| invalid(error.to_string()))?
                    .clone();
            }
            Action::SetPolicy => {
                let policy = statement
                    .needs_policy()
                    .map_err(|error| invalid(error.to_string()))?;
                if !is_at_least_as_strict(policy, &state.policy) && accepted != Some(policy) {
                    return Ok(Chain::Waiting {
                        applied,
                        statement: Box::new(statement.clone()),
                    });
                }
                state.policy = policy.clone();
            }
        }
        state.trust.set_epoch(statement.epoch);
        applied += 1;
    }
    Ok(Chain::Done { applied })
}

/// Whether every volume `new` accepts, `old` accepts too, whatever the
/// signatures and groups: each `accept` entry of `new` must imply one of
/// `old`.
///
/// An entry implies another when each clause of the other is implied by
/// one of its own clauses: at least as many signers, from the same group
/// (or any group when the other names none), with at least its algorithms.
/// The check is conservative: a policy it calls looser may not be, and an
/// operator then confirms it.
#[must_use]
pub fn is_at_least_as_strict(new: &Policy, old: &Policy) -> bool {
    new.accept.iter().all(|entry| {
        old.accept.iter().any(|old_entry| {
            old_entry
                .all
                .iter()
                .all(|wanted| entry.all.iter().any(|clause| implies(clause, wanted)))
        })
    })
}

fn implies(clause: &Clause, wanted: &Clause) -> bool {
    clause.signers >= wanted.signers
        && clause.algorithms.is_superset(&wanted.algorithms)
        && (wanted.group.is_none() || clause.group == wanted.group)
}

/// The statements of a volume's `trust` array.
///
/// # Errors
/// As [`Statement::from_value`], and for two statements at one epoch.
pub fn parse_statements(values: &[Value]) -> Result<Vec<Statement>, Error> {
    let mut seen = BTreeMap::new();
    for value in values {
        let statement = Statement::from_value(value)?;
        if seen.insert(statement.epoch, statement).is_some() {
            return Err(Error::Trust(
                "trust statement: two statements at one epoch".to_string(),
            ));
        }
    }
    Ok(seen.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SigningKey;

    const AT: &str = "2026-12-11T00:00:00Z";

    fn key(name: &str) -> SigningKey {
        SigningKey::generate(&format!("{name} <{name}@example.org>")).unwrap()
    }

    fn state_trusting(key: &SigningKey) -> TrustState {
        let mut trust = TrustStore::new();
        trust
            .add(
                TrustedKey::from_certificate(&key.certificate_armored().unwrap(), "boot", AT)
                    .unwrap(),
            )
            .unwrap();
        TrustState {
            trust,
            groups: Groups::default(),
            policy: Policy::default(),
        }
    }

    fn signed(mut statement: Statement, signers: &[&SigningKey]) -> Statement {
        let body = statement.signed_body().unwrap();
        for signer in signers {
            statement.sigs.extend(signer.sign_detached(&body).unwrap());
        }
        statement
    }

    fn add(epoch: u64, new: &SigningKey, signer: &SigningKey) -> Statement {
        let mut statement = Statement::new(epoch, Action::Add);
        statement.cert = Some(new.certificate_armored().unwrap());
        signed(statement, &[signer])
    }

    fn set_policy(epoch: u64, text: &str, signers: &[&SigningKey]) -> Statement {
        let mut statement = Statement::new(epoch, Action::SetPolicy);
        statement.policy = Some(
            Policy::from_json(&format!(r#"{{"agm":"trust-policy/1","accept":{text}}}"#)).unwrap(),
        );
        signed(statement, signers)
    }

    /// Through `volume.json`'s form and back.
    fn round_trip(statement: &Statement) -> Statement {
        let value = statement.to_value().unwrap();
        let text = cjson::to_cjson(&value).unwrap();
        Statement::from_value(&cjson::from_cjson(&text).unwrap()).unwrap()
    }

    #[test]
    fn a_rotation_takes_two_epochs_and_a_replay_does_nothing() {
        let (old, new) = (key("old"), key("new"));
        let mut state = state_trusting(&old);
        let first = round_trip(&add(1, &new, &old));
        let mut revoke = Statement::new(2, Action::Revoke);
        revoke.cert = Some(old.certificate_armored().unwrap());
        // Signed by the new key, which epoch 1 adds.
        let second = round_trip(&signed(revoke, &[&new]));
        // Out of order in the volume: applied in epoch order.
        let chain = apply_chain(&mut state, &[second.clone(), first.clone()], AT, None).unwrap();
        assert_eq!(chain, Chain::Done { applied: 2 });
        assert_eq!(state.trust.epoch(), 2);
        assert!(
            state
                .trust
                .get(&old.fingerprint())
                .unwrap()
                .revoked_at
                .is_some()
        );
        assert!(
            state
                .trust
                .get(&new.fingerprint())
                .unwrap()
                .revoked_at
                .is_none()
        );
        // Every later volume carries both again: nothing changes.
        let before = state.clone();
        let chain = apply_chain(&mut state, &[first, second], AT, None).unwrap();
        assert_eq!(chain, Chain::Done { applied: 0 });
        assert_eq!(state, before);
    }

    #[test]
    fn a_statement_needs_the_policy_in_force_and_the_next_epoch() {
        let (boot, stranger, other) = (key("boot"), key("stranger"), key("other"));
        let mut state = state_trusting(&boot);
        let error = apply_chain(&mut state, &[add(1, &other, &stranger)], AT, None).unwrap_err();
        assert!(
            matches!(error, Error::StatementInvalid { epoch: 1, .. }),
            "{error}"
        );
        let error = apply_chain(&mut state, &[add(2, &other, &boot)], AT, None).unwrap_err();
        assert!(error.to_string().contains("at epoch 0"), "{error}");
        // A statement altered after signing fails.
        let mut altered = add(1, &other, &boot);
        altered.cert = Some(stranger.certificate_armored().unwrap());
        assert!(apply_chain(&mut state, &[altered], AT, None).is_err());
        assert_eq!(state.trust.epoch(), 0);
    }

    #[test]
    fn under_a_two_person_policy_one_key_cannot_add_a_signer() {
        let (a, b, rogue) = (key("a"), key("b"), key("rogue"));
        let mut state = state_trusting(&a);
        state
            .trust
            .add(TrustedKey::from_certificate(&b.certificate_armored().unwrap(), "b", AT).unwrap())
            .unwrap();
        state.policy = Policy::from_json(
            r#"{"agm":"trust-policy/1","accept":[{"all":[{"signers":2,"algorithms":[30]}]}]}"#,
        )
        .unwrap();
        assert!(apply_chain(&mut state, &[add(1, &rogue, &a)], AT, None).is_err());
        let mut both = Statement::new(1, Action::Add);
        both.cert = Some(rogue.certificate_armored().unwrap());
        let both = signed(both, &[&a, &b]);
        assert_eq!(
            apply_chain(&mut state, &[both], AT, None).unwrap(),
            Chain::Done { applied: 1 }
        );
    }

    #[test]
    fn tightening_is_immediate_and_loosening_waits_for_the_operator() {
        let (a, b) = (key("a"), key("b"));
        let mut state = state_trusting(&a);
        let two = set_policy(1, r#"[{"all":[{"signers":2,"algorithms":[30]}]}]"#, &[&a]);
        assert_eq!(
            apply_chain(&mut state, &[round_trip(&two)], AT, None).unwrap(),
            Chain::Done { applied: 1 }
        );
        state
            .trust
            .add(TrustedKey::from_certificate(&b.certificate_armored().unwrap(), "b", AT).unwrap())
            .unwrap();
        let one = set_policy(
            2,
            r#"[{"all":[{"signers":1,"algorithms":[30]}]}]"#,
            &[&a, &b],
        );
        let chain = apply_chain(&mut state, &[two.clone(), one.clone()], AT, None).unwrap();
        let Chain::Waiting {
            applied: 0,
            statement,
        } = chain
        else {
            panic!("{chain:?}");
        };
        assert_eq!(statement.epoch, 2);
        assert_eq!(state.trust.epoch(), 1);
        let accepted = one.policy.clone();
        assert_eq!(
            apply_chain(&mut state, &[two, one], AT, accepted.as_ref()).unwrap(),
            Chain::Done { applied: 1 }
        );
        assert_eq!(state.policy, Policy::default());
    }

    #[test]
    fn set_groups_replaces_the_groups() {
        let a = key("a");
        let mut state = state_trusting(&a);
        let mut statement = Statement::new(1, Action::SetGroups);
        statement.groups = Some(
            Groups::from_json(&format!(
                r#"{{"agm":"trust-groups/1","groups":{{"build":["{}"]}}}}"#,
                a.fingerprint()
            ))
            .unwrap(),
        );
        let statement = round_trip(&signed(statement, &[&a]));
        apply_chain(&mut state, &[statement], AT, None).unwrap();
        assert!(state.groups.contains("build", &a.fingerprint()));
    }

    #[test]
    fn strictness_is_checked_clause_by_clause() {
        let policy = |text: &str| {
            Policy::from_json(&format!(r#"{{"agm":"trust-policy/1","accept":{text}}}"#)).unwrap()
        };
        let one = policy(r#"[{"all":[{"signers":1,"algorithms":[30]}]}]"#);
        let two = policy(r#"[{"all":[{"signers":2,"algorithms":[30]}]}]"#);
        let hedge = policy(r#"[{"all":[{"signers":1,"algorithms":[30,32]}]}]"#);
        let group = policy(r#"[{"all":[{"group":"build","signers":1,"algorithms":[30]}]}]"#);
        let either = policy(
            r#"[{"all":[{"signers":2,"algorithms":[30]}]},{"all":[{"signers":1,"algorithms":[32]}]}]"#,
        );
        assert!(is_at_least_as_strict(&two, &one));
        assert!(is_at_least_as_strict(&hedge, &one));
        assert!(is_at_least_as_strict(&group, &one));
        assert!(!is_at_least_as_strict(&one, &two));
        assert!(!is_at_least_as_strict(&one, &group));
        assert!(
            !is_at_least_as_strict(&either, &one),
            "an entry with algorithm 32 alone"
        );
        assert!(is_at_least_as_strict(&one, &one));
    }

    #[test]
    fn statements_are_parsed_strictly() {
        let a = key("a");
        let good = add(1, &a, &a).to_value().unwrap();
        let mut extra = good.clone();
        extra["groups"] = serde_json::json!({});
        assert!(Statement::from_value(&extra).is_err(), "add with groups");
        let mut unknown = good.clone();
        unknown["note"] = Value::from("x");
        assert!(Statement::from_value(&unknown).is_err());
        let mut no_sigs = good.clone();
        no_sigs.as_object_mut().unwrap().remove("sigs");
        assert!(Statement::from_value(&no_sigs).is_err());
        assert!(
            parse_statements(&[good.clone(), good]).is_err(),
            "two at one epoch"
        );
    }
}
