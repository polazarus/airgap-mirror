//! The Git LFS batch API, for downloads only (protocol §12, DESIGN §8.3).
//!
//! A client names the objects it wants, and each answer says where one is:
//! at its own path in the snapshot, `<server>/objects/<oid>`, as any file.
//! The server is the repo's own, `<repo>.git/info/lfs`, or another that its
//! `.lfsconfig` names (G11), which the site knows by its objects alone. What is not there is an error of that object alone, so the
//! client still gets the others.

use agm_core::store::Hash;
use agm_src_git::lfs::{
    Action, Actions, BatchAnswer, BatchObject, BatchRequest, BatchResponse, ObjectError,
    object_path,
};

use crate::http::{Blocked, RequestLog};
use crate::{Error, Lookup, Response};

/// The largest request: about ten thousand objects, where git-lfs names a
/// hundred at a time.
pub(crate) const MAX_REQUEST: usize = 1 << 20;

/// The LFS server a batch request is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Servers {
    /// Its names, `<host>[/<path>]`, in the order to look: that of the
    /// mirrored repo it belongs to, and the one the client used.
    pub(crate) names: Vec<String>,
    /// What to put on the wishlist when no mirrored repo has that server
    /// and none of the objects is here: the path of what is missing.
    pub(crate) unknown: Option<String>,
}

/// Answer the batch request `body` for one of `servers`, which the client
/// reached at `authority` (a host, and a port if it is not the usual one):
/// the status and the JSON.
///
/// An object that a scanner removed goes to the blocked log, and one that
/// is not mirrored to the wishlist, as a request for its path would.
///
/// # Errors
/// Returns an error when the store or a tree node is unusable.
pub(crate) fn batch(
    view: &dyn Lookup,
    servers: &Servers,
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
    let mut found = Vec::with_capacity(request.objects.len());
    for object in &request.objects {
        found.push(find(view, servers, object)?);
    }
    let host = servers
        .names
        .first()
        .and_then(|name| name.split('/').next());
    let host = host.unwrap_or_default();
    if let Some(unknown) = &servers.unknown
        && !found
            .iter()
            .any(|found| matches!(found, Found::Here { .. } | Found::Hole { .. }))
    {
        log.wish(host, unknown);
        return Ok((404, message("no LFS server here is mirrored")));
    }
    let objects = request
        .objects
        .into_iter()
        .zip(found)
        .map(|(object, found)| answer(authority, host, object, found, log))
        .collect();
    let response = BatchResponse {
        transfer: Some("basic".to_string()),
        objects,
    };
    Ok((200, json(&response)))
}

/// Where an object is.
enum Found {
    Here { path: String, size: u64 },
    Hole { path: String, hash: Hash },
    Nowhere { path: String },
    NoOid,
}

/// Look for `object`, by each name of its server. The paths are URL paths.
fn find(view: &dyn Lookup, servers: &Servers, object: &BatchObject) -> Result<Found, Error> {
    // The oid becomes part of a path.
    let Ok(oid) = Hash::from_hex(&object.oid) else {
        return Ok(Found::NoOid);
    };
    let mut first = None;
    for server in &servers.names {
        let full = object_path(server, &oid);
        let (host, path) = full.split_once('/').unwrap_or((&full, ""));
        let path = format!("/{path}");
        match view.lookup(host, &path)? {
            Response::File { size, .. } => return Ok(Found::Here { path, size }),
            Response::Gone(hash) => return Ok(Found::Hole { path, hash }),
            _ => {
                first.get_or_insert(path);
            }
        }
    }
    Ok(Found::Nowhere {
        path: first.unwrap_or_default(),
    })
}

/// The answer for one object of a server on `host`.
fn answer(
    authority: &str,
    host: &str,
    object: BatchObject,
    found: Found,
    log: &dyn RequestLog,
) -> BatchAnswer {
    let (code, message) = match found {
        Found::Here { path, size } => {
            return BatchAnswer {
                oid: object.oid,
                size,
                actions: Some(Actions {
                    download: Some(Action {
                        href: format!("https://{authority}{path}"),
                        header: None,
                    }),
                }),
                error: None,
            };
        }
        Found::Hole { path, hash } => {
            log.blocked(host, &path, Blocked::Hole(hash));
            (404, "blocked in transfer")
        }
        Found::Nowhere { path } => {
            log.wish(host, &path);
            (404, "this object is not mirrored")
        }
        Found::NoOid => (422, "not a SHA-256"),
    };
    BatchAnswer {
        oid: object.oid,
        size: object.size,
        actions: None,
        error: Some(ObjectError {
            code,
            message: message.to_string(),
        }),
    }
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
        let own = Servers {
            names: vec!["github.com/o/r.git/info/lfs".to_string()],
            unknown: None,
        };
        let ask = |body: &str| {
            let (status, json) =
                batch(&view, &own, "github.com:8443", body.as_bytes(), &log).unwrap();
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

    #[test]
    fn a_server_is_known_by_its_objects() {
        let (here, other) = (Hash::of(b"a"), Hash::of(b"c"));
        let view = View(here, Hash::of(b"b"));
        let servers = Servers {
            names: vec!["github.com/o/r.git/info/lfs".to_string()],
            unknown: Some("/o/r".to_string()),
        };
        let log = Log::default();
        let ask = |oids: &[Hash]| {
            let objects: Vec<String> = oids
                .iter()
                .map(|oid| format!(r#"{{"oid":"{oid}","size":7}}"#))
                .collect();
            let body = format!(
                r#"{{"operation":"download","objects":[{}]}}"#,
                objects.join(",")
            );
            batch(&view, &servers, "github.com", body.as_bytes(), &log)
                .unwrap()
                .0
        };
        assert_eq!(ask(&[other]), 404);
        assert_eq!(*log.0.lock().unwrap(), ["wish github.com/o/r"]);
        assert_eq!(ask(&[other, here]), 200);
    }
}
