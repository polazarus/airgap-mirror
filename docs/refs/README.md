# References, one per repository kind

Each page here says what an upstream publishes and what its clients fetch, with links to the official references, and how to check those facts against the real thing again. Upstreams change: an archive adds an architecture, a registry a field, a client a target. These pages are where such a change is noticed and recorded, before the code follows.

`DESIGN.md` holds the choices and `docs/protocol.md` the formats. A reference holds the facts both rely on, each with its source or its check. A change to how `agm` handles a kind updates its reference in the same commit (AGENTS.md).

## Index

| Kind | Page | Status | Last verified |
|---|---|---|---|
| `apk` | [apk.md](apk.md) | studied (R98); not used, no phase plans it (DESIGN §13) | 2026-12-30: Alpine 3.25 and `edge` read live; apk 3.0.15 and 3.0.12 run against a logging proxy and a TLS test server (R98) |
| `apt` | [apt.md](apt.md) | studied (B1); in use, phase 2b and the setup page (R52) | 2026-12-19: R81 tiny artificial real-client smoke (3 loopback requests); 2026-12-18: L3 with apt 3.0.4 (R54) and the stale-lists grace check (R79); upstream read live (B1), L1 and L2 with apt itself (B3, B5), snapshots served (B7); setup page `.sources`/keyring (R52) |
| `arch` | [arch.md](arch.md) | studied (R100), with the AUR; not used, no phase plans it (DESIGN §13) | 2026-12-30: core, extra and multilib read live, pacman 7.1.0 run behind a logging relay; the AUR's RPC, dumps, git and the source hosts of its top 30 (R100) |
| `cargo` | [cargo.md](cargo.md) | in use, phases 2a and 2c (cargo part done); setup page (R52) | 2026-12-19: R81 made the live L3 script explicitly heavy/opt-in (not rerun); 2026-12-18: L3 with cargo 1.100.1 (R54, E9); L1 and L3 (D4); setup page and a cargo client set up from it (R52) |
| `http` | [http.md](http.md) | in use, phase 1a; every kind fetches through it | 2026-12-14, L3 through cargo (D4) |
| OpenPGP | [openpgp.md](openpgp.md) | in use: upstream signatures (check C4) and volume signatures | 2026-12-14, L1 (C4) |
| `rpm` | [rpm.md](rpm.md) | studied (R99); not used, no phase plans it (DESIGN §13) | 2026-12-30: Fedora 45 read live and dnf5 run behind a logging relay; EPEL 10, Rocky and AlmaLinux 10.3 metadata (R99) |
| `rustup` | [rustup.md](rustup.md) | implemented and verified (F3, 2026-12-19); phase 3 (done, F4 to F8) | 2026-12-19: F3 suites (40 source, 128 online unit passed with 1 ignored plus 2 integration passed, 176 core, 34 e2e/7 ignored), full workspace build/test/clippy/fmt/cargo-deny/diff gate and independent final review passed; real L1 fixtures and artificial client/pipeline checks; R81 real rustup 1.29.4 tiny install/target (6 loopback requests); 2026-12-18 live study. L3 passed (F7) |
| `uv` | [uv.md](uv.md) | studied (H1, with check C3); in use, phase 4 | 2026-12-23: L3 by hand (H11, `scripts/refcheck-uv.sh`): uv 0.14.0 and CPython 3.13.18 installed from a site; 2026-12-21: uv 0.13.9 installed Python from `releases.astral.sh` and from `github.com`; its build lists read (H1) |
| `github-release` | [github-release.md](github-release.md) | implemented (F2, 2026-12-19); phase 3 (done, F5 to F8) | 2026-12-19: recorded L1 reused from the 2026-12-18 live study (zero new API calls), offline selector/quota/token/sync/plan/export/import/serve tests; L3 passed (F7) |
| `pypi` | [pypi.md](pypi.md) | studied (H1); in use, phase 4 | 2026-12-23: L3 by hand (H11, `scripts/refcheck-pypi.sh`): pip 26.3.1 and 22.0.2, uv 0.13.9 and Poetry 2.5.3 installed from a site synced from pypi.org (static tree not checked: no nginx); 2026-12-21: pages, metadata files and files measured; the same clients logged (H1) |
| `git` | [git.md](git.md) | studied (G1), synced (G2), exported (G3), imported (G4) and served (G5 to G7), with Git LFS (G8, G11) and raw files (G9); phase 5 closed by G10 (2026-12-20) | 2026-12-19: refs, bundles, `git http-backend` with real clients, raw files and the LFS batch API measured (G1); two real repositories synced (G2) |
| `openvsx` | [openvsx.md](openvsx.md) | studied (R101): Open VSX, Microsoft's Marketplace as a second upstream (same protocol, with its terms), and GitHub release files as a third; not used, no phase plans it (DESIGN §13) | 2026-12-30: Open VSX read live and VSCodium 1.143.17232 traced; the Marketplace's terms (December 2026) read, its gallery queried and VS Code 1.151.1 traced; cpptools from GitHub installed through a stand-in gallery (R101) |

"References only" means the links of the page were checked to resolve on that date and nothing else was verified.

## The template

Every page opens with a **status** paragraph: the phases and tasks that use it, the date of the last verification, and the client and server versions studied (`apt 3.0.4`, `cargo 1.100.1`, …). Then these sections. `apt.md` keeps the numbering of study B1, which DESIGN and the code cite by section, and adds references, checks, watch and log as its §9–§12.

1. **Official references:** specifications, the client's source code at a named version (cite files and functions), man pages, the bug reports relied on. Each with a link and a version or a date.
2. **What upstream publishes:** hosts and paths, formats, integrity and signatures, what never changes and what does (and how often), sizes measured on a named date.
3. **What clients fetch,** and what a missing or wrong file does to them.
4. **What other tools do:** the other mirrors of the kind, what they carry and what they miss.
5. **Consequences for `agm`:** the constraints that follow, linked to the DESIGN and protocol sections that decide them.
6. **Checking against the real thing:** for each fact above, how to check it again, at the levels below.
7. **Watch:** where upstream announces changes, and the facts known to be moving.
8. **Open points.**
9. **Verification log:** one dated line per check: its level, what it found, and the commit that followed.

A fact goes in with its source (a link, a file and function, a command and its output on a date) or with the check that shows it. A measurement carries its date.

## Three levels of checks

- **L1, fixtures in the repository.** Real upstream bytes, small, each with its URL and fetch date in a README beside it; tests read them on every run, offline. They stay where their tests are (`tests/fixtures/cargo/`, `crates/agm-src-apt/tests/fixtures/`, `crates/agm-sign/tests/fixtures/upstream/`); the reference links to them. They show that `agm` reads what upstream published on that date.
- **L2, a pinned real snapshot.** A script fetches a complete real state as of a fixed date from a dated source (`snapshot.debian.org`, `snapshot.ubuntu.com`, `static.rust-lang.org/dist/<date>/`), checked against upstream's own hashes, into a cache. Tests that need it read the cache a variable names (`AGM_APT_FIXTURES`, `AGM_RUSTUP_FIXTURES`) and skip without it. Only a separate manual/scheduled heavyweight workflow caches L2, keyed on the script; normal push/PR CI uses committed small fixtures and no `AGM_*_FIXTURES`. Reproducible, but too large for the repository.
- **L3, today's upstream with real clients.** A script syncs a small real configuration into a scratch directory, serves it, and runs the real client against it (`apt-get update` and `install --simulate`, a stale-lists `install --download-only` for the apt grace period, `cargo fetch`, `rustup toolchain install` and `target add`, `curl` for a GitHub release asset, `uv python install`, `git clone`). It needs the network and the clients, so it runs by hand, never in CI (`scripts/refcheck-apt.sh` and `scripts/refcheck-cargo.sh` for apt and cargo, R54, R79); manual L3 may spend upstream quota (e.g. the GitHub API), while automated tests must not. It is the check that catches an upstream change; its result goes into the page's verification log.

The interop tests that run a real client against a fixture upstream (`a_real_cargo_resolves_and_fetches_from_the_site`, the `sqv` tests; `AGM_REQUIRE_INTEROP=1` makes a missing client fail) are L1: real client, recorded upstream. A generated artificial client fixture is hermetic interop evidence, not evidence of what upstream published; R81 keeps those meanings separate.

### Normal CI versus manual heavy checks (R81, validated 2026-12-19)

- **Push/PR (`.github/workflows/ci.yml`):** no `AGM_*_FIXTURES`, no live metadata download and no ignored scale step. Tests use recorded L1 bytes, generated artificial payloads and loopback servers. Build-tool, action and Rust-toolchain downloads are separate from test upstream requests. The tiny apt **download** smoke used **1,783 offered fixture bytes and 3 requests**, with explicit 16 MiB/100-request ceilings. Real rustup 1.29.4 install + target-add used a **6,084-byte generated fixture, 3,913 actual served response bytes and 6 requests**; its four xz components were **352, 360, 432 and 432 bytes**. Exact six paths/count are asserted only on 1.29.4; other versions must install/add the target within the ceilings and report their version-dependent sequence. These runs validate the proposed **16 MiB / 100-request small-client ceiling** for these two tests, not for future kinds.
- **Recorded L1 and artificial fixture sizes:** measured on 2026-12-19, apt's fixture directory is **738,383 bytes** (including `fetch-lib.sh`), cargo's is **2,731,987 bytes**, and rustup's real `real-1.100.1` L1 directory is **1,283,623 bytes including its 4,830-byte README** (`du -cb crates/agm-src-rustup/tests/fixtures/real-1.100.1/*`; 1,278,793 bytes of copied upstream files excluding README). Rustup's deterministic artificial fixtures are separate from that real-upstream evidence: `client_fixture` is **6,084 bytes total / 3,913 studied bytes**, and the strict-parser `pipeline_fixture` is **24,689 bytes total / 4,752 studied bytes** after modeling the real Windows bare-hash sidecar. Cargo therefore exceeds the old 2 MiB proposal; R81 revises the *proposed* current-kind ceiling to **3 MiB**, rather than claiming the old limit passed or that 3 MiB is a universal pass/fail guarantee. Future kinds must measure and cap their fixtures before adding live checks. F2's GitHub fixtures measure **104,840 bytes** including README (below the proposal) and were reused from F1 with zero additional API calls.
- **Manual apt L2 (`.github/workflows/heavyweight-apt.yml`, `workflow_dispatch` only):** fetches the pinned cache, runs non-ignored real metadata/client tests, then serial ignored B9/B11/B29. Its cache key includes `fetch.sh`, `fetch-lib.sh` and **both** `subset-curl.txt` files. *Measured on its first run (R65, 2026-12-30, run 52762273095, in `debian:trixie`): 368,248,837 bytes in 721 curl calls and redirects, a 354 MB cache, 27.5 minutes for the whole job, B11 the longest test at 104 s. Proposed in R81:* **500,000,000 reported bytes, 1,000 curl calls + redirects, 8 GiB scratch, 4 GiB RAM and 60 minutes**. The byte/request thresholds are **AFTER-THE-FACT TRIPWIRES, not hard caps**: one response/redirect chain may cross one. Failure status/metadata is logged before failure; retries are disabled and the count is not packet-level wire accounting. A local same-workspace rerun skips size/hash-correct files, but a fresh hosted rerun starts empty unless a complete cache was saved and restored—`actions/cache` does not save a failed job's partial directory. Job/step timeouts bound time; scratch/RAM are printed guardrails, not cgroup limits. The earlier pinned fetch was about 360 MB on 2026-12-14; R81 did not rerun it. Offline loopback tests cover failure, redirects, tripwires and warm skips. Actual GitHub execution/actionlint remains R35/R65.
- **Hand-run L3:** never normal or heavyweight CI. `scripts/refcheck-cargo.sh` now refuses to run without `AGM_ALLOW_HEAVY_REFCHECK=1`, because its names dump was **2,534,933,760 bytes on 2026-12-17** before other traffic. It was not rerun for R81. Every live script should print actual bytes/requests where its tools expose them and say when a count is unavailable.

## When to verify

- **When a phase starts,** its kinds get a study, as B1 was for apt: the page is filled before the phase's implementation code (existing parser/plan skeletons may already exist).
- **When a phase closes,** its kinds are checked at L3, and the log says so.
- **When the watch shows a change** (a new release, a format version, a key rotation), the facts it touches are checked again.
- **Every quarter** between phases, each kind in use is checked at L3 (DESIGN §11.3).
