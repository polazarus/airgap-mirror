//! Split hosts end to end (J5, protocol §9.5): a fetch host writes a
//! candidate, a sign host checks it and writes the volumes, a second sign
//! host rebuilds it and co-signs only volumes that are its rebuild, and a
//! site that requires two signers imports them.

use agm_online::candidate::{self, Export};
use agm_online::check;
use agm_sign::SigningKey;

use super::popularity::{Fake, dump, registry};
use super::*;

const AT: &str = "2026-12-17T03:00:00Z";

/// An online directory below `at` mirroring the top two crates.
fn host(at: &Path) -> Online {
    fs::create_dir_all(at).unwrap();
    fs::write(
        at.join(CONFIG_FILE),
        "[repository.crates-top]\nkind = \"cargo\"\nnames_refresh = \"1d\"\n\
         roots = [{ rank = \"recent\", top = 2 }]\nversions = { policy = \"latest\" }\n",
    )
    .unwrap();
    Online::open(at).unwrap()
}

/// A site trusting `signers` and requiring two of them.
fn two_signer_site(dir: &Path, signers: &[&SigningKey]) -> PathBuf {
    let site = dir.join("site");
    agm_site::site::init(&site, "site").unwrap();
    for (n, signer) in signers.iter().enumerate() {
        let path = dir.join(format!("signer-{n}.asc"));
        fs::write(&path, signer.certificate_armored().unwrap()).unwrap();
        agm_site::trust::add(&site, &path, &format!("signer {n}"), AT, &[]).unwrap();
    }
    let policy = dir.join("policy.json");
    fs::write(
        &policy,
        r#"{"agm":"trust-policy/1","accept":[{"all":[{"signers":2,"algorithms":[30]}]}]}"#,
    )
    .unwrap();
    agm_site::trust::set_policy(&site, &policy).unwrap();
    site
}

#[test]
fn two_sign_hosts_sign_a_candidate_that_a_two_signer_site_imports() {
    let dir = agm_testutil::TestDir::new("e2e-split-hosts");
    let fetch_host = host(&dir.join("fetch"));
    let (signer, cosigner) = (host(&dir.join("sign-a")), host(&dir.join("sign-b")));
    let fake = |name, downloads| Fake {
        name,
        versions: &["1.0.0"],
        size: 100,
        downloads,
        yanked: &[],
    };
    let crates = [fake("alpha", 300), fake("beta", 200), fake("gamma", 100)];
    let upstream = Upstream::start_paths(&dir, 1, &registry(&crates, dump("2026-12-17", &crates)));
    let written = candidate::write(
        &fetch_host,
        &Export::Seed,
        AT,
        &upstream.fetcher(),
        &dir.join("out"),
    )
    .unwrap();
    assert!(
        written.report.failed.is_empty(),
        "{:?}",
        written.report.failed
    );
    let candidate = written.path;

    // Step 5: the first sign host checks and writes the volumes.
    let (_, built) =
        check::check_and_export(&signer, &candidate, AT, (&dir.join("media"), 0, None)).unwrap();
    assert_eq!(built.len(), 1);
    let volume = built[0].path.clone();
    let (key_a, key_b) = (
        SigningKey::generate("Sign host A <a@example.org>").unwrap(),
        SigningKey::generate("Sign host B <b@example.org>").unwrap(),
    );
    agm_site::volume::sign(&volume, &key_a, false).unwrap();

    // A site requiring two signers refuses the volume with one.
    let site = two_signer_site(&dir, &[&key_a, &key_b]);
    let once = dir.join("once");
    copy_dir(&volume, &once);
    assert!(
        agm_site::import::run(&once, &site, true).is_err()
            || !agm_site::import::run(&once, &site, true).unwrap().ok()
    );

    // Step 6: the co-signer refuses volumes that are not its rebuild, and
    // its state is unchanged.
    let before = candidate::state_digests(&cosigner).unwrap();
    let changed = dir.join("changed");
    copy_dir(&volume, &changed);
    let manifest = changed.join("volume.json");
    let mut parsed =
        agm_core::volume::Volume::from_cjson(&fs::read_to_string(&manifest).unwrap()).unwrap();
    let dropped = parsed.transitions[0].files.pop();
    assert!(dropped.is_some());
    fs::write(&manifest, parsed.to_cjson().unwrap()).unwrap();
    let error = check::check_and_compare(&cosigner, &candidate, AT, &[changed]).unwrap_err();
    assert!(error.to_string().contains("in its files"), "{error}");
    assert_eq!(candidate::state_digests(&cosigner).unwrap(), before);

    // The volumes as written are its rebuild: it records them and co-signs.
    check::check_and_compare(&cosigner, &candidate, AT, std::slice::from_ref(&volume)).unwrap();
    agm_site::volume::sign(&volume, &key_b, true).unwrap();
    assert_eq!(
        candidate::state_digests(&cosigner).unwrap(),
        candidate::state_digests(&signer).unwrap(),
        "the co-signer recorded the signer's export"
    );

    let report = agm_site::import::run(&volume, &site, true).unwrap();
    assert!(report.ok(), "{:?}", report.notes);
    let state = ImportStore::open(&site)
        .unwrap()
        .state("crates-top")
        .unwrap()
        .unwrap();
    assert_eq!(state.seq, 1);
}
