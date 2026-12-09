# Tasks: review of the phase 1a first wave

Status: **open**. This review covers commits `1f9cc06`, `fdbc1c1` and `81b1632` (the planner, `agm-core` store, `agm-archive` options and compression). Clippy pedantic, fmt and the 25 unit tests pass; the issues below are behavioural.

Read `AGENT.md` first. Each task names the files, the problem, the fix and how to know it's done. Tasks are ordered by priority within each crate; crates are independent and can be done in parallel. Update the docs in the same change when a task says so, and tick the box here when done.

## agm-core: blob store (`crates/agm-core/src/store.rs`)

- [x] **S1. Durable file writes.**
  - *Problem:* `insert_file` renames the temporary file without `fsync`. After a crash a blob can exist under its final name with incomplete content.
  - *Fix:* `sync_all()` the temporary file before the rename, then `fsync` the shard directory after it (on Unix, open the directory and `sync_all()`).
  - *Done when:* the write path is temp file → write → `sync_all` → rename → directory sync. A comment cites protocol §2.

- [x] **S2. Transactions and batching.**
  - *Problem:* every small blob insert opens and commits its own `redb` write transaction, one `fsync` each. That cancels the reason for the database (DESIGN §3.1, decision 20), and an applied transition can't be one transaction (protocol §6.3).
  - *Fix:* add a write-transaction API, e.g. `store.begin_write() -> WriteTxn` with `insert`, `remove` and `commit`. Many inserts share one commit. Metadata tables (state, `M`, kept roots, live pointers) will join the same transaction later. Large files are written and synced before the commit that records them; an uncommitted file is garbage that GC removes.
  - *Done when:* 10,000 small inserts in one transaction cost one commit. A test drops a `WriteTxn` without committing and nothing is visible.

- [x] **S3. Streaming insert.**
  - *Problem:* `insert(&[u8])` needs the whole blob in memory. Toolchains and LFS objects can be several GB.
  - *Fix:* add `insert_reader(expected: &Hash, expected_size: Option<u64>, reader: impl Read)`. Copy to the temporary file while hashing; reject on a size or hash mismatch; choose inline or file by size. This removes the need to re-read the temporary file. Keep `insert(&[u8])` as a thin wrapper.
  - *Done when:* a test inserts a blob larger than `inline_max` from a reader without buffering it. A wrong size or hash leaves no file and no entry.

- [x] **S4. Linear `list()`.**
  - *Problem:* `list()` calls `Vec::contains` in a loop, which is quadratic. It's unusable with millions of blobs.
  - *Fix:* collect into a `BTreeSet`, or merge two sorted lists. Better still, return an iterator, since GC and verify will walk it.
  - *Done when:* there's no `contains` in a loop, and listing 100,000 blobs in a test is fast.

- [x] **S5. Concurrent readers.**
  - *Problem:* writes take `&mut self`, so the server can't read while an import writes. `redb` allows that (DESIGN §11.1).
  - *Fix:* take `&self` everywhere; `redb::Database` is `Sync`. Make `Store` `Send + Sync`, and assert it in a test.

- [x] **S6. Binary hash type.**
  - *Problem:* hashes are `String`s, so 64-byte database keys instead of 32, and nothing stops a malformed or uppercase hash.
  - *Fix:* a `Hash([u8; 32])` newtype with `from_hex` (lowercase only, exactly 64 characters), `to_hex` and `Display`. Use it as the `redb` key and throughout the API; `sha256_hex` becomes `Hash::of(bytes)`.
  - *Done when:* the public API takes and returns `Hash`. Invalid hex is rejected at parse time.

- [x] **S7. Cheap `contains`.**
  - *Problem:* `contains` reads the whole value from the database.
  - *Fix:* test key presence without copying the value (`table.get` and drop the guard without calling `value()`, or keep a key-only index table).

- [x] **S8. Configurable `inline_max`.**
  - *Problem:* only `DEFAULT_INLINE_MAX` exists, but DESIGN §3.1 says it's configurable.
  - *Fix:* `Store::open_with(root, StoreOptions { inline_max })`. `open` uses the default.
  - *Watch out:* a blob's location then depends on the setting at write time, so `get`, `contains` and `remove` must check both places, as they do now. Add a test that changes `inline_max` between two opens.

- [x] **S9. Leftover temporary files.**
  - *Problem:* temporary files from a crash (`.tmp-*`) stay forever. Their names (`hash` + pid) also collide when two threads write the same blob.
  - *Fix:* add a per-process counter or random suffix to temporary names. `Store::open` removes stale `.tmp-*` files, or `agm gc` does (document which).

- [x] **S10. Missing tests.**
  - reopening the store returns the same blobs;
  - a blob of exactly `inline_max` bytes goes to a file, and one byte less goes inline;
  - removal of inline and file blobs;
  - a crash simulation: a temporary file left behind is never listed and is cleaned up.
  - Tests should use a fresh directory per test (`tempfile` as a dev-dependency is fine) and clean up.

## agm-archive: compression (`crates/agm-archive/src/compression.rs`)

- [x] **A1. Use `infer` for magic-byte detection.**
  - *Why:* the hand-written table has two bugs: MKV is never detected (the code checks MP4's `ftyp`, but MKV starts with `1A 45 DF A3`), and the RPM magic is wrong (`ED A0 8E DB` instead of `ED AB EE DB`). `infer` with `default-features = false` is one pure-Rust crate with no dependencies. It identified every format of protocol §5.4 correctly (tested 2026-12-09); `file-format`, also dependency-free, is twice the size and reports MKV only as generic EBML.
  - *Fix:*
    - add `infer = { version = "0.22", default-features = false }`;
    - `is_already_compressed` calls `infer::get` and checks the MIME type against an **explicit allow-list** owned by `agm-archive`: gzip, xz, zstd, bzip2, zip, 7z, Debian package / ar, rpm, png, jpeg, gif, webp, woff/woff2, mp4, matroska/webm;
    - other recognised types (tar, ELF, PDF, …) are **not** treated as compressed; they go through the sample rule;
    - remove `MAGIC_PREFIXES`, `has_at`, `is_webp` and `is_media`.
  - *Docs:* add `infer` to DESIGN §11.1, in the transport archives row or a new row: "magic-byte detection; the list of already-compressed types stays ours".
  - *Done when:* tests use real headers for every format in the list (including a real MKV and RPM lead), plus negative cases: plain text, tar, ELF, empty input.

- [x] **A2. Clearer names.**
  - `should_deflate` really means "go on to sampling". Rename it to `needs_sample` or drop it, since it's only `!should_store`.
  - Rename `sample_shrinks_below_90` to `sample_compresses_enough`, keeping `SAMPLE_FRACTION`.
  - Fix the test comment "922 bytes is not below…", which sits above the 921-byte case.

- [ ] **A3. The ZIP writer (next step, phase 1a).**
  - Implement the writer that combines the decisions: sample with `flate2` at level 1, deflate the whole entry, and rewind to stored if it isn't smaller (protocol §5.4–§5.5).
  - `flate2` (miniz_oxide backend) and `zip` with only pure-Rust deflate, as in DESIGN §11.1.
  - Out of scope for this review, listed so it isn't forgotten.

## agm-plan: planner (`crates/agm-plan/src/lib.rs`)

- [x] **P1. Correct version requirements.**
  - *Problem:* `Req` parsing is wrong for real metadata:
    - `1.*` matches everything, so a 2.x can satisfy a 1.x requirement and the closure is incomplete;
    - comma ranges (`>=1.2, <1.5`) are parsed as a lower bound with garbage;
    - there's no `<`, `>` or `<=`;
    - a bare `1.2.3` is treated as exact, but in Cargo it means `^1.2.3`;
    - pre-releases and build metadata are compared as text.
  - *Fix:*
    - make the planner generic over an ecosystem trait (`type Version: Ord`, `type Req`, `fn matches`), so PyPI (PEP 440) can plug in later in phase 4;
    - implement the Cargo side with the `semver` crate (no dependencies; add it to DESIGN §11.1);
    - keep the core planner free of version syntax.
  - *Done when:* tests cover `1.*`, comma ranges, bare versions, pre-releases (excluded unless requested, as Cargo does) and `0.x` caret rules.

- [x] **P2. Never break the closure silently.**
  - *Problem:*
    - if the newest matching version of a dependency is in `drop`, the dependency is skipped, so a selected version has an unmet dependency (DESIGN §7.1);
    - `closure_set` ignores unresolvable dependencies, so the budget loop can add a root whose closure is incomplete.
  - *Fix:*
    - resolution takes `drop` into account: the newest matching version that is neither yanked nor dropped;
    - if nothing matches, the dependent version can't be selected. For a mandatory entry, report it; for a root, cut it as `Unresolved`;
    - `closure_set` returns `Result` or `Option`: `None` when any dependency is unresolvable.
  - *Done when:* there's an invariant test that every selected version has every dependency met by a selected version. Run it after every `plan()` in the tests.

- [x] **P3. `drop` in the budget loop.**
  - *Problem:* `closure_set` doesn't check `drop`, so a dropped version can come back as a dependency of a popular root.
  - *Fix:* falls out of P2's resolution. Add a test where a dropped version is a dependency of a root.

- [x] **P4. Carry stickiness across runs.**
  - *Problem:* `PrevVer.since` must be "the last time this version was chosen" (DESIGN §6.3), but `PlanOutcome` doesn't return it, so the next run can't compute the window.
  - *Fix:* `PlanOutcome` returns `selected: BTreeMap<PkgVer, u64>`, the last-chosen time of each version: the reference time if it was chosen this run (mandatory, root, or closure of either), otherwise the carried `since`. A version kept only by stickiness keeps its old time.
  - *Also:* rename `now` to `reference_time` to match protocol §1.
  - *Done when:* a test runs three plans in a row. A version that stops being chosen survives until `stick` has passed since it was last chosen, then disappears.

- [ ] **P5. Yanked versions from lockfiles.**
  - *Problem:* a lockfile pinning a yanked version gets `unresolved`, but Cargo accepts yanked versions from lockfiles.
  - *Fix:* mandatory entries with an exact requirement accept yanked versions. Normal resolution still skips them.

- [ ] **P6. Report conflicts.**
  - A mandatory entry that is also in `drop` is currently skipped silently. Report it (e.g. `PlanOutcome.conflicts`), and decide which wins. DESIGN §6.3 says `drop` removes at once, so `drop` wins, but it must be visible.

- [ ] **P7. Scale the budget loop.**
  - *Problem:* each round recomputes every root's closure, which is quadratic in the number of roots. That's too slow for top-5000 with large closures.
  - *Fix:* lazy greedy. Keep a priority queue of roots by score/cost. Pop the best, recompute its marginal cost, and take it if it still beats the next entry's cached ratio; otherwise push it back. Marginal costs only shrink as the selection grows, so this gives the same result as the naive loop.
  - *Done when:* there's a test that compares lazy and naive results on random inputs (deterministic seed), and a benchmark-style test with 5,000 roots finishes in seconds.

- [ ] **P8. Determinism test.**
  - Running `plan()` twice on the same input, and on inputs with roots in a different order, must give identical outcomes (protocol §1).

## Workspace

- [x] **W1. `cargo deny`.**
  - Add `deny.toml`: licenses allow-list, advisories, bans on duplicate versions as warnings, sources from crates.io only.
  - Add it to CI with the other commands from `AGENT.md`.
  - This is also the tool for check C1 (DESIGN §11.3).

- [x] **W2. CI.**
  - Run `cargo build`, `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check` and `cargo deny check`.
  - Note `--workspace`: without it, the root package alone is checked.
  - Update `AGENT.md`'s commands to the `--workspace` forms.
