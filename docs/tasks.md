# Tasks: review of 2026-12-11

Status: **open**: R1–R17, R19 and R20 done, R18 open; R15–R17 found while doing R5. This review covers `e65f02b..6c6bad0`. The build, clippy pedantic, fmt, 508 tests and `cargo deny` all pass; the issues below are what the tests don't cover. Tick a task in the change that does it.

- [x] **R1. Import verifies signatures** (protocol §6.1 check 2, §9.2).
  - *Problem:* `agm import` never reads `volume.json.sig` or the trust store. `src/import.rs`'s roundtrip test imports an unsigned volume into a store with no trust store, and it goes live.
  - *Fix:* before staging anything, read `volume.json.sig` (bounded), and check it with `agm_sign::verify_volume_signature` against the store's trust store and policy. Reject with the protocol §6.5 codes (`bad-signature`, `untrusted-signer`, `policy-not-met`, `signature-too-old`); nothing is staged on rejection.
  - *Done when:* tests cover a signed volume that applies, and rejection of each of:
    - a missing signature;
    - an untrusted signer;
    - a `volume.json` changed after signing;
    - an empty trust store.

    The existing roundtrip test signs its volume.
  - *Done 2026-12-11:* `src/import.rs` checks before reading any archive; four rejection tests; shared helpers in `src/test_signing.rs`. The age bound is still open (R11).

- [x] **R2. Export computes the carried set** (protocol §5.1, §5.3).
  - *Problem:* `agm-export` writes every structural blob reachable from `keep`, whatever the bases, and takes the payload `files` list from its caller. Nothing implements `carried = reachable(keep) − ⋂ reachable(root_x)`, so every volume re-sends all metadata.
  - *Fix:* a function in `agm-core` (or `agm-export`) that, given `keep`, the allowed base roots and a blob source, returns the carried structural blobs and the carried payload files. `null` bases reach nothing. Export uses it for both.
  - *Done when:*
    - a release after an unchanged repository carries only the new root and the changed nodes;
    - the seed-joined-site case (DESIGN §11.3 phase 1a) passes: a blob in `#40`, dropped in `#41`, back in `#43`, reaches a site that joined at `#41`.
  - *Done 2026-12-11:* `agm_export::{reachable, present_in_bases, carried_files}`; the structural walk skips what every base reaches and doesn't descend into shared subtrees. Exact, but each base is walked in full (R13).

- [x] **R3. Import streams** (DESIGN §3.1, protocol §5.5).
  - *Problem:* import holds every blob of the volume in memory (`Collected`: `BTreeMap<Hash, Vec<u8>>`).
  - *Fix:* stream each matching entry into staging with `Store::insert_reader`, bounded by the listed size (payload) or `max_blob` (structural). Keep only hashes in memory.
  - *Done when:* a test imports a payload larger than `inline_max` with memory bounded by one entry at a time.
  - *Done 2026-12-11:* `ImportStore::receive` streams an entry to `staging/incoming/` while hashing it, and the caller keeps or drops it; commits and transitions stream staged files through `WriteTxn::insert_reader`; reachability reads one node at a time from staging. Tests: a 3 MiB payload lands in `objects/`; an altered entry leaves nothing staged. Fixed on the way: an entry with a bad ZIP checksum aborted the whole import; it is now a hole, as §5.5 says.

- [x] **R4. Downloads stream** (`agm-src-http`).
  - *Problem:* `Fetcher::get` returns the whole body as `Vec<u8>`.
  - *Fix:* return a reader (or write to a sink); `fetch` hashes while storing through `Store::insert_reader`.
  - *Done when:* the existing tests pass on the streaming API.
  - *Done 2026-12-11:* `Fetcher::get` returns a body reader; `fetch` and `fetch_resumable` copy it into a caller's `Write` sink while hashing (the prefix is hashed from a reader, not held). Fixed on the way: a `200` to a ranged request was appended to the prefix; it is now `FetchError::RangeIgnored`. Storing into the store without a known hash is left to the `sync` wiring (R5).

- [x] **R5. Wire the phase 1a loop** (DESIGN §11.3).
  - *Problem:* `sync`, `plan`, `export`, `init` and `serve` print "not implemented yet"; `agm-src-http` has no real `Fetcher`.
  - *Fix:* implement them in that order of usefulness for an end-to-end test: `init`, `export`, `serve`, then an HTTP `Fetcher` (hyper client on the rustls stack already in the tree) for `sync`, and `plan` for `http` repositories.
  - *Done when:* the phase 1a end-to-end test runs through the binary's own commands.
  - *Done 2026-12-11:* designed in DESIGN §11.3 ("The phase 1a commands"), then built: `src/online.rs` (strict `agm.toml`, online directory, release lists), `src/client.rs` (hyper + tokio-rustls client, system roots via `rustls-native-certs`, `--ca-file`, `--connect-to`), `src/online_cmds.rs` (`sync`, `plan`, `export`), `src/site.rs` (`init`, `serve`), and `agm_serve::{Lookup, SiteView}`. `src/e2e.rs` runs weekly releases with overlap 2 into two sites, one of which skips a release, then a seed into a third, then serves and fetches back over HTTPS. Fixed on the way: a site's history refused a skipped sequence number, so a skipped release or a seed could not apply (protocol §5.6); `rustls-pemfile` (now unmaintained, RUSTSEC-2025-0134) gave way to `rustls-pki-types`' PEM parser.

- [x] **R6. Advisory reasons** (`deny.toml`, DESIGN §4).
  - *Problem:* the RSA ignores say "RSA is unused", but check C4 (phase 7) will verify RSA signatures.
  - *Fix:* reword them: `agm` holds no RSA private keys, and only verifies RSA signatures; Marvin and the `crypto-bigint` issue concern private-key operations.

- [x] **R7. Progress in the plan** (DESIGN §11.3).
  - Mark each phase 1a item as done, partial or not started, and note the source crates written ahead of their phases (parsers only, no fetching).

- [x] **R8. The `x-agm-hole` header** (protocol §7.1.1).
  - `agm-serve` adds the blob hash to `410` answers in `x-agm-hole`. Specify it in §7.1.1 (useful to operators with `agm holes`), or drop it.
  - *Done 2026-12-11:* specified in §7.1.1; the `410` now also carries the "blocked in transfer" body the spec already required. The blocked log is still open (R12).

## Found while doing R1–R8

- [x] **R9. Serving streams blobs.** `agm-serve` reads a whole blob slice into memory per request (`body_bytes` → `blob_slice`); a multi-GB toolchain or LFS object costs that much RAM per client. Stream file-backed blobs from `objects/` in chunks; inline blobs are small.
  - *Done 2026-12-11:* `Store::open_blob` returns an owned, seekable `BlobReader`; `TreeView::open_range` replaces `blob_slice`; the server reads 64 KiB chunks on a blocking thread into a 4-chunk channel, with an exact `Content-Length`, and a short read cuts the connection. `http-body-util` is no longer a direct dependency.
- [x] **R10. CI runs `cargo deny`.** Already done: `.github/workflows/ci.yml` runs it through `EmbarkStudios/cargo-deny-action@v2`. The review missed it by looking only for `run:` lines.
- [x] **R11. Signature age bound** (protocol §9.2). `verify_volume_signature` has a TODO: reject a signature created more than `max_age` (90 days) before the newest accepted volume. Record the newest accepted signature time in the store, and add `signature-too-old`.
  - *Done 2026-12-11:* `Verification::created` and `agm_sign::check_age` (`MAX_AGE`); import refuses with `signature-too-old` and advances `<store>/newest-signature` (RFC 3339) after a successful import.
- [x] **R14. Times use `jiff`** (asked 2026-12-11). `agm-core`'s RFC 3339 check, `agm-pki`'s validity window and formatter, and the age bound use `jiff`; two hand-rolled civil-date algorithms are gone. `time` stays only for `rcgen`.
- [x] **R12. The blocked log** (protocol §7.1.1). Requests answered `410` should go to a separate blocked log, as `404`s go to the wishlist. Nothing records them yet.
  - *Library done 2026-12-11:* `agm_serve::http::Wishlist` is now `RequestLog`, with `wish` (404) and `blocked` (410, with the hole's hash); `respond` calls both. The log files themselves come with `agm serve` (R5).
  - *Done 2026-12-11:* `agm serve` appends to `logs/wishlist.log` (mirrored hosts only) and `logs/blocked.log` (with the hash).
- [x] **R13. Base reachability at scale.** `present_in_bases` walks each base root in full. For crates.io-sized trees, cache the reachable set per root (it never changes: roots are immutable), or walk result and bases together by path and compare node hashes, falling back to the full set only where paths differ.
  - *Measured 2026-12-11, no change:* on 150,000 files in the sparse-index layout (release build), the base walk takes 125 ms and walk plus carried files 250 ms, small next to writing a volume. The path co-walk would carry a superset (moved blobs) and a per-root cache would cost about 5 MB per root, so the exact set stays. Re-measure with the ignored test `scale_of_the_base_subtraction`.

## Found while doing R5

- [x] **R15. Export streams payload blobs.** `agm-export` reads each payload blob whole through `BlobSource::blob` (`write.rs`, the archive and tree-layout writers), one at a time; a multi-GB toolchain or LFS file costs that much memory. Give `BlobSource` a reader (as `Store::open_blob`) and stream entries into the archive writer.
  - *Done 2026-12-11:* `BlobSource::open` returns a seekable reader and its size (the store's `open_blob`; in memory by default). `ArchiveWriter::add_reader` streams an entry and returns the SHA-256 of what it wrote; the §5.4 choice reads the sample, then, when rule 3 needs the whole entry, deflates the rest into a byte counter and rewinds (protocol §5.4 note updated). ZIP64 is set per entry of 4 GiB or more. The tree layout and `read_back` stream too. Fixed on the way: a payload listed with the wrong size went into `volume.json` unchecked; it is now `Error::SizeMismatch`.
- [x] **R16. Downloads resume** (DESIGN §3.5). `agm sync` restarts an interrupted download from zero. Keep the partial file in `tmp/` per URL and retry with `fetch_resumable` and `range_from`; on `RangeIgnored`, start over.
  - *Done 2026-12-11:* `tmp/partial/<sha256 of the URL>` holds the bytes and a `.json` sidecar the URL and validator (a strong `ETag`, else `Last-Modified`). The resumed request sends it as `If-Range` (`FetchSpec::if_range`), and `fetch_resumable` accepts only a `206` whose `Content-Range` starts at the offset asked (`Headers::range_start`); otherwise `RangeIgnored`, and `sync` starts over at once. Only a broken transfer keeps the partial file; any other failure drops it. Fixed on the way: without `If-Range`, a URL that changed between two syncs would have been stored spliced from two versions, with no upstream hash to catch it.
- [x] **R17. Multi-volume exports and `--media`** (protocol §5.3, §5.8). `agm export` writes one volume however large; wire `agm_core::carry::split_across_volumes` and the media profiles.
  - *Done 2026-12-11, for phase 1a:* `agm export --volume-size` and `agm_export::plan_volumes` (DESIGN §11.3). The importer could not take carries at all, so it now keeps each verified `volume.json` in `staging/volumes/` and, after every import, applies whatever staged transition can apply, highest result first (protocol §6.3): a volume that arrives before its base or its carries applies in the run that brings them, without re-importing it. `src/e2e.rs` sends a release as two volumes, in order to one site, and backwards, after the next release, to another. Fixed on the way: `Transition::validate` refused every carry transition (a base equal to the result), against protocol §6.1 check 3; and `agm export` ignored what its read-back found, so a volume with missing or altered files was reported written. `--media` is a phase 1b item (DESIGN §11.3) and goes with R18.

## Asked while doing R15

- [x] **R18. Large payload files travel outside the archives** (protocol §5.2, §5.5, §5.8; asked 2026-12-11).
  - *Problem:* archives are split only between entries, so one payload file over 4 GiB (a toolchain, an LFS object) makes an archive over 4 GiB, against the §5.8 rule that every file stays under 4 GiB for ISO 9660, and nothing checks the rule. A scanner also sees large files only inside an archive.
  - *Design:* a payload file of `loose_above` bytes or more (default: `max_archive_bytes`, 1 GiB) is written as a plain file at its logical path `files/<hh>/<h12>-<name>`, beside the archives, so a scanner sees it whole under its readable name. Little else changes: the importer already matches plain files by logical-path suffix (§6), `read_back` already reads plain files, and `volume.json` already lists the file in `files`; `archives` lists only the archives.
  - *Only for ISO:* a file of 4 GiB or more is cut into parts of fixed size, `…-<name>.part001`, `.part002`, …, beside each other; the part size and count follow from the listed size, so nothing new is signed, and the joined file is checked against the listed `sha256`. A part is opaque to a scanner, so the receiving side joins parts before scanning (an `agm join <volume dir>` step, or the importer joins in staging); a missing part makes the file a hole. exFAT and NTFS have no 4 GiB limit, so files are never cut there.
  - *Check:* export refuses a volume whose files break §5.8 for its media profile, instead of writing it.
  - *Done when:* protocol §5.2, §5.5 and §5.8 say this; a test with a small `loose_above` writes a plain file beside the archives, imports it, and turns it into a hole when a scanner removes it; a test with a small part size cuts, joins and imports a file.
  - *Plain files done 2026-12-11:* `WriteOptions::loose_above` (default 1 GiB, the archive size) writes a large payload file as a plain file beside the archives, through `.tmp` and a rename, skipped on resume when already whole; `read_back` checks it; import finds it by its logical path (R20). Protocol §5.2 and §5.5 say so. Tests: export, read-back of an altered copy and its rewrite; import of a volume whose payload is all loose, and of the same volume after its loose file is removed. **Still open, with `--media` in phase 1b:** the parts for files of 4 GiB or more on ISO, and the §5.8 check that refuses a volume its medium cannot hold. A removed loose file becomes a hole (`a_payload_file_beside_the_archives_imports`).

## Found while doing R16

- [x] **R19. `agm serve` honours `If-Range`** (protocol §7.1.1). The site server answers `Range` but sends no `ETag` and ignores `If-Range`. A path's leaf changes when a new snapshot goes live, so a client that resumes a download across the change gets a file spliced from two versions. Send the leaf's hash as a strong `ETag` (it already identifies the bytes), and answer a `Range` whose `If-Range` matches neither that `ETag` nor `Last-Modified` with the whole leaf (`200`), as RFC 9110 §13.1.5 says.
  - *Done 2026-12-11:* leaves carry their quoted hash as `ETag` (protocol §12 already said so); a non-matching `If-Range` drops the range and sends the whole leaf; `If-None-Match` answers `304`. Fixed on the way: `Last-Modified` went out as RFC 3339, which is not an HTTP date; it is now formatted by `jiff` (RFC 9110 §5.6.7). Protocol §12 spells out all three.

## Found while doing R18

- [x] **R20. Import finds files as protocol §6.1 says.** The importer read only the archives `volume.json` lists, and matched entries by their exact path. So a `layout = "tree"` volume imported nothing, and neither did an archive a scanner extracted below the volume or repacked under another name, although §6.1 and §5.5 promise all three work.
  - *Done 2026-12-11:* import walks every file under the volume directory. A file whose last three path segments are a listed payload path or a `meta/<hh>/<h12>-…` path is a candidate as it is; any other ZIP or tar, recognised by content (`Source::sniff`), is read entry by entry under the same rule. Each candidate is bounded by its own listed size, or `max_blob`. A tree-layout volume had no `max_blob` to bound structural reads, so it now lists one `meta` entry naming the `meta` directory (protocol §5.3). Logical paths ending in `/` are refused. Tests: a tree-layout volume, and one whose payload archive was extracted and whose meta archive was renamed, both import whole.

## Found while sizing the server (docs/proposal-roles.md §10)

- [x] **R21. Cache decoded tree nodes in `agm-serve`** (DESIGN §5.3). DESIGN promises hot nodes cached in memory and a walk of a few binary searches. `TreeView::find` reads each node from redb, decodes it whole, and scans its entries linearly on every request. Nodes are immutable and named by hash, so a bounded cache of decoded nodes needs no invalidation; directories are sorted, so the lookup can be a binary search.
  - *Done 2026-12-11:* `agm_serve::cache::NodeCache`: decoded nodes by hash, bounded by encoded bytes (64 MiB by default) with two generations, an approximate LRU with no dependency in which a node in use is never evicted. `agm serve` shares one cache across every repository's view. `TreeView::find` walks iteratively and binary-searches both directory entries and bucket children. Tests: the cache's bound and promotion, every entry of a 586-entry directory found and absent names not, and a second lookup and a second view reading no node from the store.
- [x] **R22. Benchmark `agm serve`**: requests a second for small files, MB/s for large blobs, TLS handshakes a second, with and without R21, on a known machine. The capacity estimate of `docs/proposal-roles.md` §10 rests on it.
  - *Done 2026-12-11:* `src/bench.rs`, an ignored test (`cargo test --release --bin agm bench -- --ignored --nocapture`, tunable through `AGM_BENCH_*`): `agm serve`'s stack over a real store, driven by an in-process `hyper` client over `tokio-rustls` on its own runtime. **It found a bug:** the server never set `TCP_NODELAY`, so on a keep-alive connection every response waited about 40 ms for the client's delayed ACK, which capped small files at about 900 requests a second over 32 connections. Fixed in `agm_serve::server::serve`. Results on 2 of 4 Haswell cores, with 50,000 small files and a 256 MiB blob: 37,000 requests a second with the node cache, 11,000 without it, 1.8 GB/s for the large blob, and 1,200 handshakes a second. Recorded in the proposal's §10.

## Found in the plan review (docs/review-plan.md §3, F8)

- [x] **R23. Version the store format.** `store.redb` records no format version, so a later change has no safe way to detect an old store or migrate it, and a deployed site cannot rebuild its store from upstream. Record a version in a `meta` table at `agm init`, refuse a store whose version is unknown, and give migrations one place to run.
  - *Done 2026-12-11:* `agm_core::store::FORMAT_VERSION` (1) is written to a `meta` table by every open, in the transaction that creates the tables; a store without the record (made before) is format 1. A newer format is refused with `Error::UnsupportedFormat` and left untouched; an older one runs `migrate` (empty for now) in the same transaction. DESIGN §3.1. Tests: a new store records its format, an unversioned store keeps its blobs and gets format 1, a newer format is refused and left alone.
- [x] **R24. Interop tests in CI, and test hygiene.** CI installs neither `sqv` 1.6 (with ML-DSA) nor `xorriso`, so the PQC cross-checks and the ISO round trip skip there. Install both in the workflow (the `sqv` build line is in DESIGN §11.3, check C2). Fix the tests that leak `agm-resume-*` and `agm-read-*` temporary directories.
  - *Done 2026-12-11:* CI installs `xorriso` and `sqv` 1.6 and runs the tests with `AGM_REQUIRE_INTEROP=1`, under which a missing or too old tool fails the test instead of skipping it. Run locally with an unpacked `xorriso` 1.5.6 and `sqv` 1.6.0: all 614 tests pass, the ISO round trip included, for the first time. The new dev-only crate `agm-testutil` gives `TestDir`, removed on drop; the leaking helpers of `agm-core`, `agm-archive`, `agm-import` and the online GC and verify tests use it. A full run under an empty `TMPDIR` now leaves nothing (it left 75 directories).

## Found by check C5, the scale check (DESIGN §11.3)

Run: `cargo test --release --bin agm scale_check -- --ignored --nocapture`, sized by `AGM_SCALE_*` (`src/scale.rs`). Figures in DESIGN §11.3.

- [x] **R25. Commit a volume's structural blobs in one transaction.** `agm import` moves each reachable structural blob into the store with `commit_staged`, one write transaction and one fsync each. Thousands of small copy-on-write commits fragment the database: at 20,000 files the site holds 6.7 MB of data in 62 MB of pages, the online store 9.8 MB in 14 MB. Commit them with the transition's blobs, in the transaction `apply` already makes (DESIGN §3.1), or in one transaction of their own.
  - *Done:* `ImportStore::commit_staged_all` commits the reachable structural blobs in one transaction (nothing if one is not staged), and `agm import` uses it. The cause given above was wrong: a full import has few structural blobs, and the bloat came from redb itself. A value over one 4 KiB page costs about 2.5 times its size, and small values inserted beside it 10 times theirs. `DEFAULT_INLINE_MAX` is now 3 KiB, and the scale test's index files have registry-like sizes. At 20,000 files: site pages 218 MB → 15 MB, peak memory 469 → 95 MiB (DESIGN §11.3, C5). Files from 3 KiB up now cost a file and its fsyncs, which R26 has to account for.
- [x] **R26. Stage small blobs in the database.** Every payload blob passes through `staging/blobs/<hh>/<hex>`: a file, a file fsync, a rename and a directory fsync, even for 300 bytes. That is the per-file cost DESIGN §3.1 chose redb to avoid, and a million inodes in staging. Stage blobs under `inline_max` in a staging table (or a `staging.redb`) in batched transactions; keep files for large ones.
  - *Done:* staging is now a `Store` of its own at `staging/blobs/` (`agm_import::staging::Staging`). A received blob under the inline limit is held in memory and written in batches of up to 8 MiB, one transaction each. A larger one streams to `staging/incoming/` and is renamed into the staging store by `Store::adopt_file`. Every read flushes first, and so does `stage_volume`, so a staged volume's blobs are durable. `ImportStore::keep` replaces `Incoming::keep`; removals and pruning take one transaction. At 20,000 files the import went from 8.5 s to 8.1 s. With every fsync disabled it takes 7.5 s, so on this disk fsyncs are not what the import waits on (R28, R30).
- [x] **R27. GC must not read blobs to check them.** `mark_node` tests a leaf with `Store::get`, which reads the whole blob, large ones included (a 4 GiB blob is a 4 GiB allocation); the sweep reads each removed blob for its size. Use `contains` and the file's length.
  - *Done:* `Store::size` reads an inline blob's length or a file's metadata. Site GC marks leaves with `contains` and sizes removed blobs with `size`; online GC sizes them with `size` too. Both sweeps now remove in one write transaction instead of one per blob.
- [x] **R28. Walk in one read transaction.** GC, verify and the export's carried-set walk open a read transaction per blob. From 100,000 to 300,000 files, site GC grew 40× and verify 47×. Walk with one transaction (a `Store::reader()`), and visit large blobs in path order. Measure again after R25.
  - *Done:* `Store::reader()` returns a `StoreReader` over one read transaction (`get`, `contains`, `size`, `open_blob`, `list`), and `agm_export::BlobSource` is implemented for it. Site GC's mark, site verify, online GC's mark, online verify and the export's plan and volume writing each read through one. Site verify collects the leaves during the walk and hashes each once afterwards, in hash order, which is both the database's key order and the order of `objects/`. From 100,000 to 300,000 tiny files, site GC went from 0.3 s to 1.5 s and verify from 1.1 s to 2.9 s; before, they went from 1.5 s to 62 s and from 2.4 s to 114 s (DESIGN §11.3).
- [x] **R29. Size the redb cache.** Every open store takes redb's default cache of up to 1 GiB, and `import` and `serve` may hold two stores. Make it an explicit option with a default sized for a small server, and document it.
  - *Done:* `StoreOptions::cache_bytes`, default `DEFAULT_CACHE_BYTES` (64 MiB), and the global flag `agm --db-cache <MiB>`, which sets the default for every store the process opens (`agm_core::store::set_default_cache_bytes`). Documented in DESIGN §3.1 and in `agm --help`.
- [x] **R30. Bound memory per blob in export and import.** The process peaked at 848 MiB for 300,000 files with the cache capped at 64 MiB: roughly 2–3 KB per blob in the volume's file list, the carried set and the staging sets. Find the largest holders and stream or compact them, so that a million-file cargo or PyPI index fits a small machine.
  - *Done, in part:* the largest holders were JSON trees. A `serde_json::Value` costs about 1 KB per listed file, and `volume.json`, the history and the fetch index list every file. `cjson::to_cjson_with` writes chosen values piecewise, and `cjson::from_cjson_with` hands array items to an `ItemSink` as they are parsed. `Volume`, `History` and `FetchIndex` use them for their per-file lists, and so does `Transition::tid`. The output is byte-for-byte the same; the golden files pass. `trust_chain::apply` read the whole manifest into a tree to get two fields; it now deserializes only those. Measured at 100,000 files with a counting allocator (heap peak above what was live before the step):

    | Step | Before | After |
    |---|---|---|
    | plan | 130 MiB | 90 MiB |
    | writing the volume | 139 MiB | 81 MiB |
    | recording the export, signing, parsing the manifest | 130 MiB | 85 MiB |
    | applying the import | 113 MiB | 44 MiB |
  - *Still open (R32):* the export holds the file list three times (the transitions, the volume plans, the built manifest), and the import holds its collected sets and its expected paths, about 170 bytes per file each. `History::validate` clones each record's files to validate them. A history is one redb value rewritten whole on every export. At a million files the peaks would be about 1.3 GB, which fits a machine with 4 GB but not a small VM.
- [ ] **R32. Hold the file list once.** What R30 left: one copy of the file list in export (moved from the transitions into the plans and the manifest, or shared), the import's collected sets keyed by hash only, `History::validate` without cloning files, and a history no longer rewritten whole for each export (one redb entry per transition record). Measure as R30 did: a counting `#[global_allocator]` in the test binary and heap probes between the steps, added for the measurement and not kept.
- [ ] **R31. Rerun C5 at full size** — a million small files and 100 GB of large ones — on a machine with the disk, after R25–R30, and record it in DESIGN §11.3.

# Plan: finish phase 1 (asked 2026-12-11)

What DESIGN §11.3 lists for phases 1a and 1b and the code does not do yet. One commit per item, with its tests and its docs; each is ticked here when done.

## Phase 1a

- [x] **P1. Staging retention** (protocol §6.4). `agm import --drop-pending` on the CLI, and staged volumes dropped 90 days after they were staged, with the staged blobs no remaining volume lists.
  - *Done:* `ImportStore::prune_staging` runs after every import (`--pending-retention`, default 90 days); `--drop-pending` empties staging. Fixed on the way: staging copies of applied files were never removed, so every payload was stored twice; and `agm gc` could delete the structural blobs a waiting volume had brought, which it now keeps.
- [x] **P2. Online history retention and GC** (DESIGN §3.5). `[history] retention` trims each history to its window (the latest snapshot always stays); `agm gc --online` removes payload blobs no kept root reaches, and structural blobs only after `metadata_retention` (default 3 years).
  - *Done:* `src/online_gc.rs`; retired snapshots go to `retired.json`; the snapshots of the last `overlap` releases stay as bases; `[history]` values are checked when the configuration is read. `agm_export::structure` walks a root without its leaves.
- [x] **P3. `agm verify --online`** (DESIGN §3.5, scrub). Re-hash every blob of the online store; re-fetch a corrupted one while its URL still serves the same hash.
  - *Done:* `src/online_verify.rs`; it also reports blobs a kept snapshot reaches that are missing, and re-fetches those the same way.
- [x] **P4. Serving: HTTP/2, hosts and DNS snippets** (DESIGN §5). HTTP/2 through ALPN beside HTTP/1.1; `agm serve --print hosts|dnsmasq|unbound --address <ip>` prints the names the site serves in each form.
  - *Done:* ALPN offers `h2` then `http/1.1`; over HTTP/2 the host is the `:authority`. The flag is `--print-dns`, with BIND as a fourth form (`agm_serve::dns`). The built-in responder (`agm serve --dns`) stays out of phase 1, as §11.3 lists only the snippets.
- [x] **P5. The phase 1a tests still missing** (DESIGN §11.3):
  - golden files for every JSON format and the tree-node encoding against the spec;
  - determinism: same inputs and reference time give byte-identical roots, bundle ids and `volume.json`;
  - a crash injected mid-import leaves the previous state intact;
  - signatures cross-checked with `sqv` (skipped when it is not installed);
  - end to end: a removed payload file is a hole, served `410`, then a late copy fills it; a replayed old volume is ignored; an export into a directory, interrupted and resumed.
  - *Done:* golden formats, determinism and the crash tests were already in `tests/`; added `agm verify` catching a corrupted leaf (and verify now hashes leaves streamed, not in memory), the `sqv` cross-check, and `e2e::holes_late_copies_replays_and_a_resumed_export`. Found on the way: a replayed old volume was reported `waiting`, because `ImportStore::apply` checked the bases before the sequence; it is `ignored` now. The installed `sqv` 1.3.0 (sequoia-openpgp 2.0, Nettle) verifies our v6 Ed25519 signatures but has no ML-DSA, so algorithm 30 is checked only where `sqv` has it.

## Phase 1b

- [x] **P6. Check C2:** two v6 keys, concatenated signatures, `sqv --signatures 2`; rPGP parses the file. Result written into DESIGN §4.
  - *Done:* passed; the outcome is in DESIGN §11.3 under the check itself. Algorithm 30 needs a recent `sqv` (1.6 with RustCrypto passes); Debian's 1.3 checks the v6 encoding with Ed25519 keys only.
- [x] **P7. Groups, quorum policies and `agm cosign`** (protocol §9.1, §9.2). `trust/groups.json` and `trust/policy.json`, the `accept`/`all` clauses with distinct signers per clause, and `agm cosign` appending a signature.
  - *Done:* `agm_sign::policy` and `agm_sign::verify_volume`. Import reads the site's groups and policy (one signer with algorithm 30 by default). A signer counts only if it is trusted, not revoked and within the age bound; a policy met only with too-old signatures is `signature-too-old`. `agm trust add --group`, `agm trust set-policy <file>`, `agm trust list` shows both, and `agm cosign` appends a signature once per key.
- [x] **P8. SLH-DSA-SHAKE-128s** (protocol §9.1, algorithm 32): an optional signing subkey, a signature by it beside the primary one, and the hash-only hedge policy `[30, 32]`.
  - *Done:* `SigningKey::generate_hedged`; `sign_detached` signs with every hedge subkey too; verification attributes a subkey signature to its primary signer (refusing a subkey whose binding does not allow signing). `sqv` 1.6 verifies the SLH-DSA signature alone. Added on the way: `agm keygen --user-id --secret --certificate [--hedge]`, since nothing made a key for `agm sign` before. The `slh-dsa`, `ml-dsa`, `pgp` and hash crates are optimised in dev builds: unoptimised, one SLH-DSA test signature took minutes.
- [x] **P9. Trust statements with epochs** (protocol §9.3): statements made and signed online, carried in every volume, applied offline in epoch order under the policy of their epoch; loosening waits for `agm trust accept-policy`.
  - *Done:* `agm_sign::statement` (format, signed body, `apply_chain`, a conservative strictness check) and `src/trust_chain.rs` (online list, offline state with a journal, pending loosening). `e2e::a_key_rotation_travels_in_volumes` covers a two-epoch rotation, a site that missed a release catching up, a replay skipped and refused by the revoked key, an immediate tightening, and a loosening held for the operator. The encoding details the protocol left open are now in protocol §9.3.
- [x] **P10. Manual digest** (modes.md §3.1): `agm sign` prints a short digest of `volume.json`; `agm import --expect-digest` compares it.
  - *Done:* 100 bits of SHA-256 as `XXXXX-XXXXX-XXXXX-XXXXX` in Crockford base32, enough against a second-preimage search by whoever holds a signing key; the comparison ignores case, hyphens, spaces and look-alikes.
- [x] **P11. `agm import --watch`** (protocol §5.7): a landing directory, settling, late arrivals.
  - *Done:* `src/watch.rs`, one pass per `--interval` or `--once`. `e2e::a_watched_landing_directory_settles_and_takes_late_files` covers files arriving in stages, a duplicate carousel pass, a volume settled by timeout with a hole, and the late copy that fills it. The protocol's default settle of "one cadence period" became one day, since the offline side does not know the cadence.
- [x] **P12. Media profiles** (protocol §5.8, R18): `agm export --media exfat|ntfs|iso:<capacity>`, the §5.8 checks, parts for files of 4 GiB or more on ISO, and `agm iso` through `xorriso` (its test skipped when it is not installed).
  - *Done:* `agm_export::media` (profiles, sizes, the checks before and after writing) and `agm_export::parts` (names, the cutter, the joined reader); export, read-back, `agm copy` and import all read parts. `agm join` and `agm iso` in `src/media_cmds.rs`. Free space comes from `statvfs` through `nix`, already in the tree via `zip`. Tests: profiles and sizes; a cut file read back, damaged, rewritten; an ISO volume whose archives could reach 4 GiB refused; parts scattered below a volume imported, joined by `agm join`, and a lost part a hole; an export for a too-small ISO refused, for a CD and exFAT written and imported. `xorriso` is not installed here, so only the image step's not-installed error is tested.
  - *Fixed on the way:* `agm copy` checked payload files only inside archives, so a loose file beside them (R18) was reported missing, and read every entry whole into memory; it now uses `read_back`, which streams.
  - *Still open:* a single file bigger than a whole volume is refused; letting it travel in parts across volumes would need the parts listed in `volume.json`.
- [x] **P13. Bootstrap and `agm self-update`** (protocol §9.4).
  - *Done:* `src/bootstrap.rs`: `agm bootstrap` writes the binaries, `signer.pgp`, `SHA256SUMS` and its signature, and a README; `agm self-update` finds the platform's binary in the live snapshot of `agm` and replaces the running one atomically. `e2e::a_fresh_site_bootstraps_from_the_first_medium_and_updates_agm` checks the directory (sums, modes, signature, and `sqv` 1.6 when `$AGM_SQV` names one), trusts the signer on a fresh site, imports a release of the `agm` repository, and updates a binary, then finds it current.
- [x] **P14. The phase 1b tests** (DESIGN §11.3) not covered by P6–P13.
  - *Done:* each test DESIGN §11.3 lists, and where it is: concatenated signatures with `sqv --signatures 2` (`agm_sign::tests::check_c2_concatenated_signatures`, P6); a replayed trust statement skipped, a site that missed a rotation catching up, and a loosening that waits (`e2e::a_key_rotation_travels_in_volumes` and `agm_sign::statement::tests`, P9); files arriving shuffled and duplicated (`e2e::a_bundle_landing_shuffled_and_duplicated_settles_whole`, new: a bundle of carry transitions over several volumes, landing last volume first, payload before manifests, every file twice; also the first e2e import of a multi-volume bundle); ISO round trip (`e2e::an_export_for_a_medium_is_sized_and_checked_for_it`, now extracting the image with `xorriso` and importing it, where `xorriso` is installed); bootstrap of a fresh store (`e2e::a_fresh_site_bootstraps_from_the_first_medium_and_updates_agm`, P13).
  - *Not run here:* the ISO round trip, since `xorriso` is not installed on this machine.

