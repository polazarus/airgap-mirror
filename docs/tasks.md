# Tasks

Open work that is not a phase of DESIGN §11.3. Each task is done in one commit, with its tests and docs, and ticked in that commit. The phases themselves (2a onwards) are planned in DESIGN §11.3; work that waits for a deployment is listed there under "When a deployment asks".

## Open

### Before phase 2b

Phase 2b mirrors whole apt suites, the first content at C5's scale (DESIGN §11.3, check C5).

- [ ] **R32. Hold the file list once.** R30 left these per-file costs, about 170 bytes per file each:
  - export holds the file list three times: the transitions, the volume plans and the built manifest. Move it, or share it;
  - import keeps its collected sets and its expected paths; key them by hash only;
  - `History::validate` clones each record's files to validate them;
  - a history is one redb value, rewritten whole on every export; store one entry per transition record instead.

  At a million files the peaks would be about 1.3 GB. *Done when* the scale check at 100,000 files shows the export and import peaks down by the copies removed. Measure as R30 did: a counting `#[global_allocator]` in the test binary and heap probes between the steps, added for the measurement and not kept.
- [ ] **R33. A storage backend trait in `agm-core`.** Only `store.rs` uses redb's API. Put that use behind an internal trait:
  - blobs: get, contains, size, insert, remove, list;
  - the histories and `meta` tables;
  - a write batch with commit, and a read snapshot (for `StoreReader`);
  - space statistics.

  `Store`, `WriteTxn` and `StoreReader` keep their public API, and `Error::Redb` becomes a backend error. This is a refactor with no change in behaviour or on disk. *Done when* every test passes unchanged and no redb type appears outside the redb backend.
- [ ] **R34. Measure fjall against redb.** Spike a fjall backend behind a Cargo feature (redb stays the default).
  - **Selecting the backend:** both may compile together, since features add up. The store records its backend in a marker file, and a store of the other backend is refused with a clear message, as R23 refuses a newer format.
  - **Measuring:** run `scale_check` and the serve benchmark (`bench_serve`) with each backend at 100,000 and 300,000 files, registry-like sizes and tiny ones. Compare time, peak memory and disk.
  - **Backup:** `agm backup` copies `store.redb` live, which is safe only because redb is one file that commits atomically. Note what fjall would need, a snapshot or paused writes.
  - *Done when* the figures are in DESIGN §11.3 and one backend is chosen as a decision in §12. The other backend's code is then removed; the trait stays, as the seam for a pack-file backend if R31 or serving from a separate process ever needs one.
- [ ] **R31. Rerun C5 at full size**: a million small files and 100 GB of large ones, on a machine with the disk (this one has 9 GB free). Run it after R32 and R34, with the chosen backend, and record the figures in DESIGN §11.3.

### With the first push

- [ ] **R35. Check the CI workflow on GitHub.** `.github/workflows/ci.yml` has never run, because nothing has been pushed. It installs `xorriso` through apt, builds `sqv` 1.6 with `cargo install`, and runs the tests with `AGM_REQUIRE_INTEROP=1`, so a missing tool fails the run. *Done when* the workflow passes on GitHub, with the ISO round trip and the ML-DSA `sqv` checks run, not skipped. Cache the `sqv` build if it dominates the run time.

## Done

Each line is one commit; `git log` has the details.

### Review of 2026-12-11 (R1–R30)

- **R1** import verifies signatures and the trust store before reading anything.
- **R2** export computes the carried set (protocol §5.1).
- **R3** import streams into staging; a damaged ZIP entry is a hole, not an abort.
- **R4** downloads stream.
- **R5** the phase 1a commands are wired: `init`, `sync`, `plan`, `export`, `serve`, and the HTTPS client.
- **R6** the RSA advisory reasons in `deny.toml` reworded.
- **R7** progress marked in the plan.
- **R8** `x-agm-hole` specified (protocol §7.1.1).
- **R9** serving streams blobs.
- **R10** CI already ran `cargo deny`.
- **R11** the signature age bound, `signature-too-old`.
- **R12** the blocked log.
- **R13** base reachability measured: 125 ms at 150,000 files, so the exact walk stays.
- **R14** times use `jiff`.
- **R15** export streams payload blobs; ZIP64 per entry.
- **R16** downloads resume, with `If-Range`.
- **R17** multi-volume exports with carry transitions; staged volumes apply when their base arrives.
- **R18** large payload files travel beside the archives (finished by P12).
- **R19** `agm serve` honours `If-Range`, `ETag` and `If-None-Match`; `Last-Modified` is an HTTP date.
- **R20** import finds files anywhere below the volume, as protocol §6.1 says.
- **R21** `NodeCache`: a shared, bounded cache of decoded tree nodes, and binary-search lookups.
- **R22** the serve benchmark. It found and fixed a missing `TCP_NODELAY` (about 900 requests a second became 37,000).
- **R23** the store format version, in the `meta` table.
- **R24** interop tools required in CI; `agm-testutil::TestDir` removes test directories.
- **R25** structural blobs commit in one transaction. The bloat C5 saw came from redb's page cliff, so the inline limit is now 3 KiB.
- **R26** staging is a store of its own; small blobs are written in batches.
- **R27** GC checks leaves with `contains` and sizes them with `Store::size`; each sweep is one transaction.
- **R28** walks read through one transaction (`Store::reader`); verify hashes each leaf once, in hash order.
- **R29** a 64 MiB redb cache per store, set with `agm --db-cache`.
- **R30** per-file JSON lists are written and parsed piecewise, not as trees (the rest is R32).

### Phase 1 (P1–P14)

- **P1** staging retention, `--drop-pending`.
- **P2** online history retention and `agm gc --online`.
- **P3** `agm verify --online`.
- **P4** HTTP/2 by ALPN; `agm serve --print-dns`.
- **P5** the phase 1a tests.
- **P6** check C2 passed.
- **P7** groups, quorum policies, `agm cosign`.
- **P8** SLH-DSA hedge signatures, `agm keygen --hedge`.
- **P9** trust statements with epochs.
- **P10** the manual digest, `--expect-digest`.
- **P11** `agm import --watch`.
- **P12** media profiles, ISO parts, `agm join`, `agm iso`.
- **P13** `agm bootstrap` and `agm self-update`.
- **P14** the phase 1b tests.
