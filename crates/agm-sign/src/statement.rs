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

use std::collections::{BTreeMap, BTreeSet};

use agm_core::cjson;
use agm_core::trust::StatementDoc;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use pgp::composed::{ArmorOptions, Deserializable, SignedPublicKey};
use pgp::types::KeyDetails;
use serde::Serialize;

use crate::policy::{Accept, Clause, Groups, Policy};
use crate::{Error, TrustStore, TrustedKey, verify_volume};

/// The format tag of a statement's signed body.
pub const STATEMENT_FORMAT: &str = "trust-statement/1";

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
        let mut body = Body {
            agm: STATEMENT_FORMAT,
            epoch: self.epoch,
            action: self.action.name(),
            fingerprint: None,
            groups: None,
            policy: None,
        };
        match self.action {
            Action::Add | Action::Revoke => body.fingerprint = Some(self.fingerprint()?),
            Action::SetGroups => body.groups = Some(&self.needs_groups()?.groups),
            Action::SetPolicy => {
                body.policy = Some(PolicyBody {
                    accept: &self.needs_policy()?.accept,
                });
            }
        }
        Ok(cjson::to_vec(&body)?)
    }

    /// The statement as a volume's `trust` list holds it (protocol §9.3).
    ///
    /// # Errors
    /// Returns [`Error::Certificate`] for a certificate that does not parse.
    pub fn to_doc(&self) -> Result<StatementDoc, Error> {
        let cert = match &self.cert {
            Some(cert) => {
                let (key, _) = SignedPublicKey::from_string(cert)
                    .map_err(|error| Error::Certificate(format!("parsing: {error}")))?;
                let bytes = pgp::ser::Serialize::to_bytes(&key)
                    .map_err(|error| Error::Certificate(format!("writing: {error}")))?;
                Some(BASE64.encode(bytes))
            }
            None => None,
        };
        Ok(StatementDoc {
            epoch: self.epoch,
            action: self.action.name().to_string(),
            cert,
            groups: self.groups.as_ref().map(|groups| {
                groups
                    .groups
                    .iter()
                    .map(|(name, members)| (name.clone(), members.iter().cloned().collect()))
                    .collect()
            }),
            policy: self
                .policy
                .as_ref()
                .map(|policy| agm_core::trust::PolicyBody {
                    accept: policy.accept.clone(),
                }),
            sigs: BASE64.encode(&self.sigs),
        })
    }

    /// A statement of a volume's `trust` list, checked.
    ///
    /// # Errors
    /// Returns [`Error::Trust`] for an unknown action, a field the action
    /// does not take, bad base64, and [`Error::Certificate`] for a
    /// certificate that does not parse.
    pub fn from_doc(doc: &StatementDoc) -> Result<Self, Error> {
        let invalid = |message: String| Error::Trust(format!("trust statement: {message}"));
        let action = Action::parse(&doc.action)?;
        let decode = |name: &str, text: &str, limit: usize| -> Result<Vec<u8>, Error> {
            if text.len() > limit / 3 * 4 + 4 {
                return Err(invalid(format!("{name} is larger than {limit} bytes")));
            }
            BASE64
                .decode(text)
                .map_err(|error| invalid(format!("{name}: {error}")))
        };
        let sigs = decode("sigs", &doc.sigs, crate::MAX_SIGNATURE)?;
        let cert = match &doc.cert {
            Some(text) => {
                let bytes = decode("cert", text, crate::MAX_CERTIFICATE)?;
                let key = SignedPublicKey::from_bytes(bytes.as_slice())
                    .map_err(|error| Error::Certificate(format!("parsing: {error}")))?;
                Some(
                    key.to_armored_string(ArmorOptions::default())
                        .map_err(|error| Error::Certificate(format!("armoring: {error}")))?,
                )
            }
            None => None,
        };
        let groups = match &doc.groups {
            Some(groups) => Some(Groups::from_members(groups.clone())?),
            None => None,
        };
        let policy = match &doc.policy {
            Some(body) => {
                let policy = Policy {
                    accept: body.accept.clone(),
                };
                policy.validate()?;
                Some(policy)
            }
            None => None,
        };
        let epoch = doc.epoch;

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

/// The body a statement's signatures cover (protocol §9.3): `agm`,
/// `epoch`, `action`, then the one field the action uses.
#[derive(Serialize)]
struct Body<'a> {
    agm: &'static str,
    epoch: u64,
    action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    groups: Option<&'a BTreeMap<String, BTreeSet<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    policy: Option<PolicyBody<'a>>,
}

/// A policy inside a statement's body: its `accept`, without `agm`.
#[derive(Serialize)]
struct PolicyBody<'a> {
    accept: &'a [Accept],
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
/// As [`Statement::from_doc`], and for two statements at one epoch.
pub fn parse_statements(docs: &[StatementDoc]) -> Result<Vec<Statement>, Error> {
    let mut seen = BTreeMap::new();
    for doc in docs {
        let statement = Statement::from_doc(doc)?;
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
        let text = cjson::to_string(&statement.to_doc().unwrap()).unwrap();
        Statement::from_doc(&cjson::from_reader(text.as_bytes()).unwrap()).unwrap()
    }

    /// A statement's signed body and its own fields, in the order of
    /// protocol §9.3: the body `agm`, `epoch`, `action`, then the one field
    /// its action uses; the statement `epoch`, `action`, its field, `sigs`.
    #[test]
    fn a_statement_is_written_in_its_declared_order() {
        let mut statement = Statement::new(3, Action::SetGroups);
        statement.groups = Some(
            Groups::from_members(BTreeMap::from([(
                "build".to_string(),
                vec!["ab".repeat(32)],
            )]))
            .unwrap(),
        );
        let fp = "ab".repeat(32);
        assert_eq!(
            String::from_utf8(statement.signed_body().unwrap()).unwrap(),
            format!(
                r#"{{"agm":"trust-statement/1","epoch":3,"action":"set-groups","groups":{{"build":["{fp}"]}}}}"#
            )
        );
        assert_eq!(
            cjson::to_string(&statement.to_doc().unwrap()).unwrap(),
            format!(
                r#"{{"epoch":3,"action":"set-groups","groups":{{"build":["{fp}"]}},"sigs":""}}"#
            )
        );
        let mut policy = Statement::new(4, Action::SetPolicy);
        policy.policy = Some(Policy::default());
        assert_eq!(
            String::from_utf8(policy.signed_body().unwrap()).unwrap(),
            r#"{"agm":"trust-statement/1","epoch":4,"action":"set-policy","policy":{"accept":[{"all":[{"signers":1,"algorithms":[30]}]}]}}"#
        );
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
        let good = add(1, &a, &a).to_doc().unwrap();
        let mut extra = good.clone();
        extra.groups = Some(BTreeMap::new());
        assert!(Statement::from_doc(&extra).is_err(), "add with groups");
        let text = cjson::to_string(&good).unwrap();
        let read = |text: &str| cjson::from_reader::<_, StatementDoc>(text.as_bytes());
        assert!(read(&text.replace("\"sigs\"", "\"note\":\"x\",\"sigs\"")).is_err());
        let no_sigs = text.replace(&format!(",\"sigs\":\"{}\"", good.sigs), "");
        assert!(read(&no_sigs).is_err(), "{no_sigs}");
        assert!(
            parse_statements(&[good.clone(), good]).is_err(),
            "two at one epoch"
        );
    }
}
