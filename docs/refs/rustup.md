# rustup and Rust toolchains, for `agm`

**Status:** skeleton. Used by phase 3 (`rustup`, DESIGN §9.2; decision 37). The study that fills it opens phase 3, as B1 did for apt. The template is in [`README.md`](README.md).

## 1. Official references

- [The rustup book](https://rust-lang.github.io/rustup/), and its [environment variables](https://rust-lang.github.io/rustup/environment-variables.html) (`RUSTUP_DIST_SERVER`, `RUSTUP_UPDATE_ROOT`).
- [Channel layout](https://forge.rust-lang.org/infra/channel-layout.html) (the Rust Forge): `dist/`, channel manifests, dated directories.
- [rustup's CHANGELOG](https://github.com/rust-lang/rustup/blob/main/CHANGELOG.md).
- Signatures: [`openpgp.md`](openpgp.md) (the Rust key, decision 37).

## 2. What upstream publishes

As DESIGN §9.2 had it before this page, not yet verified by a study:

- rustup itself: `sh.rustup.rs` (the install script), `static.rust-lang.org/rustup/dist/<triple>/rustup-init`, and `rustup/release-stable.toml` for self-update;
- channel manifests: `static.rust-lang.org/dist/channel-rust-<channel>.toml` with `.sha256` and `.asc`, where the channel is `stable`, `beta`, `nightly` or a version like `1.83.0`; dated copies under `dist/<date>/`;
- component tarballs listed in each manifest, with their hashes;
- verified: the Rust key has only SHA-1 self-signatures, and rustup stopped checking signatures in 1.26 (decision 37, check C4); `channel-rust-stable.toml` has a strong `ETag` and ranges ([`http.md`](http.md) §2).

## 3. What clients fetch

To study.

## 4. What other tools do

To study.

## 5. Consequences for `agm`

To study; the plan is in DESIGN.

## 6. Checking against the real thing

Planned:

- **L1:** `channel-rust-1.8.0.toml{,.asc}` and `rust-key.asc` in `crates/agm-sign/tests/fixtures/upstream/` (check C4).
- **L2:** a dated `dist/<date>/` is a pinned real state; the study decides which date and which toolchains.
- **L3:** `rustup toolchain install` and `rustup target add` against `agm serve`, with no `RUSTUP_DIST_SERVER`.

## 7. Watch

- rustup's CHANGELOG and the Rust blog: manifest format (`manifest-version`), new compressions, profiles, self-update paths, a new signing scheme (decision 37).

## 8. Open points

The study's questions.

## 9. Verification log

- 2026-12-14, L1 (check C4): the Rust key refused; decision 37.
- 2026-12-15: the links of §1 resolve.
