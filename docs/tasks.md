# Tasks

The plan's next steps, broken into tasks, and other open work. The phases are planned in DESIGN §11.3; the tasks here are how they get done. Each task is one commit, with its tests and its docs, and moves to the Done log in that commit. Work that waits for a deployment stays in DESIGN §11.3, "When a deployment asks".

**Order.** Phase 2a closes (A14; A13 was moved to DESIGN §11.3, "When a deployment asks"); B1, a written study, can go beside it. R36 comes before phase 2b. R31b, on a machine with the disk, comes before a site mirrors a full apt suite. D1–D3 come before the first deployment, whichever phase brings it. R35 goes with the first push.

## Open

### Before phase 2b: the store at scale

Phase 2b mirrors whole apt suites, the first content at C5's scale (DESIGN §11.3, check C5). Only R31b needs more disk than this machine has.

- [ ] **R31b. C5's large half and the real apt suite, on a named disk.** 100 GB of large blobs (about 100 GB online, 100 GB volume, 200 GB site, so ~400 GB even sequenced) and B11's real full suite (100–150 GB, three copies) do not fit here. Run them on a machine whose free space the task states, or on a USB HDD — capacity and correctness are valid there, timings are not, and the figures say so. State the suite: the smallest real one with apt's full index set (an Ubuntu LTS `main`-only suite before Debian `main`), with its `pool/` size measured first. *Done when* the large half's figures and the real suite's disk and times are in DESIGN §11.3.

- [ ] **R36. The caches at a million files.** C5's small half (R31a) found the one step that breaks: a warm lookup costs 175.9 µs at a million tiny files against 2.7 µs at 300,000, and 184.7 µs at a million registry-like files against 2.3 µs at 100,000 — the cold pass is no worse than the warm one, so the cache is thrashing rather than cold. Site GC pays the same price twice over (21× the 100,000-file time for ten times the files, about 42 µs a blob against 20). The tree's nodes and the store's pages no longer fit the 64 MiB node cache (R21) and the 64 MiB `redb` cache (R29), and each lookup and each size check goes back to the store through a read transaction of its own. Measure with larger budgets and with one transaction per lookup, then choose: raise the defaults (a site with millions of files has the RAM), size them by store size, keep a compact index of the last tree level, or read a lookup's nodes in one transaction. *Done when* a warm lookup at a million files is within twice the 300,000-file figure, site GC is within twice its per-blob cost, the figures are in DESIGN §11.3, and `bench_serve` confirms them.

### Phase 2a: cargo, explicit (DESIGN §11.3)

Explicit lists only: pins, holds, lockfiles and drops, with closure. Popularity, budget, version policies and stickiness are phase 2c. The planner already resolves mandatory entries with closure when it is given no roots, and `agm-src-cargo` already parses index files and plans a snapshot's files. Neither has run on real data, and nothing fetches.

- [ ] **A14. Close phase 2a** (end-of-phase criteria). Read DESIGN, the protocol and `docs/modes.md` against the code, and fix what disagrees. Record the phase's status in DESIGN §11.3. Check that A1's fixtures, A6's determinism test and A11's client test all run in CI.

### Phase 2b: apt, full and explicit subset (DESIGN §11.3)

Two constraints shape this phase. A suite is much more than `Packages` and `pool/`, so it starts with a study, and code follows what it finds. And a full suite does not fit this machine (100–150 GB, stored three times, against 9 GB free), so tests use real metadata with few packages (subset), or a real suite's metadata with tiny payloads (the shrunk suite); the full size waits for a machine with the disk. Planned in detail when B1 is written; the steps are these.

- [ ] **B1. State of the art: the Debian and Ubuntu archives** (`docs/apt.md`). Before any apt code. For a current Debian release with its `-updates`, `-security` and `-backports` suites, and a current Ubuntu LTS with its pockets, and `ports.ubuntu.com`:
  - **what the archive publishes:** under `dists/`, `InRelease`, `Release` and `Release.gpg`; `Packages` per component and architecture, `binary-all` and `No-Support-for-Architecture-all`; `Sources`; `i18n/Translation-*` and `Description-md5`; `Contents-*`; AppStream (`dep11/Components-*`, icon tarballs); Ubuntu's `cnf/Commands-*`; `by-hash/`; pdiffs (`*.diff/Index`); `debian-installer/` udebs and `installer-*` images; Ubuntu's `signed/`. Each with its compressions, size for one suite, and which `Release` lists;
  - **what clients fetch:** apt's acquire targets by default and by package (apt-file, appstream, command-not-found), which compression it picks, `by-hash` use, `Acquire::PDiffs`, what happens on a `404` for each kind (fatal or ignored), `Valid-Until` and `Date` checks (`-security` has a `Valid-Until`, so a mirror served after it expires needs `check-valid-until` turned off or a fresh `InRelease`: say how this works offline), phased updates, deb822 `.sources` and `Signed-By`;
  - **what other mirror tools do:** apt-mirror, debmirror, aptly, reprepro, ftpsync, apt-cacher-ng: what each carries, what each misses, and the issues users report;
  - **consequences for `agm`:** the index kinds to carry by default and the ones to make optional, the configuration fields, how subset mode treats indexes listing absent packages (Contents, AppStream), and the sizes for budgets. Update protocol §3.3, DESIGN §7.3, §9.1 and §10 to match.

  *Done when* each claim cites its source (apt's code or documentation, the archive itself, a tool's code or issue), and the B3–B12 below are revised from it.
- [ ] **B2. Check C4:** rPGP without default features verifies Debian's and Ubuntu's `InRelease`, and rustup's `.asc`, with the real archive keyrings. If not, enable the rPGP feature it needs or verify with `sqv`, and update DESIGN §11.1.
- [ ] **B3. Real upstream fixtures, in two sizes.**
  - **In the repository:** excerpts of each index kind B1 keeps, with the real `InRelease` they hang from, for Debian and for Ubuntu, small enough for git. The parsers run on them.
  - **Fetched on demand:** a script downloading one suite's complete metadata (Debian `bookworm` main amd64, and an Ubuntu equivalent) pinned to a date from `snapshot.debian.org` and `snapshot.ubuntu.com`, into a cache outside the repository. Tests needing it skip unless `AGM_APT_FIXTURES` names the cache, and CI sets it.

  Record the dates and sizes in the fixtures' README.
- [ ] **B4. Configuration and metadata sync.** An `apt` repository: `mode`, `hosts`, `dists`, `components`, `arch`, the index kinds B1 settles on, and `pins` (subset). `agm sync` fetches every index `InRelease` lists for the configured kinds, verifies `InRelease` against the configured keyring on the fetch host, checks each index against it, and fetches the `by-hash` names too. *Done when* the sync of the B3 fixtures, served by the test's HTTPS server, fetches exactly the files B1 says.
- [ ] **B5. Subset mode from explicit lists** (DESIGN §7.3). The closure of `pins` over `Pre-Depends`, `Depends` and `Recommends`, every alternative and every provider, plus every `Essential: yes` and `Priority: required` package, within one dist set; architecture `all` and multi-arch qualifiers handled. Popcon ranking stays in phase 2c. *Done when* the closure of `curl` on the complete B3 metadata matches what `apt-get install --simulate` installs on an empty system (a subset of the closure, since every alternative is taken), and nothing apt would fetch is left out.
- [ ] **B6. Full mode:** every `pool/` file the configured indexes list, checked against `Packages` (and `Sources` if kept) as it streams.
- [ ] **B7. Snapshot and serving.** The snapshot carries the upstream indexes unchanged and their `by-hash` names (the same blobs, so no extra space); `pool/` paths are served from the retained roots within the grace period (DESIGN §3.2, protocol §12). Add apt to `tests/determinism.rs`.
- [ ] **B8. `agm holes --affected`** (protocol §7.1.1): the removed packages, and every package that needs them through `Pre-Depends`, `Depends`, `Recommends` or a first alternative.
- [ ] **B9. The shrunk suite.** A test tool that takes a suite's complete real metadata (B3) and makes a full repository with the real package and index count: every `pool/` file replaced by a minimal valid `.deb` with the same package name, version and architecture; `Packages` sizes and hashes rewritten; the other indexes kept, or rewritten where they hold `Packages` hashes; `Release` regenerated and signed with a test key. It is the input of B10's full-mode test and B11.
- [ ] **B10. Real clients.** With the test's CONNECT proxy (A11), unprivileged through apt's `Dir` options:
  - subset, on the complete B3 metadata with the real `.deb` files of the closure: `apt-get update` with no warning, then `apt-get install curl`; installing a package left out fails at download, as protocol §7.1.1 says;
  - full, on the shrunk suite: `apt-get update`, and `apt-get install` of a few packages;
  - `apt-file update` and `appstreamcli refresh` where installed;
  - a `-security`-like `InRelease` past its `Valid-Until`, with the behaviour B1 chose.

  Skip what is not installed; fail instead under `AGM_REQUIRE_INTEROP`.
- [ ] **B11. Scale, at the real package count:** the shrunk Debian suite through sync, plan, export, import, serve, GC and verify on this machine, timed beside C5's figures in DESIGN §11.3. The real full suite goes to R31b's machine: there, record its disk and times, and that is the condition for a site mirroring a full suite.
- [ ] **B12. Close phase 2b**, as A14.

### Before the first deployment (DESIGN §11.3)

- [ ] **D1. Operator guide** (`docs/operator.md`): what to run on which machine, in what order, for the small and the larger deployment of proposal §2: setting up the online side and a site, the first seed, regular releases, transport, holes and repairs, backup, and updating `agm`. Importing on a site that serves: stop `agm serve`, import, start it (one process opens the store), or serve the static tree (A12). `agm import` should say so when it finds the store open, instead of redb's "Database already open".
- [ ] **D2. Packaging:** systemd units (a timer for `sync`, `plan` and `export`; a service for `serve`, stopped around each import, since one process opens the store), log rotation for the wishlist and blocked logs, and the files' modes and owners. Document them in D1.
- [ ] **D3. A licence.** *Needs the owner's decision.* Then add the `LICENSE` file, the `license` field of every crate, and its line in `deny.toml`.

### Test hygiene

- [ ] **R37. Every test directory through `TestDir`.** R24 added `agm_testutil::TestDir`, which removes its directory even when the test panics, but most tests still build a bare `std::env::temp_dir()` path and remove it on their last line, so every failed run leaves a directory behind (nine had piled up by A15). Move them all: `src/` (`e2e.rs`, `import.rs`, `online_cmds.rs`, `trust_chain.rs`), `agm-core::store`, `agm-export` (`tests.rs`, `parts.rs`) and `agm-serve`. *Done when* `std::env::temp_dir()` appears only in `agm-testutil`, and a test made to panic leaves nothing in the temporary directory.

### With the first push

- [ ] **R35. Check the CI workflow on GitHub.** `.github/workflows/ci.yml` has never run, because nothing has been pushed. It installs `xorriso` through apt, builds `sqv` 1.6 with `cargo install`, and runs the tests with `AGM_REQUIRE_INTEROP=1`, so a missing tool fails the run. *Done when* the workflow passes on GitHub, with the ISO round trip and the ML-DSA `sqv` checks run, not skipped. Cache the `sqv` build if it dominates the run time.

## Done

Each line is one commit; `git log` has the details.

### Review of 2026-12-11 and the store at scale (R1–R34)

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
- **R30** per-file JSON lists are written and parsed piecewise, not as trees.
- **R31a** C5's small half at a million files, one-way (`AGM_SCALE_ONE_WAY=1`): the pipeline scales with the file count, lookups and site GC do not (R36); figures in DESIGN §11.3.
- **R32** the file list is held once: export moves the transitions into the plans and the manifest, the import keys its expected files by hash, `History::validate` copies nothing, and a history stores one entry per transition record (store format 2); export peak down 67 MiB and import peak 8 MiB at 100,000 files (DESIGN §11.3).
- **R33** the database is behind an internal trait (`agm-core::backend`): blobs, history document and records, format, batches, snapshots and space; only `backend/redb.rs` names redb, and the public store API and the on-disk format are unchanged.
- **R34** the store engine measured: fjall against redb through the R33 trait at 100,000 registry-like and 300,000 tiny files, `scale_check` and `bench_serve`; redb kept (DESIGN §12, decision 28) and the fjall backend and its dependency removed.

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

### Phase 2a (A1–A18)

- **A1** real crates.io fixtures under `tests/fixtures/cargo/`: `config.json`, five index files (a yanked version, renamed dependencies, target-specific and optional ones, `features2`/`dep:`, a two- and a three-letter name) and lockfiles of format 3 and 4, with tests over every shape and none reaching the network.
- **A2** a `cargo` repository in `agm.toml`: `pins` and `hold` parsed as `name@requirement` into the planner's `Dep<Cargo>`, `lockfiles` globs kept below the online directory, `dev_deps`, `drop` and `base_url`; `roots`, `budget`, `versions`, `stick` and `exclude` refused by name as phase 2c, each with a test.
- **A3** `Cargo.lock` formats 3 and 4 read: crates.io packages (registry and sparse spellings) become exact `(name, version)` entries with their checksums, while git, other-registry and workspace packages are reported and never refused; strict on unknown fields, names, versions and checksums.
- **A4** the planner's `Registry` from the index: renames by `package`, every target, every optional dependency, dev only with `dev_deps`; `syn`'s closure (four crates) pinned and closed from the fixtures, a lockfile's yanked version kept, a hold restricting to one version, and drop removing every version of a crate.
- **A5** `agm sync` for a cargo repository: `config.json`, then index files to a fixed point from the pins and lockfile entries, then every selected `.crate` checked against its index `cksum` as it streams, with the fetch index's validators so a second sync is all conditional requests; the selection is written to `selection/<id>.json`, lockfiles are expanded by a small glob matcher of our own, and an unparsable index file stops the repository by name.
- **A6** `agm plan` for cargo: the snapshot is built from `plan_snapshot` over the selection (config.json, one raw index file per crate, `.agm-names`, and the selected `.crate` files under `static.crates.io`), with the upstream point the selection's hash; the A5 fixture's tree is asserted path by path and cargo is in the determinism test.
- **A7** `.agm-names` from the crates.io db dump: `names_refresh` (default `7d`) on a cargo repository, the dump streamed through a separate reader (no dump kept) to a sorted name-list blob and a `names/<id>.json` record; without a dump the plan names the crates its index files know and says so. Measured at 2.3 GiB and 54 s to download (DESIGN §9.5).
- **A15** a cargo snapshot's metadata travels structural: `agm_export::declared_structural` declares every `.agm-` leaf and, for `cargo`, every leaf under `index.crates.io` (protocol §3.3); export leaves them out of the payload and carries them in `meta/`. Tested end to end: a seed carries four `.crate` files as payload, and a site that receives it without `payload/` goes live with four holes. Before, the index files travelled as payload, so removing them broke the snapshot instead of making holes.
- **A8** overlay trees: `agm_src_cargo::filter_index` keeps the index lines whose `.crate` (by `cksum`) is present, then drops versions with an unmet normal or build dependency (optional ones count, dev ones never) until nothing changes; `agm_import::overlay::build` makes the tree; the state records `overlay` (written only when set, so other documents are unchanged), built before a root goes live, on `activate`, and again when the missing set changes; GC keeps it. Tested on the real fixtures end to end: one line per crate, byte-identical; no payload, no file; without `quote`, `syn` goes too; a late copy restores the overlay node for node; `activate` rebuilds it. The overlay is rebuilt whole and the fixed point is quadratic in the worst case: fine at phase 2a sizes, to measure in phase 2c.
- **A9** overlays are served: `TreeView::with_overlay` answers a filtered path from the overlay tree, and a filtered path it lacks is a `404`; `agm serve` passes each repository's overlay from its state. Tested on every path of the A8 snapshot through the site's own views: the index from the overlay (never the raw file), `config.json` and the crates from the snapshot, `.agm-names` hidden; without payload, no index and the crates `410`.
- **A10** `agm verify` checks the closure rule on each overlay: `agm_src_cargo::closure_problems` (sharing the filter's line reading) reports a line that does not parse, a listed version whose `.crate` is not on the site or is a hole, and a dependency no listed version meets, naming the version and the requirement. Tested: both A8 sites pass; an overlay serving syn's raw index file fails with both kinds of problem.
- **A11** the real `cargo` against the mirror, with no network: after sync, plan, export, sign and import, the site's `agm serve` behind a CONNECT proxy in the test, with cargo trusting the site CA. `cargo generate-lockfile` resolves `syn = "3"` through the filtered index to the four mirrored versions and `cargo fetch --locked` downloads them; `syn = "=2.0.19"` and `serde = "1"` fail at resolution. The client is `$CARGO`, skipped without it unless `AGM_REQUIRE_INTEROP`. It found A16.
- **A12** `agm static --to DIR [--link hardlink|copy] [--keep N]` (`src/static_tree.rs`): what `agm serve` answers, as plain files: the pool, a new generation with its `.agm/` lists (`generation.json`, `hosts.txt`, `holes.txt`, `types.txt`, `blobs.txt`) and `.agm-index` files, then `current` and `current.txt` switched; old generations and their pool files pruned. Repositories in order, first answer wins; filtered paths from the overlay only; `.agm-` names never written; every directory `agm serve` redirects exists, even when all its files are holes. Tested: for every path of the cargo site (whole and without payload) and of the `http` site (with holes, then filled), a plain file server over `current` gives the status, bytes and type `agm serve` gives; `--keep 1` with copies leaves one generation and a pool exactly its blobs. The nginx example and `--from-log` became A17 and A18.
- **A17** `agm static web-config --nginx --to DIR --certs DIR [--listen ADDR]` (`src/web_config.rs`): nginx's configuration for the current generation: a server per host plus a default one refusing other names, holes `410` by a `map`, protocol §12's types and per-file ones, `.agm-index` and `.agm-` denial, and the certificates absent from `--certs` issued by the site CA. It names the generation, so `nginx -s reload` is the switch. Tested: the A12 equivalence test runs nginx too (CI installs it), and fails if holes answer `404`; a golden test of the whole file.
- **A18** `agm wishlist --from-log FILE [--host NAME]` (`src/access_log.rs`): common and combined lines, with `host[:port]` first or `--host`; each `GET`/`HEAD` `404` goes through `agm serve`'s own `FileLog` filter. `web-config --access-log FILE` writes that format from nginx. Tested: the parser on each form and each kind of bad line; after the nginx equivalence run, the wishlist gains exactly the lines `agm serve` would have written for the same requests.
- **A16** cargo downloads are served where Cargo asks for them: with the published `config.json` (`"dl": "https://static.crates.io/crates"`, no markers) Cargo requests `crates/<n>/<v>/download`, so `crate_url` builds that URL and the snapshot serves the file there; a volume still names it `<n>-<v>.crate` (protocol §5.2). Found by A11's real client, whose downloads got `404`s from the `<n>-<v>.crate` paths.
