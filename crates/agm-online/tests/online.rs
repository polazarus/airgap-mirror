//! The online side through its public API alone (R58): an online
//! directory is synced from a fake upstream, planned and exported, as the
//! `agm` binary drives it, and each failure comes back as a typed error.

use std::collections::BTreeMap;
use std::fs;
use std::io;

use agm_online::release::{ExportKind, export, plan};
use agm_online::sync::sync;
use agm_online::{Engine, Error, Online};
use agm_src_http::{BoxBody, FetchError, FetchSpec, Fetcher, Headers, ReadBody};

/// The time every step runs at.
const TIME: &str = "2026-12-16T00:00:00Z";

/// An upstream that serves a body per URL and `404` for the rest.
struct Upstream(BTreeMap<String, Vec<u8>>);

impl Fetcher for Upstream {
    fn get(
        &self,
        spec: &FetchSpec,
    ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
        let body = self.0.get(&spec.url).cloned();
        let headers = Headers {
            etag: None,
            last_modified: None,
            content_length: body.as_ref().map(|body| body.len() as u64),
            range_start: None,
            status: if body.is_some() { 200 } else { 404 },
            extra: BTreeMap::default(),
        };
        std::future::ready(Ok((
            headers,
            Box::pin(ReadBody(io::Cursor::new(body.unwrap_or_default()))) as BoxBody<'_>,
        )))
    }
}

/// An online directory with one `http` repository of two files and a
/// weekly channel.
fn online(dir: &agm_testutil::TestDir) -> Online {
    fs::write(
        dir.join("agm.toml"),
        "[repository.tools]\nkind = \"http\"\n\
         urls = [\"https://example.org/a.tar.gz\", \"https://example.org/b.tar.gz\"]\n\n\
         [channel.weekly]\ncadence = \"weekly\"\noverlap = 2\nseed = \"quarterly\"\n",
    )
    .unwrap();
    Online::open(dir).unwrap()
}

#[test]
fn sync_plan_and_export_run_through_the_library() {
    let dir = agm_testutil::TestDir::new("online-lib");
    let online = online(&dir);
    let upstream = Upstream(BTreeMap::from([
        (
            "https://example.org/a.tar.gz".to_string(),
            b"first".to_vec(),
        ),
        (
            "https://example.org/b.tar.gz".to_string(),
            b"second".to_vec(),
        ),
    ]));

    let report = sync(
        &online,
        TIME.parse().unwrap(),
        &Engine::new(upstream).unwrap(),
    )
    .unwrap();
    assert_eq!((report.fetched, report.failed.len()), (2, 0));

    let lines = plan(&online, TIME).unwrap();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("tools: #1 "), "{lines:?}");

    let to = dir.join("out");
    let channel = ExportKind::Channel("weekly".to_string());
    let volumes = export(&online, &channel, &to, TIME, 0).unwrap();
    assert_eq!(volumes.len(), 1);
    let transitions = &volumes[0].manifest.transitions;
    assert_eq!(transitions.len(), 1);
    assert_eq!(transitions[0].repository, "tools");
    assert_eq!(transitions[0].result.seq, 1);
    assert!(volumes[0].path.join("volume.json").is_file());

    // Nothing changed since: the next release is refused, as an export
    // error the caller can tell from the others.
    let again = export(&online, &channel, &to, TIME, 0).unwrap_err();
    assert!(
        matches!(&again, Error::Export(message)
        if message.contains("nothing changed")),
        "{again:?}"
    );
}

#[test]
fn failures_are_typed() {
    let dir = agm_testutil::TestDir::new("online-lib-errors");

    // No configuration: an I/O error naming the file.
    let missing = Online::open(&dir).err().unwrap();
    assert!(
        matches!(&missing, Error::Io { what, .. } if what.contains("agm.toml")),
        "{missing:?}"
    );

    // An unknown field: a configuration error.
    fs::write(
        dir.join("agm.toml"),
        "[repository.tools]\nkind = \"http\"\nurls = []\ncolour = 1\n",
    )
    .unwrap();
    let bad = Online::open(&dir).err().unwrap();
    assert!(matches!(bad, Error::Config(_)), "{bad:?}");

    // A URL upstream does not serve: the sync goes on and reports it,
    // and a plan of nothing fetched leaves the repository out.
    let online = online(&dir);
    let upstream = Upstream(BTreeMap::new());
    let report = sync(
        &online,
        TIME.parse().unwrap(),
        &Engine::new(upstream).unwrap(),
    )
    .unwrap();
    assert_eq!(report.failed.len(), 2, "{:?}", report.failed);
    assert!(report.failed[0].contains("404"), "{:?}", report.failed);

    // An unknown channel.
    let unknown = export(
        &online,
        &ExportKind::Channel("daily".to_string()),
        &dir.join("out"),
        TIME,
        0,
    )
    .unwrap_err();
    assert!(matches!(unknown, Error::Config(_)), "{unknown:?}");
}
