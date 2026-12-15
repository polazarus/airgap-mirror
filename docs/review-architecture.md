# Architecture review

*Status: review of 2026-12-15, at `fdc5219` (phase 2b in progress: apt metadata, subset and `pool/` sync done; B7, B21, B22, B26 and the rest of 2b open). Kept as the record of the findings and the proposed follow-up tasks. It changes no format. The owner decided §5 the same day: the tasks are R55–R61 in `docs/tasks.md`, and the fetch engine is decision 39.*

## 1. Where the project stands

- 63,000 lines of Rust: 42,600 in 17 library crates, 20,700 in the `agm` binary crate (`src/`, including 2,728 lines of end-to-end tests and 399 of the scale check).
- 8 source kinds declared (`Kind`): `http` and `cargo` work end to end; `apt` syncs metadata and `pool/` but does not plan or serve yet (B7); `pypi`, `rustup`, `uv`, `github-release` and `git` have parsers and planners, no sync.
- 757 tests pass, 3 skipped (interop and the ignored scale check); `cargo build --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check` and `cargo deny check` are clean. No `unsafe`, no `TODO`/`FIXME`.
- The protocol and DESIGN are far ahead of the code in quality and are kept current. `docs/refs/` gives each kind its upstream facts and checks.

## 2. What holds up

- **The protocol and the model.** Content-addressed blobs, snapshot roots and trees, linear histories, transitions with several bases, holes, carry transitions and the offline/online split have survived every phase without a structural change.
- **Determinism.** Online planning is a pure function of inputs and a declared reference time. Clock reads sit at the command boundary (`src/main.rs`), in tests, and in certificate issuance (`agm-pki`, offline and not hashed). Iteration is ordered (`BTreeMap`/`BTreeSet`); the one `HashMap` is `agm-serve`'s cache.
- **Seams that were extracted.** `agm-core` (formats/store), `agm-archive`, `agm-export`, `agm-import`, `agm-sign`, `agm-serve`, `agm-plan` and the source crates have typed errors, strict parsers and defined public APIs. This is what lets the golden, determinism, crash and real-client tests run at all.
- **The test portfolio.** Golden formats against the spec, determinism rebuilds, crash injection, real `cargo`/`apt`-style fixtures and reference checks. The project tests the boundaries that matter.
- **Constraints held.** No new C dependency, no `unsafe`, minimal external binaries, no site state online, strict parsing of transfer media.

## 3. Findings

### F1. Most application logic still lives in the binary crate

`src/` is 20,700 lines and holds most of the application: online configuration and state (`online.rs`, 1,994), all sync and plan/export orchestration (`online_cmds.rs`, 1,618; `apt_sync.rs`, 1,675; `cargo_sync.rs`, 1,290), the volume import command state machine (`import.rs`, 1,769), the site and static tree (`site.rs`, `static_tree.rs`, `web_config.rs`), trust chain handling (`trust_chain.rs`), backup, watch, copy, media commands, bootstrap and the HTTP client (`client.rs`).

Consequences:

- **Only unit tests in the binary can reach it.** `tests/` can test public crate APIs; `src/e2e.rs` (2,728 lines) and `src/scale.rs` live inside the binary because there is no library. Any new integration test either adds to that module or shells out to `agm`.
- **Errors are strings.** There are 230 `Result<_, String>` signatures in the binary crate (against typed errors in the libraries). Where structure matters it leaks back in ad hoc: `UrlResult = Result<Option<IndexEntry>, (Option<u16>, String)>` carries the HTTP status beside a message.
- **Role builds and reuse.** Decision 25 builds one binary with Cargo features; that works, but the same code cannot be reused by a second binary or a test harness without linking the CLI crate. The parts that were extracted into crates are exactly the parts with the best testability.
- **Test hooks in production code.** `check_space` reads a test-only `static FREE` under `#[cfg(test)]`; `sync` wrappers exist only under `#[cfg(test)]`.

**Recommendation.** Move the application core into libraries and leave `src/main.rs` as clap dispatch and printing: at least `agm-online` (configuration, online directory, fetch/sync two-phase engine, plan, export command) and optionally `agm-site` (init, import command, serve setup, static tree, trust chain). Keep library errors typed; convert to messages only in `main.rs`. This is also the prerequisite for F2/F3.

### F2. Source-kind knowledge is spread across five layers

There is one `Kind` enum in `agm-core`, but no single place that says what a kind *is*. Today:

- **`CARGO_INDEX_HOST` is written five times** (`agm-core/build.rs` in tests, `agm-export/src/carried.rs`, `agm-import/src/overlay.rs`, `agm-serve/src/lib.rs`, `agm-src-cargo/src/lib.rs`, plus `src/cargo_sync.rs` as `INDEX_BASE`).
- **Filtered paths** are declared for serving in `agm-serve::is_filtered` (cargo and PyPI), implemented as an overlay builder only for cargo in `agm-import/src/overlay.rs` (which matches `Kind::Cargo` and `agm_src_cargo::filter_index` directly), and mirrored by `agm-export::declares_host` and `agm-export/src/write.rs` (content types by `Kind`).
- **Config and command dispatch** repeats the set of kinds in `online.rs` (`Repository` enum, `parse_upstream`, `view`, `phase_of`), `upstream.rs` (`Upstream`), and `online_cmds.rs` (`sync` metadata/data dispatch, `plan`).

As PyPI, rustup, uv, github-release and git arrive, each one has to touch all of those places, and nothing checks that the serving rule, the overlay builder, the structural declaration and the export writer agree. A mismatch is a subtle serving or hole bug, not a compile error.

**Layering inversion:** `agm-import` (offline side) depends on `agm-src-cargo` (online source crate, which itself depends on `agm-plan`, `toml`, `semver`) for `filter_index`/`closure_problems`. The offline trust boundary is carrying the online parser and planner dependency tree. `agm-serve` does better: it does not depend on any `agm-src-*`.

**Recommendation.** Put one per-kind descriptor (hosts, filtered paths, structural hosts, content-type rules, filtered-index derivation hook) in `agm-core` (or a small `agm-format` crate) and have serve, static tree, export, import overlay and export content-type code read the same table. Move offline derivation (`filter_index`, `closure_problems`) out of `agm-src-cargo` into an offline module/crate, or define the overlay builder as a per-kind function in the shared descriptor. Add one test that, per kind, checks the serve rule and the overlay/structural rule agree on a fixture tree.

### F3. The source-adapter seam is half in crates, half in the binary

The `agm-src-*` crates are formats, parsers, planners and closure selectors. The actual sync state machines are `src/apt_sync.rs` and `src/cargo_sync.rs`, in the binary, coupled to binary-private `Online`, `online_cmds::{UrlJob, UrlResult, sync_urls}`, `Fetcher` and `upstream::{DistSet, Languages}`. Both implement the same shape independently: `Run`, `Pending`, `Report`, `metadata()`, `Pending::data()`, `Pending::missing()`, `finish()`.

That makes the two working kinds hard to reuse outside the CLI, and the next kinds (`rustup`, `git`, `github-release`, `pypi`) will each either copy that shape into the binary or force an ad hoc refactor. `agm-src-apt::plan_snapshot` is the other symptom: the pure snapshot planner sits in the source crate, while the sync and selection that feed it sit in the binary.

**Recommendation.** Define an upstream sync trait in the new online library: `metadata(...) -> Pending`, `Pending::missing()`, `Pending::data(view)`, `finish()` (or an enum for the two-phase state), and implement it per kind in the source crate (or an `agm-online` module per kind). `online_cmds::sync` should only order upstreams/views and call the trait; `plan` should be a per-kind function behind the same trait. That shrinks `src/online_cmds.rs`, removes the two ad hoc report types from the binary, and lets unit tests of a source's sync run without the binary crate.

### F4. Two concurrency models, and thread-per-worker in the online client

The server is async `tokio` with `spawn_blocking` only for streaming bodies, which is sound. The online client is synchronous: `Fetcher::get` returns `Box<dyn Read>`, and concurrency is built by `HttpFetcher::fork()` starting a **new current-thread tokio runtime** per worker, while `sync_urls` spawns one OS thread per worker per host per call with `std::thread::scope`.

That is acceptable at the current `fetch_concurrency = 8` and a handful of hosts, but it duplicates connection pools and runtimes per host per batch, scales threads with hosts × concurrency (future apt/cargo/git fan-out), and makes cancellation, global backpressure and timeouts harder to reason about. The `Fetcher` trait cannot share one runtime or connection pool across workers.

**Recommendation.** Decide the target model before more kinds add fetch loops: either an async fetch engine on one runtime with a per-host semaphore and a small connection pool, or keep the blocking `Fetcher` but share a runtime handle/pool across forks and bound total workers globally. Whichever is chosen, make it explicit in DESIGN §3.5 and add a test that many hosts and a view with many `pool/` files stay within a bounded worker count.

### F5. Configuration stores unvalidated text and re-parses with silent defaults

`Config` keeps durations as strings (`names_refresh: String`, `HistoryConfig.retention/metadata_retention: Option<String>`) after validating them once, then re-parses at use: `history_span` returns `parse_span(text).unwrap_or_default()` and `Config::show` calls `dist_sets(...).unwrap_or_default()`. The fallback is unreachable only because an earlier validation happened elsewhere; a future edit that loosens one path degrades silently to zero spans or empty sets instead of failing. This also conflicts with the "times use `jiff`" rule at the API boundary.

**Recommendation.** Store the parsed `jiff::Span` / `Duration` in `Config` and make the `show`/plan paths return `Result` instead of `unwrap_or_default()`. Removing the test-only `FREE` hook from `check_space` by passing free space in (or testing the pure `space_refusal` only) would finish the same cleanup.

### F6. Small security-relevant helpers are copied per crate

- `url_without_scheme` exists in five source crates, with divergent signatures (`Option<String>` in pypi, `Result<_, Error>` with local error types elsewhere) and five sets of tests; `src/online.rs` has another URL checker (`check_url`, `archive_url`, `served_path`) and `src/online_cmds.rs`/`client.rs` parse hosts again.
- `read_bounded` exists twice (`src/import.rs`, `src/apt_sync.rs`), each with its own limit handling; transfer-media limits (`MAX_*`) are spread across modules.
- `write_atomic` exists three times (`src/main.rs`, `src/static_tree.rs`, `crates/agm-import/src/fsutil.rs`), with slightly different error types.
- Small validation helpers (`is_path_word`, `is_valid_*`, `parse_span`) are re-implemented where needed.

URL policy and size bounds are security controls for strict parsing; copies drift. **Recommendation:** a tiny dependency-free `agm-core` module for URL-from-https stripping/validation, bounded reads with shared error shape, and atomic writes; each source crate keeps only its kind-specific syntax.

### F7. Test architecture: good coverage, but one large binary-local test module

`src/e2e.rs` (2,728 lines) holds every scenario, including cargo sync/plan/export/import/serve; `src/scale.rs` (399) is also compiled into the test build of the binary. Splitting scenarios is manual; adding apt's real-client tests (B10) and shrunk suite (B11) will push this file past 4,000 lines. `tests/` has only crash, determinism and golden formats (1,651 lines) because it can reach only the library crates. R37 (all tests through `agm_testutil::TestDir`) is still open; `tests/crash.rs` and `tests/determinism.rs` still define their own `temp_dir`.

**Recommendation.** Move the e2e harness (fixture sources, site setup, assertions) into `agm-testutil` or an `agm-e2e` crate exposing scenario functions, and split scenarios by kind/flow. That follows from F1: once online import/site logic is in a library, integration tests need less fixture plumbing. Close R37 while touching those files.

### F8. Single-process store and snapshot-at-start serving (accepted, worth naming)

`agm serve` loads the live roots once at start and holds the redb store open; import needs the store open in its own process. The guide therefore stops `agm serve` around an import, or serves the static tree. This is a known decision (site run deferred, decision 24) and was measured; it is not a defect, but it is the main operational constraint and the reason the static tree is the preferred serving seam for a busy site. Keep it visible in the operator guide and DESIGN §11.3; do not let new serving features assume live reload.

### F9. Documentation drift is small

DESIGN, protocol, tasks and `docs/refs/` are accurate about behaviour. Spot checks found two minor drifts: `agm-serve/src/server.rs`'s module comment lists `rustls-pki-types` and `http-body` as if they were direct dependencies (they are used through `rustls` and `hyper` re-exports; neither is in `agm-serve/Cargo.toml`); `agm-src-apt::plan_snapshot` is written ahead of B7 and still names paths below the host in its own way (already listed in B7). No new defect here; keep the phase-end "docs against code" read.

## 4. Suggested follow-up tasks

As first proposed. The tasks as written in `docs/tasks.md` differ: R55 parsed config values, R56 shared helpers, R57 one description per kind (all before B7); then, after phase 2b, R58 `agm-online`, R61 an async fetch engine, R59 the sync interface, R60 the end-to-end tests by flow.

- **R55. Extract the online core into a library** (`agm-online`): configuration, `Online`, two-phase sync, plan and export orchestration; typed errors; `main.rs` keeps only clap and printing. *Done when* `src/online.rs`, `online_cmds.rs`, `apt_sync.rs` and `cargo_sync.rs` are library code with their tests, `Result<_, String>` no longer appears in orchestration APIs, and `tests/` can drive sync/plan/export without the binary.
- **R56. One per-kind descriptor.** Move host, filtered-path, structural, content-type and overlay rules into a shared table in `agm-core` (or `agm-format`); remove the duplicate `CARGO_INDEX_HOST` and kind matches from `agm-serve`, `agm-export`, `agm-import`, `agm-src-cargo` and the binary where they encode the same rule. *Done when* one test per kind checks serve, static tree, export structural and overlay rules agree, and no crate holds a second copy of a kind's host names.
- **R57. The upstream sync trait.** Move apt and cargo sync state machines behind one trait (`metadata`/`missing`/`data`/`finish`) with a per-kind `plan`; implement it in the source crates. *Done when* `online_cmds::sync`/`plan` dispatch only on the trait and adding a new kind touches one config arm and one adapter, not the sync loop.
- **R58. Shared bounded/URL/atomic helpers, and parsed config values.** `agm-core` helpers for URL validation, bounded reads and atomic writes; store `jiff::Span` in `Config` and remove `unwrap_or_default` in config consumers and the `FREE` test hook. *Done when* the five `url_without_scheme` copies and the duplicate `read_bounded`/`write_atomic` are gone, and config consumers cannot silently fall back.
- **R59. Bounded online fetch concurrency.** One runtime/connection pool with a per-host permit (or shared runtime across forks), documented in DESIGN §3.5. *Done when* a test with many hosts and many files keeps worker count bounded and a second sync still differs only in request count, not outputs.
- **R60. Split the end-to-end and scale harnesses** into `agm-testutil`/library-driven scenario modules, and close R37's `temp_dir` cleanup in the same pass. *Done when* `src/e2e.rs` is split by flow and all tests use `TestDir`.

R55–R57 are the structural ones; R58–R60 are cheap and can go alongside them or before the next kind (rustup/git) lands. None requires a format change: protocol and on-disk stores stay as they are.

## 5. Decided

The owner's answers, 2026-12-15, follow each question.

1. Whether to extract `agm-online` (R55) now, before phase 2c and the next kinds add more sync code to the binary, or defer until B7/B10/B11 have finished phase 2b. *After phase 2b (B12), before the cargo part of phase 2c and phase 3.*
2. Whether to adopt one per-kind descriptor (R56) and, if so, whether offline derivation lives in `agm-core` or stays in the source crates behind a separate offline module (breaking the `agm-import -> agm-src-cargo` edge). *One description per kind, before B7 (R57); the offline derivation in a module with no online dependency. The edge is a layering problem, not a trust one: decision 25 links one binary.*
3. Whether to keep the blocking `Fetcher` with a shared runtime/pool (R59) or move the online fetch engine to async on the server's stack. *Async (decision 39, R61).*
4. Whether `agm-online` owns the configuration types that source crates' sync adapters need, or whether `Config` stays in the CLI and adapters take small parameter structs (this decides how R57's trait looks). *`agm-online` owns the configuration; each adapter takes a small parameter struct (R58, R59).*
