# OpenPGP, for `agm`

**Status:** used twice. Upstream signatures: apt's `InRelease`, `Release.gpg` and vendor keys (phase 2b, check C4), rustup's `.asc` (carried, not checked: decision 37). `agm`'s own volume signatures (phase 1, protocol §9). Last verified 2026-12-14 (§9); rPGP 0.22, `sqv` 1.3 (Debian 13) and 1.6. The choices are in DESIGN §4, §11.1 and §11.3 ("Check C4"), and decision 37.

## 1. Official references

- [RFC 9580](https://www.rfc-editor.org/rfc/rfc9580), OpenPGP: v6 keys and signatures, and the v4 format every upstream key uses. [RFC 4880](https://www.rfc-editor.org/rfc/rfc4880), which it obsoletes, for keys made before it.
- [RFC 9980](https://www.rfc-editor.org/rfc/rfc9980), Post-Quantum Cryptography in OpenPGP: ML-DSA-65+Ed25519 (algorithm 30), and SLH-DSA-SHAKE-128s (algorithm 32), which `agm`'s own keys use.
- [Sequoia `sqv`](https://gitlab.com/sequoia-pgp/sequoia-sqv): apt's verifier on Debian 13, whose policy (Sequoia's standard policy) `agm` follows for upstream signatures.
- [rPGP](https://github.com/rpgp/rpgp), the library `agm` uses (DESIGN §11.1).

## 2. What upstreams sign, and with what

From check C4 (DESIGN §11.3), on the files of `crates/agm-sign/tests/fixtures/upstream/`, 2026-12-14:

| Upstream | Signed file | Keys | Hash |
|---|---|---|---|
| Debian 13 `trixie` | `InRelease` | two RSA 4096 automatic keys and the Ed25519 stable key | SHA-256 |
| Debian 13 `trixie-security` | `InRelease`; `Release` with `Release.gpg` | RSA 4096 | SHA-256 |
| Ubuntu 26.04 `resolute-security` | `InRelease` | RSA 4096 | SHA-512 |
| VS Code (`packages.microsoft.com/repos/code`) | `InRelease` | RSA 2048 | SHA-256 or SHA-512, as across the vendors of [`apt.md`](apt.md) §6 |
| Docker (`download.docker.com/linux/debian`) | `InRelease` | RSA 4096 | the same |
| Rust (`static.rust-lang.org`) | `channel-rust-*.toml.asc` | a key with SHA-1 self-signatures only | refused (decision 37) |

## 3. What verifiers do

- **`sqv`** (and so apt on Debian 13) refuses SHA-1 and MD5 on data signatures and on the self-signatures a key relies on, and checks only self-signatures.
- **rPGP** accepts MD5 and SHA-1 on RSA and EdDSA signatures, fails a whole key on a third-party certification it cannot check (Debian's keys carry certifications by other Debian keys), and drops user ids after a GnuPG trust packet (tag 12), which Ubuntu's keyring has after each packet. So `agm_sign::upstream` adds the hash policy, checks self-signatures only, and strips trust packets (DESIGN §11.3, C4's outcome).
- **Algorithm 30:** Debian 13's `sqv` 1.3 (Sequoia 2.0, Nettle) does not know it; `sqv` 1.6 and Sequoia 2.6 do; GnuPG cannot import v6 keys (DESIGN §4).

## 4. Other tools

Not compared: apt mirrors that keep upstream signatures leave verification to apt.

## 5. Consequences for `agm`

- Upstream signatures are verified on the fetch host against the keyring the configuration names, with `sqv`'s policy (B4).
- rustup is checked by HTTPS and SHA-256 (decision 37).
- `agm`'s volumes are checkable with `sqv` 1.6 or later (operator guide §3.2).

## 6. Checking against the real thing

- **L1** ([`crates/agm-sign/tests/fixtures/upstream/README.md`](../../crates/agm-sign/tests/fixtures/upstream/README.md)): the real signed files and keyrings of §2, verified by `agm_sign::upstream`'s tests, compared with `sqv` 1.3. The `sqv` interop tests of `agm-sign` check `agm`'s own signatures (skipped without `sqv`, unless `AGM_REQUIRE_INTEROP=1`).
- **L3:** each apt L3 check verifies today's `InRelease` with the keyring of today's keyring package ([`apt.md`](apt.md) §10).
- **To refresh:** fetch the files of the fixtures README again, and `gpg --show-keys` the keyrings of a current image.

## 7. Watch

- New Debian release keys, one set per release (`debian-archive-keyring`), and Ubuntu's (`ubuntu-keyring`); vendor key rotations (Microsoft, Docker): a new key is a new keyring file in the configuration.
- Sequoia's standard policy: a hash or algorithm `sqv` stops accepting would make apt refuse an upstream `agm` still accepts.
- A Rust signing key with SHA-2 self-signatures, or a new scheme (decision 37).

## 8. Open points

None.

## 9. Verification log

- 2026-12-08: a v6 ML-DSA-65+Ed25519 signature by rPGP 0.22.0 verified by Sequoia 2.6.0 (DESIGN §4).
- 2026-12-11, L1 (check C2): concatenated signatures from two signers verified by `sqv --signatures 2`.
- 2026-12-14, L1 (check C4, B2): every file of §2 verified against the real keyrings, as `sqv` 1.3 does; Rust's key refused.
