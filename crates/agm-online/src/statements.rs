//! Trust statements online (protocol §9.3): `<online>/trust-statements.json`
//! lists every statement since epoch 1. `agm statement add` appends an
//! unsigned one at the next epoch, `agm statement sign` adds a signature
//! to it, and `agm export` carries the statements up to the first unsigned
//! one; a site applies them offline.

use std::fs;
use std::path::{Path, PathBuf};

use agm_sign::{SigningKey, Statement};
use serde_json::{Map, Value};

use crate::Error;

/// The statement list in the online directory.
const STATEMENTS_FILE: &str = "trust-statements.json";

/// The format tag of the statement list.
const STATEMENTS_FORMAT: &str = "trust-statements/1";

fn statements_path(online_dir: &Path) -> PathBuf {
    online_dir.join(STATEMENTS_FILE)
}

/// Every statement of the online directory, by epoch.
///
/// # Errors
/// Returns an error when the list cannot be read or parsed.
pub fn statements(online_dir: &Path) -> Result<Vec<Statement>, Error> {
    let path = statements_path(online_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    let (Some(STATEMENTS_FORMAT), Some(Value::Array(items)), 2) = (
        value.get("agm").and_then(Value::as_str),
        value.get("statements"),
        value.as_object().map_or(0, Map::len),
    ) else {
        return Err(Error::state(
            path.display().to_string(),
            format!("not a {STATEMENTS_FORMAT} list"),
        ));
    };
    let list = agm_sign::parse_statements(items)
        .map_err(|error| Error::state(path.display().to_string(), error))?;
    for (index, statement) in list.iter().enumerate() {
        if statement.epoch != index as u64 + 1 {
            return Err(Error::state(
                path.display().to_string(),
                format!("the epochs must run 1, 2, …; found {}", statement.epoch),
            ));
        }
    }
    Ok(list)
}

fn save_statements(online_dir: &Path, list: &[Statement]) -> Result<(), Error> {
    let items = list
        .iter()
        .map(Statement::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| Error::Statement(error.to_string()))?;
    let mut object = Map::new();
    object.insert("agm".to_string(), Value::from(STATEMENTS_FORMAT));
    object.insert("statements".to_string(), Value::Array(items));
    let mut text = serde_json::to_string_pretty(&Value::Object(object))
        .map_err(|error| Error::Statement(error.to_string()))?;
    text.push('\n');
    let path = statements_path(online_dir);
    agm_core::fsio::write_atomic(&path, text.as_bytes())
        .map_err(|error| Error::io(format!("writing {}", path.display()), error))
}

/// Append an unsigned statement at the next epoch, and return it.
///
/// # Errors
/// Returns an error when the previous statement is not
/// signed yet, or the statement is incomplete.
pub fn add(online_dir: &Path, mut statement: Statement) -> Result<Statement, Error> {
    let mut list = statements(online_dir)?;
    if list.last().is_some_and(|last| last.sigs.is_empty()) {
        return Err(Error::Statement(
            "the last statement is not signed yet; `agm statement sign` it first".to_string(),
        ));
    }
    statement.epoch = list.len() as u64 + 1;
    statement.sigs.clear();
    statement
        .signed_body()
        .map_err(|error| Error::Statement(error.to_string()))?;
    list.push(statement.clone());
    save_statements(online_dir, &list)?;
    Ok(statement)
}

/// Sign the statement at `epoch` with `key`, once per key.
///
/// # Errors
/// Returns an error when there is no such statement, the key
/// signed it already, or the signature file would grow past its bound.
pub fn sign(online_dir: &Path, epoch: u64, key: &SigningKey) -> Result<(), Error> {
    let mut list = statements(online_dir)?;
    let statement = list
        .iter_mut()
        .find(|statement| statement.epoch == epoch)
        .ok_or_else(|| Error::Statement(format!("no statement at epoch {epoch}")))?;
    let body = statement
        .signed_body()
        .map_err(|error| Error::Statement(error.to_string()))?;
    if !statement.sigs.is_empty() {
        let certificate = key
            .certificate_armored()
            .map_err(|error| Error::Statement(error.to_string()))?;
        match agm_sign::verify_detached(&statement.sigs, &body, &certificate, &[]) {
            Ok(_) => {
                return Err(Error::Statement(format!(
                    "{} signed it already",
                    key.fingerprint()
                )));
            }
            Err(agm_sign::Error::NotSignedByCertificate) => {}
            Err(error) => return Err(Error::Statement(error.to_string())),
        }
    }
    statement.sigs.extend(
        key.sign_detached(&body)
            .map_err(|error| Error::Statement(error.to_string()))?,
    );
    if statement.sigs.len() > agm_sign::MAX_SIGNATURE {
        return Err(Error::Statement(format!(
            "the signatures would exceed {} bytes",
            agm_sign::MAX_SIGNATURE
        )));
    }
    save_statements(online_dir, &list)
}

/// What a volume carries: the statements up to the first unsigned one, as
/// `volume.json` values.
///
/// # Errors
/// Returns an error when the list cannot be read.
pub fn carried(online_dir: &Path) -> Result<Vec<Value>, Error> {
    statements(online_dir)?
        .iter()
        .take_while(|statement| !statement.sigs.is_empty())
        .map(|statement| {
            statement
                .to_value()
                .map_err(|error| Error::Statement(error.to_string()))
        })
        .collect()
}
