//! Test helpers for signed volumes: one signing key per test process, a
//! function that signs a volume with it, and one that makes a site trust it
//! (protocol §9.1, §9.2). Only for tests: `cfg(test)` here, the `testing`
//! feature for the tests of other crates.
#![allow(
    clippy::missing_panics_doc,
    reason = "test helpers, which panic on any failure"
)]

use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use agm_sign::{SigningKey, TrustStore, TrustedKey};

use crate::{SIGNATURE_FILE, VOLUME_FILE};

/// The time the test key is recorded as added to a trust store.
const ADDED_AT: &str = "2026-12-08T19:47:50Z";

/// The signing key of this test process, generated once.
pub fn key() -> &'static SigningKey {
    static KEY: OnceLock<SigningKey> = OnceLock::new();
    KEY.get_or_init(|| SigningKey::generate("AGM Test <test@example.com>").expect("generate a key"))
}

/// Sign the volume in `volume_dir` with `signer`: write `volume.json.sig`
/// over the exact bytes of its `volume.json`.
pub fn sign_with(volume_dir: &Path, signer: &SigningKey) {
    let bytes = fs::read(volume_dir.join(VOLUME_FILE)).expect("read volume.json");
    let signature = signer.sign_detached(&bytes).expect("sign volume.json");
    fs::write(volume_dir.join(SIGNATURE_FILE), signature).expect("write volume.json.sig");
}

/// Sign the volume in `volume_dir` with the test key.
pub fn sign(volume_dir: &Path) {
    sign_with(volume_dir, key());
}

/// Make the store in `store_dir` trust `signer`, and only it.
pub fn trust_only(store_dir: &Path, signer: &SigningKey) {
    let certificate = signer.certificate_armored().expect("armor the certificate");
    let entry = TrustedKey::from_certificate(&certificate, "test", ADDED_AT).expect("trust entry");
    let mut trust = TrustStore::new();
    trust.add(entry).expect("add the key");
    crate::trust::save_trust(store_dir, &trust).expect("save the trust store");
}

/// Make the store in `store_dir` trust the test key.
pub fn trust(store_dir: &Path) {
    trust_only(store_dir, key());
}
