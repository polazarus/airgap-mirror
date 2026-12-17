//! A popularity view planned end to end (E6, DESIGN §6, decision 40): a
//! fake registry and fake crates.io dumps whose rankings change, synced and
//! planned through several snapshots.

use std::fmt::Write as _;

use super::cargo::cargo_fixture;
use super::*;

/// One crate of the fake registry: its name, versions, and recent
/// downloads in the dump.
struct Fake {
    name: &'static str,
    versions: &'static [&'static str],
    size: u64,
    downloads: u64,
}

/// The `.crate` bytes of a fake version.
fn krate(name: &str, version: &str) -> Vec<u8> {
    format!("{name} {version} crate").into_bytes()
}

/// A gzipped crates.io dump of `crates`, made at `day` (`YYYY-MM-DD`), with
/// the tables the popularity list reads, in crates.io's order.
fn dump(day: &str, crates: &[Fake]) -> Vec<u8> {
    let mut crates_csv = "id,name\n".to_string();
    let mut versions_csv = "crate_id,crate_size,id,num\n".to_string();
    let mut daily_csv = "date,downloads,version_id\n".to_string();
    for (at, fake) in crates.iter().enumerate() {
        let id = at + 1;
        writeln!(crates_csv, "{id},{}", fake.name).unwrap();
        for (number, version) in fake.versions.iter().enumerate() {
            let version_id = id * 10 + number;
            writeln!(versions_csv, "{id},{},{version_id},{version}", fake.size).unwrap();
            // The downloads go to the first version.
            if number == 0 {
                writeln!(daily_csv, "{day},{},{version_id}", fake.downloads).unwrap();
            }
        }
    }
    let metadata = format!("{{\"timestamp\": \"{day}T02:00:08Z\"}}");
    let members = [
        ("metadata.json", metadata),
        ("data/crates.csv", crates_csv),
        ("data/versions.csv", versions_csv),
        ("data/version_downloads.csv", daily_csv),
    ];
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    for (name, text) in members {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("{day}-020008/{name}"), text.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// The upstream of `crates`: `config.json`, one index file per crate, every
/// `.crate` file, and the dump.
fn registry(crates: &[Fake], dump: Vec<u8>) -> Vec<(String, Vec<u8>)> {
    let mut files = vec![
        (
            "index.crates.io/config.json".to_string(),
            cargo_fixture("config.json"),
        ),
        ("static.crates.io/db-dump.tar.gz".to_string(), dump),
    ];
    for fake in crates {
        let mut index = String::new();
        for version in fake.versions {
            writeln!(
                index,
                "{{\"name\":\"{}\",\"vers\":\"{version}\",\"deps\":[],\"cksum\":\"{}\",\"features\":{{}},\"yanked\":false}}",
                fake.name,
                Hash::of(&krate(fake.name, version)).to_hex()
            )
            .unwrap();
            files.push((
                format!("static.crates.io/crates/{}/{version}/download", fake.name),
                krate(fake.name, version),
            ));
        }
        files.push((
            format!(
                "index.crates.io/{}",
                agm_src_cargo::index_path(fake.name).unwrap()
            ),
            index.into_bytes(),
        ));
    }
    files
}

/// The ages document of `crates-top`, as `name version -> age`.
fn ages(online_dir: &Path) -> BTreeMap<String, u64> {
    let text = fs::read_to_string(online_dir.join("ages/crates-top.json")).unwrap();
    let document: serde_json::Value = serde_json::from_str(&text).unwrap();
    document["crates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                format!(
                    "{} {}",
                    entry["name"].as_str().unwrap(),
                    entry["version"].as_str().unwrap()
                ),
                entry["age"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[test]
#[allow(clippy::too_many_lines, reason = "one scenario, step by step")]
fn a_popularity_view_is_planned_with_its_ages() {
    let dir = agm_testutil::TestDir::new("e2e-popularity");
    let online_dir = dir.join("online");
    fs::create_dir_all(&online_dir).unwrap();
    // The top 3 by recent downloads, the newest version each; gamma alone
    // is bigger than the budget; a version stays 2 new snapshots.
    fs::write(
        online_dir.join(CONFIG_FILE),
        "[repository.crates-top]\nkind = \"cargo\"\nnames_refresh = \"1d\"\n\
         roots = [{ rank = \"recent\", top = 3 }]\nversions = { policy = \"latest\" }\n\
         budget = \"350B\"\nstick = 2\n",
    )
    .unwrap();
    let online = Online::open(&online_dir).unwrap();
    let repository = online.config.repositories["crates-top"]
        .cargo()
        .unwrap()
        .clone();
    let fake = |name, versions, size, downloads| Fake {
        name,
        versions,
        size,
        downloads,
    };
    let mut generation = 0;
    let mut sync_at = |files: &[(String, Vec<u8>)], time: &str| {
        generation += 1;
        let upstream = Upstream::start_paths(&dir, generation, files);
        let report = agm_online::cargo::sync(
            &online,
            &[&repository],
            time.parse().unwrap(),
            &upstream.fetcher(),
        )
        .unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        report
    };
    let plan_at = |time: &str| {
        let lines = agm_online::release::plan(&online, time).unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        lines[0].clone()
    };
    let dry_run = |package: Option<&str>| {
        agm_online::release::dry_run(&online, package)
            .unwrap()
            .join("\n")
    };

    // 1. alpha, beta and gamma are the top 3; gamma does not fit.
    let first = [
        fake("alpha", &["1.0.0"][..], 100, 300),
        fake("beta", &["1.0.0"], 100, 200),
        fake("gamma", &["1.0.0"], 1000, 100),
        fake("delta", &["1.0.0"], 100, 50),
    ];
    let files = registry(&first, dump("2026-12-17", &first));
    let report = sync_at(&files, "2026-12-17T03:00:00Z");
    assert!(
        report
            .notes
            .iter()
            .any(|note| note.contains("1 roots do not fit the budget")),
        "{:?}",
        report.notes
    );
    assert!(plan_at("2026-12-17T04:00:00Z").starts_with("crates-top: #1 "));
    assert_eq!(
        ages(&online_dir),
        BTreeMap::from([
            ("alpha 1.0.0".to_string(), 0),
            ("beta 1.0.0".to_string(), 0)
        ])
    );
    assert_eq!(
        dry_run(None),
        "crates-top:\n  next plan: unchanged, nothing ages\n  selected: 2 versions, 200 bytes\n  cut: gamma does-not-fit"
    );
    assert_eq!(
        dry_run(Some("gamma")),
        "crates-top:\n  next plan: unchanged, nothing ages\n  gamma: not selected\n  cut: does-not-fit"
    );
    assert_eq!(
        dry_run(Some("alpha")),
        "crates-top:\n  next plan: unchanged, nothing ages\n  alpha 1.0.0 (age 0, 100 bytes) - root alpha"
    );

    // 2. Nothing changed: the plan is unchanged, and ages nothing.
    sync_at(&files, "2026-12-17T05:00:00Z");
    assert!(plan_at("2026-12-17T06:00:00Z").contains("unchanged at #1"));

    // 3. Two days on, beta falls out of the top 3 and delta comes in: a
    //    new snapshot, where beta stays, one snapshot older.
    let second = [
        fake("alpha", &["1.0.0"][..], 100, 300),
        fake("beta", &["1.0.0"], 100, 10),
        fake("gamma", &["1.0.0"], 1000, 100),
        fake("delta", &["1.0.0"], 100, 250),
    ];
    let files = registry(&second, dump("2026-12-19", &second));
    sync_at(&files, "2026-12-19T03:00:00Z");
    assert!(plan_at("2026-12-19T04:00:00Z").starts_with("crates-top: #2 "));
    let beta_sticky = BTreeMap::from([
        ("alpha 1.0.0".to_string(), 0),
        ("beta 1.0.0".to_string(), 1),
        ("delta 1.0.0".to_string(), 0),
    ]);
    assert_eq!(ages(&online_dir), beta_sticky);
    assert_eq!(
        dry_run(Some("beta")),
        "crates-top:\n  next plan: unchanged, nothing ages\n  beta 1.0.0 (age 1, 100 bytes) - sticky"
    );

    // 4. Synced and planned again with nothing new: unchanged, beta no
    //    older.
    sync_at(&files, "2026-12-19T05:00:00Z");
    assert!(plan_at("2026-12-19T06:00:00Z").contains("unchanged at #2"));
    assert_eq!(ages(&online_dir), beta_sticky);

    // 5. alpha publishes 1.1.0: a new snapshot, and beta, at its second,
    //    leaves; alpha 1.0.0, no longer the root's, starts its count.
    let third = [
        fake("alpha", &["1.0.0", "1.1.0"][..], 100, 300),
        fake("beta", &["1.0.0"], 100, 10),
        fake("gamma", &["1.0.0"], 1000, 100),
        fake("delta", &["1.0.0"], 100, 250),
    ];
    let files = registry(&third, dump("2026-12-19", &second));
    sync_at(&files, "2026-12-19T07:00:00Z");
    // Before the plan, the dry run says a new snapshot comes, without beta.
    assert_eq!(
        dry_run(Some("beta")),
        "crates-top:\n  next plan: a new snapshot\n  beta: not selected"
    );
    assert!(plan_at("2026-12-19T08:00:00Z").starts_with("crates-top: #3 "));
    assert_eq!(
        ages(&online_dir),
        BTreeMap::from([
            ("alpha 1.0.0".to_string(), 1),
            ("alpha 1.1.0".to_string(), 0),
            ("delta 1.0.0".to_string(), 0),
        ])
    );
    assert_eq!(
        dry_run(Some("beta")),
        "crates-top:\n  next plan: unchanged, nothing ages\n  beta: not selected"
    );
}
