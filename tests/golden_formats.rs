//! Golden tests for every format that crosses the air gap
//! (AGENTS.md "Tests"; DESIGN §11.3 phase 1a: "golden tests for every binary
//! and JSON format against the spec").
//!
//! Each test names the section of `docs/protocol.md` it pins and compares a
//! fixed input with the exact bytes the spec prescribes. The expected bytes
//! were derived from the spec, not from the implementation, so an edit that
//! changes a format shows up here as a mismatch rather than as a silently
//! updated golden value.

use std::collections::BTreeMap;

use agm_core::cjson;
use agm_core::have::{Have, HaveError};
use agm_core::lines::{IndexRange, RepairLine, Request, StateLine};
use agm_core::refs::Refs;
use agm_core::report::{
    ArchiveName, Formats, Held, Import, ImportResult, Pending, Repair, Report, Scan, Wish,
};
use agm_core::root::{Kind, Root, View};
use agm_core::store::Hash;
use agm_core::tree::{Attr, BucketChild, Entry, EntryKind, Node};
use agm_core::volume::Base;
use agm_src_http::{FetchIndex, IndexEntry};

/// The SHA-256 `00 01 02 … 1f`, as lowercase hex.
const HASH_A: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
/// The SHA-256 `20 21 22 … 3f`, as lowercase hex.
const HASH_B: &str = "202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f";
/// The SHA-256 `40 41 42 … 5f`, as lowercase hex.
const HASH_C: &str = "404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f";
/// The SHA-256 `80 81 82 … 9f`, as lowercase hex.
const HASH_D: &str = "808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f";
/// The SHA-256 `a0 a1 a2 … bf`, as lowercase hex.
const HASH_E: &str = "a0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebf";
/// The SHA-256 `c0 c1 c2 … df`, as lowercase hex.
const HASH_F: &str = "c0c1c2c3c4c5c6c7c8c9cacbcccdcecfd0d1d2d3d4d5d6d7d8d9dadbdcdddedf";
/// The SHA-256 `e0 e1 e2 … ff`, as lowercase hex.
const HASH_G: &str = "e0e1e2e3e4e5e6e7e8e9eaebecedeeeff0f1f2f3f4f5f6f7f8f9fafbfcfdfeff";

/// A blob hash from its lowercase hex form.
fn hash(hex: &str) -> Hash {
    Hash::from_hex(hex).unwrap_or_else(|_| panic!("{hex:?} is 64 lowercase hex characters"))
}

/// The protocol's reference time, used by every example here.
const CREATED: &str = "2026-12-08T19:47:50Z";

/// Decode a lowercase hex string, so the golden byte strings above can be
/// compared with the encoded node and fed back to the decoder.
fn from_hex(text: &str) -> Vec<u8> {
    assert!(
        text.len().is_multiple_of(2),
        "a hex string has an even number of characters"
    );
    let value = |byte: u8| match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        other => panic!("{:?} is not a lowercase hex digit", char::from(other)),
    };
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| (value(pair[0]) << 4) | value(pair[1]))
        .collect()
}

/// The first 10 bits of `H(text)` as two Crockford base32 characters
/// (protocol §4.2.1, §4.2.2).
///
/// This is the spec's rule, computed here from SHA-256 alone: the two
/// characters are the top five and the next five bits of the digest. The
/// implementation's own encoder is deliberately not used, so the golden
/// values below check the rule rather than restate the code.
fn spec_check(text: &str) -> String {
    const ALPHABET: [u8; 32] = *b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let digest = Hash::of(text.as_bytes());
    let first_two = u16::from_be_bytes([digest.as_bytes()[0], digest.as_bytes()[1]]);
    let bits = first_two >> 6;
    let high = ALPHABET[usize::from(bits >> 5)];
    let low = ALPHABET[usize::from(bits & 0x1f)];
    String::from_utf8(vec![high, low]).unwrap_or_else(|_| panic!("the alphabet is ASCII"))
}

#[test]
fn cjson_protocol_1_canonical_text() {
    // Protocol §1: an object's fields in the order its format lists them,
    // a map's keys sorted by their UTF-8 bytes, no whitespace, JCS escapes.
    // `b` is declared before `a`; the map's U+FF61 (EF BD A1) sorts before
    // the emoji (F0 9F ...), though its UTF-16 code unit is the larger.
    #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct Sample {
        b: Vec<Option<u64>>,
        a: String,
        map: std::collections::BTreeMap<String, bool>,
    }
    let sample = Sample {
        b: vec![Some(1), None],
        a: "quote \" backslash \\ tab \t nl \n cr \r bs \u{8} ff \u{c} nul \u{0} del \u{7f} café ☕"
            .to_string(),
        map: [("\u{1f600}".to_string(), true), ("\u{ff61}".to_string(), false)]
            .into_iter()
            .collect(),
    };
    let expected = "{\"b\":[1,null],\"a\":\"quote \\\" backslash \\\\ tab \\t nl \\n cr \\r bs \\b ff \\f nul \\u0000 del \u{7f} café ☕\",\"map\":{\"\u{ff61}\":false,\"\u{1f600}\":true}}";
    let text = cjson::to_string(&sample).expect("the sample is CJSON");
    assert_eq!(
        text, expected,
        "CJSON of protocol §1 does not match the golden text"
    );
    // A reader accepts the fields in any order and whitespace, strictly.
    let reordered = "{ \"map\" : {\"\u{1f600}\":true,\"\u{ff61}\":false}, \"a\" : \"quote \\\" backslash \\\\ tab \\t nl \\n cr \\r bs \\b ff \\f nul \\u0000 del \u{7f} café ☕\", \"b\":[1,null] }";
    let read: Sample = cjson::from_reader(reordered.as_bytes()).expect("read");
    assert_eq!(read, sample);
    // Written again, it is the same bytes: H(CJSON) can be an id.
    assert_eq!(cjson::to_string(&read).expect("canonical"), expected);
}

/// The directory node of protocol §3.2, as bytes:
///
/// ```text
/// "AGMT" 01 00 0000  00000001
///   0008 "Packages" 00 <00..1f> 00000000000004d2
///   0032  01 0018 "text/html; charset=utf-8"
///         02 0014 "2026-12-08T19:47:50Z"
/// ```
const DIRECTORY_NODE_HEX: &str = "41474d54010000000000000100085061636b616765730\
0000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\
00000000000004d2\
0032\
010018746578742f68746d6c3b20636861727365743d7574662d38\
020014323032362d31322d30385431393a34373a35305a";

#[test]
fn tree_node_protocol_3_2_directory_bytes() {
    let node = Node::Directory(vec![Entry {
        name: "Packages".to_string(),
        kind: EntryKind::File,
        hash: hash(HASH_A),
        size: 1234,
        attrs: vec![
            Attr::ContentType("text/html; charset=utf-8".to_string()),
            Attr::LastModified(CREATED.to_string()),
        ],
    }]);
    let encoded = node.encode().expect("the node is valid");
    assert_eq!(
        encoded,
        from_hex(DIRECTORY_NODE_HEX),
        "the directory node bytes differ from protocol §3.2"
    );
    assert_eq!(
        Node::decode(&encoded).expect("the node decodes"),
        node,
        "a directory node must round-trip through its bytes"
    );
}

/// The bucket node of protocol §3.2, as bytes:
///
/// ```text
/// "AGMT" 01 01 00 00  0002
///   05 <00..1f> 000000000000000a
///   fa <20..3f> 0000000000000014
/// ```
const BUCKET_NODE_HEX: &str = "41474d54010100000002\
05\
000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\
000000000000000a\
fa\
202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f\
0000000000000014";

#[test]
fn tree_node_protocol_3_2_bucket_bytes() {
    let node = Node::Bucket {
        depth: 0,
        children: vec![
            BucketChild {
                prefix: 0x05,
                hash: hash(HASH_A),
                bytes: 10,
            },
            BucketChild {
                prefix: 0xfa,
                hash: hash(HASH_B),
                bytes: 20,
            },
        ],
    };
    let encoded = node.encode().expect("the bucket is valid");
    assert_eq!(
        encoded,
        from_hex(BUCKET_NODE_HEX),
        "the bucket node bytes differ from protocol §3.2"
    );
    assert_eq!(
        Node::decode(&encoded).expect("the bucket decodes"),
        node,
        "a bucket node must round-trip through its bytes"
    );
}

/// The CJSON root and snapshot id of protocol §3.1, over the example's own
/// fields.
const ROOT_CJSON: &str = concat!(
    r#"{"agm":"snapshot/1","repository":"crates-top5000","kind":"cargo","seq":42,"#,
    r#""created":"2026-12-08T19:47:50Z","upstream_point":"db-dump 2026-12-08","#,
    r#""parent":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f","#,
    r#""tree":"202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f","#,
    r#""files":1834211,"bytes":212345678901}"#,
);

/// `H(ROOT_CJSON)`, the snapshot id.
const ROOT_SHA256: &str = "2f3121c4571dcf236b9c632bd358d8ed0dbcc377ea879259c2e046bc226575db";

#[test]
fn snapshot_root_protocol_3_1_cjson_and_id() {
    let root = Root {
        repository: "crates-top5000".to_string(),
        kind: Kind::Cargo,
        seq: 42,
        created: CREATED.to_string(),
        upstream_point: "db-dump 2026-12-08".to_string(),
        parent: Some(hash(HASH_A)),
        tree: hash(HASH_B),
        files: 1_834_211,
        bytes: 212_345_678_901,
        view: None,
    };
    let text = root.to_cjson().expect("the root is valid");
    assert_eq!(
        text, ROOT_CJSON,
        "the root document differs from the example of protocol §3.1"
    );
    assert_eq!(
        root.id().expect("the root hashes").to_hex(),
        ROOT_SHA256,
        "the snapshot id is H over the CJSON bytes"
    );
    assert_eq!(
        Root::from_cjson(ROOT_CJSON).expect("the golden root parses"),
        root,
        "a root must round-trip through its CJSON"
    );
}

/// The CJSON root of a view (protocol §3.1, `snapshot/2`): an apt view of
/// upstream `debian` with its three suites, sorted bytewise.
const ROOT_VIEW_CJSON: &str = concat!(
    r#"{"agm":"snapshot/2","repository":"debian-13","kind":"apt","upstream":"debian","#,
    r#""suites":["https://deb.debian.org/debian-security/dists/trixie-security","#,
    r#""https://deb.debian.org/debian/dists/trixie","#,
    r#""https://deb.debian.org/debian/dists/trixie-updates"],"#,
    r#""seq":3,"created":"2026-12-08T19:47:50Z","upstream_point":"InRelease 2026-12-08","#,
    r#""parent":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f","#,
    r#""tree":"202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f","#,
    r#""files":1834,"bytes":64096536}"#,
);

/// `H(ROOT_VIEW_CJSON)`, computed apart (Python's `hashlib.sha256` over
/// the text above).
const ROOT_VIEW_SHA256: &str = "348105be6a9853f11e57653ff0002e42ea31a23e9e550d9bb208949b0c533553";

#[test]
fn snapshot_root_of_a_view_protocol_3_1_cjson_and_id() {
    let root = Root {
        repository: "debian-13".to_string(),
        kind: Kind::Apt,
        seq: 3,
        created: CREATED.to_string(),
        upstream_point: "InRelease 2026-12-08".to_string(),
        parent: Some(hash(HASH_A)),
        tree: hash(HASH_B),
        files: 1834,
        bytes: 64_096_536,
        view: Some(View {
            upstream: "debian".to_string(),
            suites: vec![
                "https://deb.debian.org/debian-security/dists/trixie-security".to_string(),
                "https://deb.debian.org/debian/dists/trixie".to_string(),
                "https://deb.debian.org/debian/dists/trixie-updates".to_string(),
            ],
            repositories: Vec::new(),
        }),
    };
    let text = root.to_cjson().expect("the root is valid");
    assert_eq!(
        text, ROOT_VIEW_CJSON,
        "the view root differs from protocol §3.1"
    );
    assert_eq!(
        root.id().expect("the root hashes").to_hex(),
        ROOT_VIEW_SHA256
    );
    assert_eq!(
        Root::from_cjson(ROOT_VIEW_CJSON).expect("the golden root parses"),
        root
    );
}

/// The F2 `github-release` view root (protocol §3.1): its sorted
/// `repositories` set follows `upstream` and precedes `seq`.
const GITHUB_RELEASE_ROOT_CJSON: &str = concat!(
    r#"{"agm":"snapshot/2","repository":"release-assets","kind":"github-release","#,
    r#""upstream":"release-assets","repositories":["BurntSushi/ripgrep","cli/cli"],"#,
    r#""seq":1,"created":"2026-12-08T19:47:50Z","upstream_point":"github-release recorded 2026-12-18","#,
    r#""parent":null,"tree":"202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f","#,
    r#""files":1,"bytes":109}"#,
);

/// Computed independently with Python's `hashlib.sha256` over the text above.
const GITHUB_RELEASE_ROOT_SHA256: &str =
    "590f540b0c2a688137ffbcfb8030be500d3273f391d269d9740799f64ac6a733";

#[test]
fn github_release_root_protocol_3_1_cjson_and_id() {
    let root = Root {
        repository: "release-assets".to_string(),
        kind: Kind::GithubRelease,
        seq: 1,
        created: CREATED.to_string(),
        upstream_point: "github-release recorded 2026-12-18".to_string(),
        parent: None,
        tree: hash(HASH_B),
        files: 1,
        bytes: 109,
        view: Some(View {
            upstream: "release-assets".to_string(),
            suites: Vec::new(),
            repositories: vec!["BurntSushi/ripgrep".to_string(), "cli/cli".to_string()],
        }),
    };
    let text = root.to_cjson().expect("the GitHub release root is valid");
    assert_eq!(text, GITHUB_RELEASE_ROOT_CJSON);
    assert_eq!(
        root.id().expect("the root hashes").to_hex(),
        GITHUB_RELEASE_ROOT_SHA256
    );
    assert_eq!(
        Root::from_cjson(GITHUB_RELEASE_ROOT_CJSON).expect("the golden root parses"),
        root
    );
}

#[test]
fn github_release_snapshot1_and_hidden_repositories_are_rejected() {
    let mut no_view = Root::from_cjson(GITHUB_RELEASE_ROOT_CJSON).unwrap();
    no_view.view = None;
    assert!(matches!(
        no_view.to_cjson(),
        Err(agm_core::root::Error::BadView(_))
    ));
    let snapshot1 = GITHUB_RELEASE_ROOT_CJSON
        .replacen("\"agm\":\"snapshot/2\"", "\"agm\":\"snapshot/1\"", 1)
        .replace(
            "\"upstream\":\"release-assets\",\"repositories\":[\"BurntSushi/ripgrep\",\"cli/cli\"],",
            "",
        );
    assert!(matches!(
        Root::from_cjson(&snapshot1),
        Err(agm_core::root::Error::BadView(_))
    ));
    for repository in [".agm-owner/repo", "owner/.agm-repo"] {
        let mut hidden = Root::from_cjson(GITHUB_RELEASE_ROOT_CJSON).unwrap();
        hidden.view.as_mut().unwrap().repositories = vec![repository.to_string()];
        assert!(matches!(
            hidden.to_cjson(),
            Err(agm_core::root::Error::BadView(_))
        ));
    }
}

const GIT_ROOT_CJSON: &str = concat!(
    r#"{"agm":"snapshot/2","repository":"git-rust","kind":"git","#,
    r#""upstream":"git-rust","repositories":["github.com/rust-lang/.github","github.com/tokio-rs/tokio"],"#,
    r#""seq":1,"created":"2026-12-08T19:47:50Z","upstream_point":"git recorded 2026-12-19","#,
    r#""parent":null,"tree":"202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f","#,
    r#""files":2,"bytes":512}"#,
);

/// Computed independently with Python's `hashlib.sha256` over the text above.
const GIT_ROOT_SHA256: &str = "3389ce09b033ee5e2d38ea72babd81d5026cf690a88f9f9bd2f3049303cb146d";

#[test]
fn git_root_protocol_3_1_names_its_repos() {
    let root = Root::from_cjson(GIT_ROOT_CJSON).expect("the golden root parses");
    assert_eq!(root.to_cjson().expect("valid"), GIT_ROOT_CJSON);
    assert_eq!(
        root.id().expect("the root hashes").to_hex(),
        GIT_ROOT_SHA256
    );
    let repos = |list: &[&str]| {
        let mut other = root.clone();
        other.repository = "other".to_string();
        other.view.as_mut().unwrap().repositories = list.iter().map(ToString::to_string).collect();
        other
    };
    // One shared repo is an overlap; a shared host is not.
    let shared = repos(&["github.com/tokio-rs/tokio", "gitlab.com/a/b/c"]);
    assert_eq!(
        root.shared_with(&shared),
        Some(vec!["github.com/tokio-rs/tokio".to_string()])
    );
    assert_eq!(root.shared_with(&repos(&["github.com/tokio-rs/mio"])), None);
    for bad in [
        &[][..],
        &["tokio-rs/tokio.git"],
        &["github.com/.agm-x/y"],
        &["github.com/../y"],
        &["b.org/x", "a.org/x"],
        &["a.org/x", "a.org/x"],
    ] {
        assert!(matches!(
            repos(bad).to_cjson(),
            Err(agm_core::root::Error::BadView(_))
        ));
    }
    let mut plain = root.clone();
    plain.view = None;
    assert!(plain.to_cjson().is_err(), "a git root is snapshot/2");
}

/// A root id whose state-line check is the protocol's `QK`.
///
/// The check binds the line to the root (protocol §4.2.1), so the example
/// line only reproduces with a matching root id. This one is
/// `H("crates-top5000#901")`; the test recomputes the check from the rule
/// rather than trusting that derivation.
const QK_ROOT: &str = "4c73e1c4271e02b88d9a08a38479f5945ebbee907037d65623feda1b0304048b";

#[test]
fn state_line_protocol_4_2_1_renders_the_example() {
    let root = hash(QK_ROOT);
    let line = StateLine::new("crates-top5000", 41);
    let rendered = line.render(root).expect("the line renders");
    assert_eq!(
        rendered, "crates-top5000 41-QK",
        "the state line of protocol §4.2.1 must be reproduced byte for byte"
    );
    // The spec's rule, computed here: the first 10 bits of
    // H(repository id ‖ "\n" ‖ root id hex), in Crockford base32.
    let independently_computed = spec_check(&format!("crates-top5000\n{}", root.to_hex()));
    assert_eq!(
        independently_computed, "QK",
        "the check characters must be the first 10 bits of the hash"
    );
    let parsed = StateLine::parse(&rendered).expect("the rendered line parses");
    assert_eq!(
        parsed.repository, "crates-top5000",
        "the repository id survives the round trip"
    );
    assert_eq!(
        parsed.seq, 41,
        "the sequence number survives the round trip"
    );
    assert_eq!(
        parsed.check, "QK",
        "the parsed check is the one the line carried"
    );
    assert!(
        parsed.verify(root),
        "the parsed line must verify against the root it was rendered for"
    );
}

#[test]
fn repair_line_protocol_4_2_2_renders_the_example() {
    let line = RepairLine::new(
        "crates-top5000",
        42,
        "7KQ2M9XA",
        Request::Alternatives,
        vec![
            IndexRange::single(118),
            IndexRange {
                first: 4021,
                last: 4023,
            },
        ],
    );
    let body = "crates-top5000 42 7KQ2M9XA A: 118, 4021-4023";
    // The spec's rule, computed here: the first 10 bits of
    // H(the line without the check), normalised to upper case and single
    // spaces, in two Crockford characters.
    let independently_computed = spec_check(&body.to_ascii_uppercase());
    assert_eq!(
        independently_computed, "AQ",
        "the check characters must be the first 10 bits of the normalised line"
    );
    let rendered = line.render().expect("the line renders");
    assert_eq!(
        rendered,
        format!("{body} /AQ"),
        "the repair line must be the body of protocol §4.2.2 plus its check"
    );
    let parsed = RepairLine::parse(&rendered).expect("the rendered line parses");
    assert_eq!(
        parsed.repository, "crates-top5000",
        "the repository id survives the round trip"
    );
    assert_eq!(
        parsed.seq, 42,
        "the sequence number survives the round trip"
    );
    assert_eq!(
        parsed.tid, "7KQ2M9XA",
        "the transition id survives the round trip"
    );
    assert_eq!(
        parsed.request,
        Request::Alternatives,
        "the request letter survives the round trip"
    );
    assert_eq!(
        parsed.indices, line.indices,
        "the file indices survive the round trip"
    );
    assert_eq!(
        parsed.check, "AQ",
        "the parsed check is the one the line carried"
    );
    assert_eq!(parsed.body(), body, "the body is reproduced byte for byte");

    // Protocol §4.2.2 now carries `/AQ`, the rule's value, and a check that
    // does not match the rule is refused as a copying error.
    assert_eq!(
        RepairLine::parse(&format!("{body} /K7")).expect_err("K7 is not the check"),
        agm_core::lines::Error::BadCheck,
        "a check that does not match the rule must be refused"
    );
}

/// The have list of protocol §4.4 over `HASH_A` and `HASH_B`: the header,
/// both hashes in ascending order, and `H` over all preceding bytes.
const HAVE_HEX: &str = "41474d48010000000000000000000002\
000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\
202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f\
ff21e82067c198a8691c3d37a87eb485c87a496b3a80a38cd6ad8c56c1ad5952";

#[test]
fn have_list_protocol_4_4_bytes_and_digest() {
    // The value lists the two hashes in the other order; the format sorts
    // them (protocol §4.4: "sorted ascending, unique").
    let have = Have {
        hashes: vec![hash(HASH_B), hash(HASH_A)],
    };
    let bytes = have.to_bytes().expect("the list is canonical");
    assert_eq!(
        bytes,
        from_hex(HAVE_HEX),
        "the have list differs from protocol §4.4"
    );
    assert_eq!(
        Have::from_bytes(&bytes).expect("the list parses"),
        Have {
            hashes: vec![hash(HASH_A), hash(HASH_B)]
        },
        "a have list must round-trip through its bytes"
    );

    // A flipped byte is caught by the trailing digest, or by the sort
    // order when it lands in the hash list.
    let mut flipped_digest = bytes.clone();
    let last = flipped_digest.len() - 1;
    flipped_digest[last] ^= 0x01;
    assert_eq!(
        Have::from_bytes(&flipped_digest).expect_err("a flipped digest is rejected"),
        HaveError::BadDigest,
        "the trailing digest must cover every preceding byte"
    );
    let mut flipped_hash = bytes.clone();
    flipped_hash[16 + 10] ^= 0x01;
    assert!(
        matches!(
            Have::from_bytes(&flipped_hash),
            Err(HaveError::BadDigest | HaveError::HashesNotSorted)
        ),
        "a flipped hash must be rejected"
    );
}

#[test]
fn report_protocol_4_3_roundtrips() {
    let mut repositories = BTreeMap::new();
    repositories.insert(
        "crates-top5000".to_string(),
        Base {
            seq: 41,
            root: hash(HASH_C),
        },
    );
    let report = Report {
        created: "2026-12-09T08:00:00Z".to_string(),
        agm_version: "0.1.0".to_string(),
        formats: Formats {
            volume: vec![1],
            archive: vec![ArchiveName::Zip, ArchiveName::Tar],
            tree: vec![1],
            snapshot: vec![1],
        },
        repositories,
        imports: vec![Import {
            bundle: "20261205T1010Z-3f2a9c1e".to_string(),
            volume: 1,
            result: ImportResult::Applied,
            errors: Vec::new(),
        }],
        pending: vec![Pending {
            bundle: "20261208T1947Z-3f2a9c1e".to_string(),
            volume: 3,
            reason: "waiting-for-base".to_string(),
        }],
        held: vec![Held {
            repository: "git-rust".to_string(),
            reason: "payload-missing".to_string(),
        }],
        repair: Repair {
            alternatives: vec![hash(HASH_D)],
            retry: vec![hash(HASH_E)],
        },
        wishlist: vec![Wish {
            url: "https://static.crates.io/crates/foo/foo-1.2.3.crate".to_string(),
            hits: 3,
        }],
        scan: Scan {
            cargo: vec![["serde".to_string(), "1.0.210".to_string()]],
            cargo_git: vec![["https://github.com/o/r".to_string(), "3".repeat(40)]],
            pypi: vec![["numpy".to_string(), "1.26.4".to_string()]],
            rust_toolchain: vec!["1.83.0".to_string()],
            python: vec!["3.12".to_string()],
        },
    };
    // Protocol §4.3's own example, as CJSON: the fields in the example's
    // order, the map `repositories` by key.
    let expected = format!(
        concat!(
            r#"{{"agm":"report/1","created":"2026-12-09T08:00:00Z","agm_version":"0.1.0","#,
            r#""formats":{{"volume":[1],"archive":["zip","tar"],"tree":[1],"snapshot":[1]}},"#,
            r#""repositories":{{"crates-top5000":{{"seq":41,"root":"{c}"}}}},"#,
            r#""imports":[{{"bundle":"20261205T1010Z-3f2a9c1e","volume":1,"result":"applied","errors":[]}}],"#,
            r#""pending":[{{"bundle":"20261208T1947Z-3f2a9c1e","volume":3,"reason":"waiting-for-base"}}],"#,
            r#""held":[{{"repository":"git-rust","reason":"payload-missing"}}],"#,
            r#""repair":{{"alternatives":["{d}"],"retry":["{e}"]}},"#,
            r#""wishlist":[{{"url":"https://static.crates.io/crates/foo/foo-1.2.3.crate","hits":3}}],"#,
            r#""scan":{{"cargo":[["serde","1.0.210"]],"#,
            r#""cargo-git":[["https://github.com/o/r","{commit}"]],"#,
            r#""pypi":[["numpy","1.26.4"]],"rust-toolchain":["1.83.0"],"python":["3.12"]}}}}"#
        ),
        c = HASH_C,
        d = HASH_D,
        e = HASH_E,
        commit = "3".repeat(40),
    );
    let text = report.to_cjson().expect("the report is valid");
    assert_eq!(
        text, expected,
        "the report document differs from the example of protocol §4.3"
    );
    assert_eq!(
        Report::from_cjson(&expected).expect("the golden report parses"),
        report,
        "a report must round-trip through its CJSON"
    );
}

#[test]
fn fetch_index_lines_and_its_legacy_document() {
    // The fetch index is what the online side keeps per URL (DESIGN §3.5,
    // protocol §4.5), a table of the store since R72: `agm debug
    // fetch-index` prints it as lines, which an `http` snapshot's upstream
    // point hashes. A `fetch-index/1` document, from before, is read once.
    let legacy = format!(
        concat!(
            r#"{{"agm":"fetch-index/1","entries":["#,
            r#"{{"etag":null,"last_modified":"2026-12-08T19:47:50Z","sha256":"{f}","size":1234,"#,
            r#""url":"https://index.crates.io/config.json"}},"#,
            r#"{{"etag":"\"abc123\"","last_modified":null,"sha256":"{g}","size":78000,"#,
            r#""url":"https://static.crates.io/crates/serde/serde-1.0.210.crate"}}]}}"#
        ),
        f = HASH_F,
        g = HASH_G,
    );
    let index = FetchIndex::read_legacy(&legacy, None).expect("the legacy index parses");
    let mut built = FetchIndex::new();
    built.insert(IndexEntry {
        url: "https://static.crates.io/crates/serde/serde-1.0.210.crate".to_string(),
        etag: Some("\"abc123\"".to_string()),
        last_modified: None,
        sha256: hash(HASH_G),
        size: 78_000,
    });
    built.insert(IndexEntry {
        url: "https://index.crates.io/config.json".to_string(),
        etag: None,
        last_modified: Some(CREATED.to_string()),
        sha256: hash(HASH_F),
        size: 1234,
    });
    // One line per URL in URL order: the URL, the hash and size, then the
    // validators there are.
    let expected = format!(
        concat!(
            r#"{{"url":"https://index.crates.io/config.json","sha256":"{f}","size":1234,"#,
            r#""last_modified":"2026-12-08T19:47:50Z"}}"#,
            "\n",
            r#"{{"url":"https://static.crates.io/crates/serde/serde-1.0.210.crate","sha256":"{g}","#,
            r#""size":78000,"etag":"\"abc123\""}}"#,
            "\n",
        ),
        f = HASH_F,
        g = HASH_G,
    );
    for index in [index, built] {
        let mut lines = Vec::new();
        index.write_lines(&mut lines).expect("write the lines");
        assert_eq!(
            String::from_utf8(lines).expect("UTF-8"),
            expected,
            "the fetch index lines differ from their format"
        );
    }
}

/// The `.agm-refs` text of protocol §3.4: refs sorted by refname bytes,
/// then `@HEAD`.
const REFS_TEXT: &str = concat!(
    "1111111111111111111111111111111111111111 refs/heads/main\n",
    "2222222222222222222222222222222222222222 refs/tags/v1.0.0\n",
    "@HEAD refs/heads/main\n",
);

#[test]
fn agm_refs_protocol_3_4_text() {
    let list = Refs {
        // Deliberately unsorted: the format sorts by refname bytes.
        refs: vec![
            ("2".repeat(40), "refs/tags/v1.0.0".to_string()),
            ("1".repeat(40), "refs/heads/main".to_string()),
        ],
        head: Some("refs/heads/main".to_string()),
    };
    let text = list.to_text().expect("the list is valid");
    assert_eq!(text, REFS_TEXT, "the ref list differs from protocol §3.4");
    let parsed = Refs::from_text(REFS_TEXT).expect("the golden text parses");
    assert_eq!(
        parsed.head.as_deref(),
        Some("refs/heads/main"),
        "the symbolic HEAD is the last line"
    );
    assert_eq!(
        parsed.to_text().expect("canonical"),
        REFS_TEXT,
        "a ref list must round-trip through its text"
    );
}

/// Protocol §3.3, `pypi`: what a snapshot's leaves are and how each
/// travels. Under `pypi.org` every leaf is structural (the simple pages,
/// a version's JSON API page, `.agm-names`) and filtered but `.agm-names`;
/// under `files.pythonhosted.org` the distribution files and their
/// `.metadata` files are payload, served raw.
#[test]
fn pypi_leaves_protocol_3_3_structural_payload_and_filtered() {
    let cases: [(&str, &[&str], bool, bool); 5] = [
        ("pypi.org", &["simple", "six", "."], true, true),
        ("pypi.org", &["pypi", "six", "1.17.0", "json"], true, true),
        ("pypi.org", &[".agm-names"], true, false),
        (
            "files.pythonhosted.org",
            &["packages", "b7", "ce", "six-1.17.0-py2.py3-none-any.whl"],
            false,
            false,
        ),
        (
            "files.pythonhosted.org",
            &[
                "packages",
                "b7",
                "ce",
                "six-1.17.0-py2.py3-none-any.whl.metadata",
            ],
            false,
            false,
        ),
    ];
    for (host, names, structural, filtered) in cases {
        assert_eq!(
            Kind::Pypi.is_structural(host, names),
            structural,
            "{host}/{names:?}: structural differs from protocol §3.3"
        );
        assert_eq!(
            Kind::Pypi.is_filtered(host, names),
            filtered,
            "{host}/{names:?}: filtered differs from protocol §3.3"
        );
    }
}
