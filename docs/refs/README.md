# References, one per repository kind

Each page here says what an upstream publishes and what its clients fetch, with links to the official references, and how to check those facts against the real thing again. Upstreams change: an archive adds an architecture, a registry a field, a client a target. These pages are where such a change is noticed and recorded, before the code follows.

`DESIGN.md` holds the choices and `docs/protocol.md` the formats. A reference holds the facts both rely on, each with its source or its check. A change to how `agm` handles a kind updates its reference in the same commit (AGENTS.md).

## Index

| Kind | Page | Status | Last verified |
|---|---|---|---|
| `apt` | [apt.md](apt.md) | studied (B1); in use, phase 2b and the setup page (R52) | 2026-12-18: L3 with apt 3.0.4 (R54) and the stale-lists grace check (R79); upstream read live (B1), L1 and L2 with apt itself (B3, B5), snapshots served (B7); setup page `.sources`/keyring (R52) |
| `cargo` | [cargo.md](cargo.md) | in use, phases 2a and 2c (cargo part done); setup page (R52) | 2026-12-18: L3 with cargo 1.100.1 (R54, E9); L1 and L3 (D4); setup page and a cargo client set up from it (R52) |
| `http` | [http.md](http.md) | in use, phase 1a; every kind fetches through it | 2026-12-14, L3 through cargo (D4) |
| OpenPGP | [openpgp.md](openpgp.md) | in use: upstream signatures (check C4) and volume signatures | 2026-12-14, L1 (C4) |
| `rustup` | [rustup.md](rustup.md) | studied (F1, 2026-12-18); phase 3 (F3–F8) | 2026-12-18 (UTC 2026-12-19): live study with rustup 1.29.4, cargo 1.100.1, rustc 1.100.1 (manifests, `manifests.txt`, sizes, self-update, Linux/Windows `rustup-init` paths, client traces; no code yet; L1/L3 planned) |
| `uv` | [uv.md](uv.md) | skeleton; studied when phase 4 starts (deferred with uv, decision 32; F1) | references only, 2026-12-15 |
| `github-release` | [github-release.md](github-release.md) | studied (F1, 2026-12-18); phase 3 (F2, F5–F8) | 2026-12-18 (UTC 2026-12-19): live study with curl 8.14.1 (API, pagination, core REST 60/h rate limit and 304 anomaly, `digest` rollout, redirect/storage headers, ranges, `/archive/`, uv installer; no code yet; L1/L3 planned) |
| `pypi` | [pypi.md](pypi.md) | skeleton; studied when phase 4 starts | references only, 2026-12-15 |
| `git` | [git.md](git.md) | skeleton; studied when phase 5 starts | references only, 2026-12-15 |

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

The interop tests that run a real client against a fixture upstream (`a_real_cargo_resolves_and_fetches_from_the_site`, the `sqv` tests; `AGM_REQUIRE_INTEROP=1` makes a missing client fail) are L1: real client, recorded upstream.

## When to verify

- **When a phase starts,** its kinds get a study, as B1 was for apt: the page is filled before the phase's implementation code (existing parser/plan skeletons may already exist).
- **When a phase closes,** its kinds are checked at L3, and the log says so.
- **When the watch shows a change** (a new release, a format version, a key rotation), the facts it touches are checked again.
- **Every quarter** between phases, each kind in use is checked at L3 (DESIGN §11.3).
