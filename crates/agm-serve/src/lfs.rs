//! The Git LFS batch API, for downloads only (protocol §12, DESIGN §8.3).
//!
//! A client names the objects it wants, and each answer says where one is:
//! at its own path in the snapshot, `<repo>.git/info/lfs/objects/<oid>`, as
//! any file. What is not there is an error of that object alone, so the
//! client still gets the others.

use agm_core::store::Hash;
use agm_src_git::lfs::{
    Action, Actions, BatchAnswer, BatchObject, BatchRequest, BatchResponse, OBJECTS, ObjectError,
};

use crate::http::{Blocked, RequestLog};
use crate::{Error, Lookup, Response};

/// The largest request: about ten thousand objects, where git-lfs names a
/// hundred at a time.
pub(crate) const MAX_REQUEST: usize = 1 << 20;

/// Answer the batch request `body` for `repo`, whose URL the client reached
/// at `authority` (a host, and a port if it is not the usual one): the
/// status and the JSON.
///
/// An object that a scanner removed goes to the blocked log, and one that
/// is not mirrored to the wishlist, as a request for its path would.
///
/// # Errors
/// Returns an error when the store or a tree node is unusable.
pub(crate) fn batch(
    view: &dyn Lookup,
    repo: &str,
    authority: &str,
    body: &[u8],
    log: &dyn RequestLog,
) -> Result<(u16, Vec<u8>), Error> {
    let Ok(request) = serde_json::from_slice::<BatchRequest>(body) else {
        return Ok((422, message("not a request of the LFS batch API")));
    };
    if request.operation != "download" {
        return Ok((403, message("this mirror is read-only")));
    }
    if request.hash_algo.is_some_and(|name| name != "sha256") {
        return Ok((409, message("the objects here are named by SHA-256")));
    }
    let known = request.transfers.is_empty() || request.transfers.iter().any(|t| t == "basic");
    if !known {
        return Ok((422, message("the only transfer here is `basic`")));
    }
    let objects = request
        .objects
        .into_iter()
        .map(|object| answer(view, repo, authority, object, log))
        .collect::<Result<_, _>>()?;
    let response = BatchResponse {
        transfer: Some("basic".to_string()),
        objects,
    };
    Ok((200, json(&response)))
}

/// The answer for one object.
fn answer(
    view: &dyn Lookup,
    repo: &str,
    authority: &str,
    object: BatchObject,
    log: &dyn RequestLog,
) -> Result<BatchAnswer, Error> {
    let refuse = |object: BatchObject, code, message: &str| BatchAnswer {
        oid: object.oid,
        size: object.size,
        actions: None,
        error: Some(ObjectError {
            code,
            message: message.to_string(),
        }),
    };
    // The oid becomes part of a path.
    if Hash::from_hex(&object.oid).is_err() {
        return Ok(refuse(object, 422, "not a SHA-256"));
    }
    let (host, name) = repo.split_once('/').unwrap_or((repo, ""));
    let path = format!("/{name}.git{OBJECTS}{}", object.oid);
    Ok(match view.lookup(host, &path)? {
        Response::File { size, .. } => BatchAnswer {
            oid: object.oid,
            size,
            actions: Some(Actions {
                download: Some(Action {
                    href: format!("https://{authority}{path}"),
                    header: None,
                }),
            }),
            error: None,
        },
        Response::Gone(hash) => {
            log.blocked(host, &path, Blocked::Hole(hash));
            refuse(object, 404, "blocked in transfer")
        }
        _ => {
            log.wish(host, &path);
            refuse(object, 404, "this object is not mirrored")
        }
    })
}

/// An error of a whole request.
pub(crate) fn message(text: &str) -> Vec<u8> {
    #[derive(serde::Serialize)]
    struct Message<'a> {
        message: &'a str,
    }
    json(&Message { message: text })
}

/// `value` as JSON.
fn json(value: &impl serde::Serialize) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The object it has, the one a scanner removed, and nothing else.
    struct View(Hash, Hash);

    impl Lookup for View {
        fn lookup(&self, host: &str, path: &str) -> Result<Response, Error> {
            assert_eq!(host, "github.com");
            let oid = path.strip_prefix("/o/r.git/info/lfs/objects/").unwrap();
            let oid = Hash::from_hex(oid).unwrap();
            Ok(if oid == self.0 {
                Response::File {
                    hash: oid,
                    size: 7,
                    content_type: None,
                    last_modified: None,
                }
            } else if oid == self.1 {
                Response::Gone(oid)
            } else {
                Response::NotFound
            })
        }

        fn open_range(
            &self,
            _: Hash,
            _: u64,
            _: u64,
        ) -> Result<std::io::Take<agm_core::store::BlobReader>, Error> {
            unreachable!("only looked up")
        }
    }

    #[derive(Default)]
    struct Log(Mutex<Vec<String>>);

    impl RequestLog for Log {
        fn wish(&self, host: &str, path: &str) {
            self.0.lock().unwrap().push(format!("wish {host}{path}"));
        }

        fn blocked(&self, host: &str, path: &str, why: Blocked) {
            self.0
                .lock()
                .unwrap()
                .push(format!("blocked {host}{path} {why}"));
        }
    }

    #[test]
    fn each_object_has_its_own_answer() {
        let (here, hole, other) = (Hash::of(b"a"), Hash::of(b"b"), Hash::of(b"c"));
        let view = View(here, hole);
        let log = Log::default();
        let ask = |body: &str| {
            let (status, json) = batch(
                &view,
                "github.com/o/r",
                "github.com:8443",
                body.as_bytes(),
                &log,
            )
            .unwrap();
            (status, String::from_utf8(json).unwrap())
        };
        let objects = format!(
            r#"[{{"oid":"{here}","size":7}},{{"oid":"{hole}","size":8}},{{"oid":"{other}","size":9}},{{"oid":"../x","size":1}}]"#
        );
        // `ref` and whatever else a client adds is ignored.
        let (status, json) = ask(&format!(
            r#"{{"operation":"download","ref":{{"name":"refs/heads/main"}},"objects":{objects}}}"#
        ));
        assert_eq!(status, 200);
        assert_eq!(
            json,
            format!(
                r#"{{"transfer":"basic","objects":[{{"oid":"{here}","size":7,"actions":{{"download":{{"href":"https://github.com:8443/o/r.git/info/lfs/objects/{here}"}}}}}},{{"oid":"{hole}","size":8,"error":{{"code":404,"message":"blocked in transfer"}}}},{{"oid":"{other}","size":9,"error":{{"code":404,"message":"this object is not mirrored"}}}},{{"oid":"../x","size":1,"error":{{"code":422,"message":"not a SHA-256"}}}}]}}"#
            )
        );
        let path = "github.com/o/r.git/info/lfs/objects";
        let logged = log.0.lock().unwrap().clone();
        assert!(logged[0].starts_with(&format!("blocked {path}/{hole} ")));
        assert_eq!(logged[1..], [format!("wish {path}/{other}")]);

        for (body, expected) in [
            (r#"{"operation":"upload","objects":[]}"#, 403),
            (
                r#"{"operation":"download","hash_algo":"sha512","objects":[]}"#,
                409,
            ),
            (
                r#"{"operation":"download","transfers":["tus"],"objects":[]}"#,
                422,
            ),
            ("{}", 422),
        ] {
            let (status, json) = ask(body);
            assert_eq!(status, expected, "{body}");
            assert!(json.starts_with(r#"{"message":"#), "{json}");
        }
    }
}
