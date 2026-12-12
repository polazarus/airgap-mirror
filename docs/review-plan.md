# Review of the whole plan, in retrospect

*Status: review of 2026-12-11, written after phase 1 and decision 22; kept as the record of why the plan changed. Its §1 describes the project on that day. Where each finding went: §5 points 1–5 became DESIGN decisions 23–27, and the order of §4 is DESIGN §11.3. F2's scale question is check C5 and tasks R25–R34; F5, F6, F9 and F10 are the end-of-phase criteria of §11.3; F8's format version, CI tools and test hygiene were R23 and R24, and its operator guide, packaging, Windows media station and licence are in §11.3 ("Before the first deployment", "When a deployment asks").*

## 1. Where the project stands

- Phase 1 (1a and 1b) is done: 105 commits, about 45,000 lines of Rust with their tests, 610 tests passing.
- One source kind works end to end, `http`. The other seven source crates hold parsers only (about 7,000 lines) that have never read real upstream data.
- No real client has used the mirror. The end-to-end tests fetch back over HTTPS with `agm`'s own client, never with `cargo`, `pip`, `apt`, `rustup` or `git`.
- Nothing has been measured: not the server, the store at scale, export, import or GC.

## 2. What held up

- **The protocol first.** Writing `docs/protocol.md` before the code paid off: R1–R20 and P1–P14 were mostly found by comparing code to spec, and none of them changed the model.
- **The model.** Per-repository histories, transitions with several bases, carry transitions, holes and the hybrid store all survived implementation unchanged. Skipped releases, seeds and shuffled multi-volume bundles all work.
- **Determinism** from a declared reference time is in place and tested; split sign hosts (phase 7) depend on it.
- **The trust design.** The C1 and C2 checks ran at the start of their phases and settled their questions, as planned.

## 3. What the retrospect shows

### F1. Phase 1 front-loaded hardening before any useful content

Phase 1b built quorum groups, trust statements with epochs, the SLH-DSA hedge, ISO parts, `--watch`, bootstrap and self-update. All of it is tested and worth keeping, but a site still cannot mirror one crate, package or toolchain. The plan's risk sits in the ecosystems (index sizes, client behaviour, closure), and none of that has been exercised.

The same pattern repeats in the proposal: its steps 2–5 (static tree, `site run`, the CA modes, role binaries) are all marked "before phase 2". Its reasons are weaker than they looked:

- the cargo overlay is a tree like any other, so `agm static` can write it whenever `agm static` exists;
- crates.io's two domains matter only to a provided, name-constrained intermediate, which no deployment has yet;
- the role split moves code, and can be done at any time.

**Lesson:** get a real ecosystem through to a real client first, then harden.

### F2. Two assumptions carry the plan and are untested

- **Clients.** Transparency (DESIGN §1) is the product. Cargo's sparse protocol (`config.json`, `If-None-Match`, HTTP/2), pip's JSON and simple APIs, apt's `by-hash` and `InRelease`, rustup's `.sha256`, and git's smart HTTP each have details that only a real client finds. `cargo` and `git` are on every CI machine, and apt runs unprivileged with its own `Dir` options.
- **Scale.** The crates.io sparse index has about 180,000 files, PyPI about 600,000 projects, and a Debian suite is 100–150 GB. Nothing has run at that size: redb with millions of small blobs, the carried-set walk that reads each base whole (R13), GC marking, `verify`, or the serve path without its node cache (R21). R22 benchmarks only the server.

### F3. Phase 2 is three phases

The planner with popularity and budget, the cargo source with its filtered index, and the whole feedback mode (state and repair lines, `report.json`, `status --review`, `--scan`, `--have`, `redact`) are independent pieces of work. Feedback mode is optional by design: feedback-free channels with overlap and seeds already keep a site current (decision 9). It can come after the ecosystems.

### F4. apt is scheduled later than its value warrants

apt in full mode is the simplest ecosystem: no selection, no closure, no filtered index, and upstream signs it. It is also the most needed in an air-gapped network: the OS updates. Its 100–150 GB is the scale test that F2 asks for. Only subset mode, the extra repository for pinned versions and the re-signed index are hard, and they can stay later.

### F5. Check C4 is scheduled too late

C4 (rPGP verifies RSA signatures) is placed before the sign host, in phase 7. The first RSA-signed upstream arrives with rustup's `.asc` in phase 3, and apt's `InRelease` after it. The fetch host should check upstream signatures as soon as it fetches signed content, not only once split hosts exist.

### F6. Determinism must be checked per source, not in phase 7

The split sign host rebuilds each release from raw inputs (protocol §9.5) and needs every source's planner and builder to be byte-deterministic. If any source drifts (map order, time zones, upstream timestamps), phase 7 finds out late. Each source's phase should add itself to `tests/determinism.rs` with a rebuild from its raw inputs.

### F7. Decision 22 has not been applied to the earlier decisions

| Planned | Where | Under decision 22 |
|---|---|---|
| `agm`'s own git web viewer | §8.1 | cgit or gitweb on the bare repositories (proposal §5.3) |
| built-in DNS responder | decision 6, phase 7 | `--print-dns` already covers every DNS server; build the responder only on request |
| `agm send --diode` with carousel repetition | phase 7 | diode products bring their own sender and error correction; keep the profile of protocol §5.7 as the interface, build a sender only on request |
| re-signed filtered apt indexes | §7.2, phase 7 | optional already; on request |
| extra apt repository for pinned old versions | §9.1, phase 5 | keep: only `agm` knows what it mirrored. Writing the index is small |
| one binary per role | proposal §11 | one binary built with Cargo features per role (`--no-default-features --features serve`). It gives the same linking guarantee with one source tree, one CI and one bootstrap layout |

### F8. Gaps the plan does not mention

- **Store format version.** `store.redb` has no version record and no migration path; its tables are named `blobs` and `histories`, nothing more. A deployed site cannot rebuild its store from upstream, so the first format change after deployment needs this. It is cheap now and expensive later.
- **CI runs no interop tests.** The workflow installs neither a capable `sqv` (1.6, with ML-DSA) nor `xorriso`, so the PQC cross-checks and the ISO round trip skip in CI as they do here.
- **An operator guide.** DESIGN, protocol and modes describe the system; nothing tells an operator what to run, on which machine, in what order.
- **Packaging.** systemd units (timer for `sync`/`export`, service for `serve` or `site run`), log rotation for the wishlist and blocked logs.
- **Portability of the media station.** `free_space` is Unix only; a Windows media station is plausible (proposal §2, "either").
- **A licence,** which is still unchosen (§11.2).
- **Test hygiene.** Some tests leak temporary directories (`agm-resume-*`, `agm-read-*`).

### F9. Parsers written ahead are unverified

The seven source crates were written before their phases, against documentation. Each phase should start by running its parser on a real, current upstream sample, and keep that sample as a test fixture.

### F10. Documents drift from the code

DESIGN §5.3 promises a node cache that does not exist (R21); the proposal cited two wrong sections, and R22 still pointed at the wrong section of the proposal (fixed with this review). Phases end "with the docs matching the code", but nothing checks it. A short read of DESIGN's claims against the code at the end of each phase would have caught both.

## 4. Revised plan (proposed)

| Step | What | Replaces |
|---|---|---|
| **0. Now** (small) | R21 node cache, R22 benchmark; store format version (R23); `sqv` 1.6 and `xorriso` in CI, leaked temp dirs (R24); check C5: a synthetic store with a million small blobs and 100 GB of large ones, timing import, export, GC and `verify` | — |
| **2a. cargo, explicit** | the cargo source with explicit lists, pins and lockfiles, closure, the filtered sparse index; a test where a real `cargo fetch` resolves a lockfile against the mirror; determinism per F6. Alongside it: `agm static` and its equivalence test, with the cargo index as its first large consumer, and `site run` with health and `Cache-Control` | phase 2 (part), proposal steps 2–3 |
| **2b. apt, full mode** | Debian, then Ubuntu, full suites; `InRelease` checked on the fetch host (C4 moves here); a real `apt-get update && apt-get install` test; the scale test on a real suite | phase 5 (part) |
| **2c. planner** | popularity from the db-dump, version policies, budget, stickiness, `drop`, `--dry-run`, `--explain` | phase 2 (part) |
| **3. toolchains** | `github-release`, `rustup`, `uv` (C3), each with a real-client test | phase 3 |
| **4. PyPI** | as planned, with a real `pip install` and `uv sync` test | phase 4 |
| **5. git** | bundles, kept and hidden refs, `git http-backend`, cgit or gitweb, LFS | phase 6, viewer replaced |
| **6. feedback mode** | state and repair lines, catch-ups, `report.json`, `--review`, `--scan`, `--have`, `redact` | phase 2 (part) |
| **7. hardening** | split hosts with rebuild-and-check; apt subset mode and the pinned-versions repository; pass-through items | phase 7, phase 5 (part) |
| **when a deployment asks** | the CA modes and `ca export` (proposal §7); role builds through features; `replica/1`; `--listen-plain`; `cosign --signature`; large blobs on object storage; the DNS responder; a diode sender; re-signed apt indexes; more ecosystems | proposal steps 4–9, phase 7 (part) |

Each step ends with: a real client test, its sources in the determinism test, a parser fixture from real upstream data, and a read of DESIGN against the code.

## 5. To decide

1. Adopt the revised order of §4, in particular apt full mode as step 2b and feedback mode after the ecosystems.
2. The CA modes, role builds and replica wait for a deployment that needs them, instead of going before phase 2.
3. Role separation through Cargo features of one binary, rather than separate binaries.
4. Under decision 22: the DNS responder, the diode sender and re-signed apt indexes move to "on request"; cgit or gitweb replace `agm`'s own git viewer.
5. R23 (store format version) and R24 (CI interop tools, temp dirs) are defects and can be done now.
