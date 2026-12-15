# Tasks

The plan's next steps, broken into tasks, and other open work. The phases are planned in DESIGN §11.3; the tasks here are how they get done. Each task is one commit, with its tests and its docs, and moves to the Done log in that commit. Work that waits for a deployment stays in DESIGN §11.3, "When a deployment asks".

**Order.** Phase 2a is done (DESIGN §11.3), and cargo alone has passed its dry run (D4); R35 runs CI with the first push, and R51 comes before a site that runs an older glibc. The MVP is cargo, apt (third-party repositories and PPAs included, decision 35), rustup and git (decision 32), with the setup page (R52, decision 34): phase 2b, from B6 (B1, the study, is `docs/refs/apt.md`; B2 passed check C4; B3 holds the fixtures; B4 syncs the metadata; B5 selects the subset; B18 parses upstreams and views, B19 syncs each upstream once, B20 records the upstream on the site, decision 38, B23 split the sync into a metadata and a data phase, B24 left the overlap check to sites, and B25 made the metadata fetches concurrent, before B6 fetches `pool/`); then the cargo part of phase 2c, full and by popularity (decision 36); then phase 3 without `uv` (`github-release`, `rustup`) and phase 5 (git), each broken into tasks when it starts, the first a study that fills its pages in `docs/refs/`; then D5. PyPI, `uv` and the PyPI part of phase 2c come after. R40 measures large blobs at the size this disk allows; no test machine will hold a full mirror (decision 28).

## Open

### Phase 2b: apt, full and explicit subset (DESIGN §11.3)

Two constraints shape this phase. A suite is much more than `Packages` and `pool/`, so it starts with a study, and code follows what it finds. And a full suite does not fit this machine (100–150 GB, stored three times, against 9 GB free), so tests use real metadata with few packages (subset), or a real suite's metadata with tiny payloads (the shrunk suite). No test machine will ever hold a full suite (decision 28). The steps below follow study B1, [`docs/refs/apt.md`](refs/apt.md), whose §4 they implement.

- [ ] **B21. `Contents-source`.** Debian lists `<component>/Contents-source.gz` (apt-file's `Contents-dsc` target, for `deb-src` lines, off by default), and `select_indexes` takes it under no kind, so a client that turns it on fails `apt update`. Carry it with `contents` when `sources` is kept too, and say so in `docs/refs/apt.md` §4.2. *Done when* the real `trixie` suite with both kinds selects it.
- [ ] **B22. Sources in subset mode** (DESIGN §7.3, "Optional: source packages"). With `sources` kept, a subset also carries the source package of each binary selected: the `Source: name (version)` field of `Packages` (the binary's own name and version when absent), looked up in the `Sources` of every component of the release, since Ubuntu may publish a binary and its source in different components; optionally the closure of `Build-Depends`, `Build-Depends-Arch` and `Build-Depends-Indep`, for `apt-get build-dep`. `Built-Using` versions the suite no longer lists (285 references on Debian `trixie` and `trixie-security` main, some `404` even in `pool/`) are reported, not fetched. *Done when* the subset of `curl` on the real B3 metadata carries the sources `apt-get source` asks for, and the report names the missing `Built-Using` versions.
- [ ] **B6. `pool/` files:** fetch, in B23's data phase, every `pool/` file the configured indexes list for a full view, and the files the selections' `pool` lists for subset views (B5), each checked against `Packages` (and `Sources` if kept) as it streams, many at once through `sync_urls` (B25). The apt selection moves from the metadata phase to the data phase, saved once its files are in. The bytes of the missing `pool/` files, from `Size` and de-duplicated by hash, go into B23's space check (`check_space` in `src/online_cmds.rs`). *Done when* a store too small is refused before any `pool/` file is asked, and a `404` on a listed `pool/` file fails only its view.
- [ ] **B7. Snapshot and serving.** Its roots are `snapshot/2`, naming the upstream and the suites served as `<archive>/dists/<suite>` URLs, under the archive's base and every `also` name (protocol §3.1, B20, B24). `agm_src_apt::plan_snapshot` must change first: it names files below the host without the archive's base path (`/debian`), takes `Release`'s `Suite` (`stable`) as the directory where the archive has the configured suite (`trixie`), and plans every listed index instead of the synced selection (`selection/<id>.json`, B4). The snapshot carries the upstream indexes unchanged, under every archive name (`also`), and their `by-hash/<Hash>/<hex>` names for each hash type `Release` lists (the same blobs, so no extra space); `pool/` paths are served from the retained roots within the grace period (DESIGN §3.2, protocol §12). A request under `dists/` for an index `Release` lists but the repository does not carry goes to the blocked log with its kind (`docs/refs/apt.md` §4.2). Add apt to `tests/determinism.rs`.
- [ ] **B8. `agm holes --affected`** (protocol §7.1.1): the removed packages, and every package that needs them through `Pre-Depends`, `Depends`, `Recommends` or a first alternative.
- [ ] **B9. The shrunk suite.** A test tool that takes a suite's complete real metadata (B3) and makes a full repository with the real package and index count: every `pool/` file replaced by a minimal valid `.deb` with the same package name, version and architecture; `Packages` sizes and hashes rewritten; the other indexes kept, or rewritten where they hold `Packages` hashes; `Release` regenerated and signed with a test key. It is the input of B10's full-mode test and B11.
- [ ] **B10. Real clients.** With the test's CONNECT proxy (A11), unprivileged through apt's `Dir` options:
  - subset, on the complete B3 metadata with the real `.deb` files of the closure: `apt-get update` with no warning, then `apt-get install curl`; installing a package left out fails at download, as protocol §7.1.1 says;
  - full, on the shrunk suite: `apt-get update`, and `apt-get install` of a few packages;
  - `apt-file update` and `appstreamcli refresh` where installed;
  - a `-security`-like `InRelease` past its `Valid-Until`: `apt-get update` fails without `Valid-Until-Min` and passes with it (`docs/refs/apt.md` §4.6);
  - a client with `apt-file` against a repository without `contents`: `apt-get update` fails, and passes with `Contents-deb: no` in its sources, as the guide will say.

  Skip what is not installed; fail instead under `AGM_REQUIRE_INTEROP`.
- [ ] **B11. Scale, at the real package count:** the shrunk Debian suite through sync, plan, export, import, serve, GC and verify on this machine (the metadata and minimal `.deb` files are about 1 GB, three copies through the pipeline; state the space used), timed beside C5's figures in DESIGN §11.3. A full suite at full size is never run here (decision 28): the operator guide (D1) gives the disk it needs, from the shrunk suite's counts and a suite's measured `pool/` size.
- [ ] **B13. apt on plain HTTP** (decision 33, `docs/refs/apt.md` §4.5). Debian's and Ubuntu's default sources are `http://`: `agm serve` answers the apt hosts on port 80 as well (only those, only GET and HEAD; `--listen-http`, default `0.0.0.0:80`), and `web-config --nginx` writes the matching servers; apt's integrity comes from `InRelease`. Every other host stays HTTPS only. *Done when* a default `debian.sources` and `ubuntu.sources` work unchanged against both servers.
- [ ] **B14. Validity on the site** (`docs/refs/apt.md` §4.6). `agm status` shows, for each apt suite, the live `InRelease`'s `Date` and `Valid-Until`, and warns when `Valid-Until` has passed; the guide gives the clients' `Valid-Until-Min` from the channel's cadence and overlap. *Done when* a test's status of an expired suite says so.
- [ ] **B15. `Release` from other publishers** (`docs/refs/apt.md` §6). The parser needs one of `Suite` and `Codename`, not both, and a `.deb` path is the `Filename` below the archive's base URL, wherever it points (Docker's are under `dists/`). *Done when* the `InRelease` and `Packages` of Docker, VirtualBox and a PPA, as fixtures, parse and plan.
- [ ] **B16. Third-party repositories** (decision 35). `mode = "newest"` with `versions = N`: the newest N versions of each package, the upstream `Packages` unchanged (`docs/refs/apt.md` §6); the configured keyring travels in the snapshot as a structural `.agm-keyring`, for the setup page (R52). *Done when* a VS Code-like fixture with 300 versions plans the newest N of each package and its keyring is in the snapshot.
- [ ] **B12. Close phase 2b**, as A14.

### Before the first deployment (DESIGN §11.3)

- [ ] **D5. The guide and a dry run for the whole MVP** (decision 32). Add apt, rustup and git to `docs/operator.md` as their phases land, then dry-run the guide as D4 did: an apt subset with `apt-get install`, `rustup toolchain install` and `git clone` on the client, beside cargo. *Done when* a second run by the corrected guide goes through without a fix, and DESIGN §11.3 records it.
- [ ] **R52. The setup page** (decision 34, `docs/refs/apt.md` §7). `agm serve` answers `/.agm/` on every served name, on plain HTTP and HTTPS, and `/` on any name it does not serve: `index.html`, `ca.pem`, `trust-setup.txt`, and per repository its client files (for apt: a deb822 `.sources` with `Signed-By` and `Valid-Until-Min`, and the keyring). Built offline from the live snapshots and the configuration, deterministic, no site state beyond them; `agm static` writes the same files. The cargo part first; each later phase adds its own (apt in B13, rustup, git). Replaces copying `trust-setup.txt` by hand in the guide (§5). *Done when* a client of the D4 lab sets itself up from the page alone: CA installed, fingerprint checked, `cargo build` works.
- [ ] **R51. A static binary.** The binary needs glibc 2.39, which rules out RHEL 9 (2.34) and Debian 12 (2.36). Build for `x86_64-unknown-linux-musl` (ring builds its C with a musl compiler), check the binary has no dynamic section, make it what `agm bootstrap` ships, and run the e2e tests against it in CI. *Done when* `file` says statically linked, and the bootstrap of a release build carries it.

### References for each repository kind

- [ ] **R54. L3 checks for apt and cargo.** `scripts/refcheck-apt.sh` and `scripts/refcheck-cargo.sh`, run by hand, never in CI (they need the network and the real clients): sync a small real configuration into a scratch directory, serve it, run `apt-get update` and `install --simulate` / `cargo fetch` with source replacement against it, and print the line for the reference's verification log. Each phase closes with the L3 check of its kinds; between phases each kind is checked every quarter (DESIGN §11.3). *Done when* both scripts pass against today's upstream and their lines are in the logs.

### Store at scale

- [ ] **R40. C5's large half, at the size this disk allows.** It replaces R31b: no test machine will hold the 100 GB half or a full apt suite (decision 28). Run `scale_check` with large blobs only, sized so the three copies (online, volume, site) fit with a margin (about 4 GB of blobs, 12 GB in all, on this machine's 16 GB free), with at least one blob above ISO 9660's 4 GiB file limit if it fits, otherwise the ISO part size lowered to cut them. Record throughput and heap peak for export, import, GC and verify, and check that memory does not grow with blob size, so the full size can be extrapolated. `scale.rs` already sizes them (`AGM_SCALE_LARGE`, `AGM_SCALE_LARGE_MIB`) but builds each blob in memory, which a blob above 4 GiB cannot afford on 7 GB of RAM: make it stream them. *Done when* the figures and the extrapolation are in DESIGN §11.3.

### Test hygiene

- [ ] **R37. Every test directory through `TestDir`.** R24 added `agm_testutil::TestDir`, which removes its directory even when the test panics, but most tests still build a bare `std::env::temp_dir()` path and remove it on their last line, so every failed run leaves a directory behind (nine had piled up by A15). Move them all: `src/` (`e2e.rs`, `import.rs`, `online_cmds.rs`, `trust_chain.rs`), `agm-core::store`, `agm-export` (`tests.rs`, `parts.rs`) and `agm-serve`. *Done when* `std::env::temp_dir()` appears only in `agm-testutil`, and a test made to panic leaves nothing in the temporary directory.

### With the first push

- [ ] **R35. Check the CI workflow on GitHub.** `.github/workflows/ci.yml` has never run, because nothing has been pushed. It installs `xorriso` through apt, builds `sqv` 1.6 with `cargo install`, and runs the tests with `AGM_REQUIRE_INTEROP=1`, so a missing tool fails the run. *Done when* the workflow passes on GitHub, with the ISO round trip and the ML-DSA `sqv` checks run, not skipped. The `sqv` build is cached, keyed on its version and the runner image, and found through `AGM_SQV`: check that a second run restores it instead of building.

## Done

Each line is one commit; `git log` has the details.

### Review of 2026-12-11 and the store at scale (R1–R50)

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
- **R36** the caches at a million files: the tree (1,012 nodes, 54 MiB) never fit the hot half of the 64 MiB node cache, so warm lookups took 182.6 µs; the default budget is now 256 MiB (4.4 µs). Site GC checks reached files against the sorted key list instead of a probe each, 14.5 s to 4.4 s. `scale_check` gained `AGM_SCALE_DB_CACHE_MIB`, `AGM_SCALE_NODE_CACHE_MIB` and the tree's size. Figures in DESIGN §11.3.
- **R38** tree nodes read in place: `NodeView` (encoded bytes and an offset per entry, one validator shared with `Node::decode`), borrowed `EntryRef` and `AttrRef`; the serve cache and lookup use views. No new crate. Warm lookup at a million files with a 64 MiB cache 182.6 to 68.4 µs, with 256 MiB 4.0 to 3.1 µs. Figures in DESIGN §11.3.
- **R39** `unsafe_code = "forbid"` for the whole workspace, in `[workspace.lints.rust]`; the per-crate attributes of `agm-sign` and `agm-pki` go. The code had no `unsafe`; now a crate cannot add any.
- **R41** the real crates.io db-dump read: a `crates.csv` record may span lines (quoted readmes), and the cap rose from 256 MiB to 16 GiB (the real file is 1.6 GB), with 64 MiB per record. Found by the first sync against crates.io; the fixture had neither.
- **R42** the closure on real crates.io: the planner's settle loop ran for ever when a dependent re-added a version it had just removed (removed versions are now skipped, as dropped ones are); the sync follows every requirement, not the first per crate; only a pin or lockfile entry left out fails the sync, naming it, and deeper ones are notes. Found by the MVP rehearsal.
- **R43** cargo lockfiles taken exactly (decision 30): lockfile entries are selected as named, with no closure and no index fetch beyond their own; optional dependencies no longer count for the overlay filter or `agm verify`. Pins keep the conservative closure. A 5-crate lockfile had closed to 2,262 versions.
- **R44** a seed catches up a site that fell behind: a `null` base matched only an empty site, against protocol §5.1 and §5.6, so a site started from a seed could never take its channel's first (full) release. Protocol §6.3 corrected. Found by the MVP rehearsal.
- **R45** the client trust setup names `CARGO_HTTP_CAINFO` beside pip's, requests' and Node's variables. Found by the MVP rehearsal.
- **R46** a store open in another process says so, names `agm serve` and the static tree, instead of redb's "Database already open". Out of D1.
- **R47** the wishlist is off by default: `agm serve --wishlist` records it; the blocked log is always kept (protocol §10).
- **R48** `import`, `sign` and `cosign` take several paths, and a directory that is not a volume stands for the volumes inside it, as protocol §6 always said: the guide names the medium. Import goes on past a volume that fails; `--expect-digest` takes one volume. Found by D4.
- **R49** `agm init` prints the CA's SHA-256 fingerprint (`ca sha256 …`), and the client trust file is `trust-setup.txt`, since it is read, not run; it says which part to save as `agm-ca.crt`. Found by D4.
- **R50** `agm iso --bootstrap <dir>` puts the bootstrap directory beside the volume on the image, so a seed on a disc starts a site alone; the ISO test extracts both and checks the bootstrap's sums. Found by D4.

### References (R53–)

- **R53** `docs/refs/`: a reference per repository kind, on one template (status, official references, upstream, clients, other tools, consequences, checks at three levels, watch, open points, log); `docs/apt.md` moved there with its references, checks, watch and log added; `cargo.md`, `http.md` (validators and ranges measured on every host fetched today) and `openpgp.md` written; skeletons for `rustup`, `uv`, `github-release`, `pypi` and `git`; DESIGN §8–§9 keep the choices and link the pages; AGENTS.md lists them and adds the rule.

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
- **A14** phase 2a closed: docs read against the code, protocol §12 corrected for crates at their download path, the status and what is not yet done recorded in DESIGN §11.3, CI checked to run the fixtures, determinism and client tests, with nginx.
- **A16** cargo downloads are served where Cargo asks for them: with the published `config.json` (`"dl": "https://static.crates.io/crates"`, no markers) Cargo requests `crates/<n>/<v>/download`, so `crate_url` builds that URL and the snapshot serves the file there; a volume still names it `<n>-<v>.crate` (protocol §5.2). Found by A11's real client, whose downloads got `404`s from the `<n>-<v>.crate` paths.

### Phase 2b (B1)

- **B1** the study of the Debian and Ubuntu archives, `docs/refs/apt.md`: what Debian 13 and Ubuntu 26.04 publish, what apt 3.0 and its companions fetch and how a missing file fails, five mirror tools compared, and what `agm` does (§4). DESIGN §1, §3, §7.3, §9.1, §10 and protocol §3.3 updated; B3–B14 revised from it.
- **B2** check C4 passed for apt: `agm_sign::upstream` (`verify_cleartext`, `verify_detached_upstream`) verifies Debian, Ubuntu and vendor `InRelease` and `Release.gpg` with rPGP as it is, and adds `sqv`'s hash policy, self-signature checks and the removal of GnuPG trust packets; Rust's SHA-1 key led to decision 37.
- **B3** real apt metadata: `InRelease` and excerpts of each index kind for Debian 13 and Ubuntu 26.04 in `crates/agm-src-apt/tests/fixtures/`, and `fetch.sh` for one suite's complete metadata (220 MB, pinned to 2026-12-14 on the snapshot services, cached in CI as `AGM_APT_FIXTURES`). `parse_release` now refuses a signed file (`Error::Signed`): the real `InRelease` showed it read the signature as `SHA256` lines.
- **B4** `kind = "apt"` in `agm.toml` (`mode`, `archives` with `url`, `suites`, `also`, `components`, `arch`, `indexes`, `keyring`, `pins`), and `agm sync` for it (`src/apt_sync.rs`): `InRelease` verified against the keyring, `Release` and `Release.gpg` checked against it, then one variant of each index `agm_src_apt::select_indexes` chooses, the next listed on a `404`, each checked against `Release`; the selection is saved only when every suite synced. The real `trixie` and `resolute` suites sync with every kind (66 and 26 indexes). `amd64v3` needs no special case.
- **B5** subset mode: `agm_src_apt::closure` takes the `pins`, `Essential` and `required` packages over `Pre-Depends`, `Depends` and `Recommends`, every alternative and provider, the newest version per suite and architecture (Debian version order, `agm_src_apt::compare_versions`); `agm sync` reads the fetched `Packages` (xz with `lzma-rust2`, gz) and writes the `pool` files to the selection. The closure of `curl` holds all apt installs: 166 of Debian's packages for apt's 66, 201 of Ubuntu's for 68.
- **B18** upstreams and views in `agm.toml` (decision 38): `[upstream.<id>]` for apt and cargo, `from` in a repository, a repository without `from` its own upstream; apt `releases` with `{release}` suite templates (all or none), release overrides and views that only narrow, `languages`; a suite in two upstreams refused; fetch index and cargo names keyed by upstream, selection by view; the subset closure per release; `agm config show`.
- **B19** sync per upstream (decision 38): one run for all the views of an upstream, each suite verified and each URL asked once; apt indexes and `.crate` files found in the store by their published hash are not asked; a failed view keeps its selection, the others are written; `agm sync` prints a line per upstream, then per view.
- **B20** the upstream on the site (decision 38): `snapshot/2` roots name their upstream and, for apt, their suites, `snapshot/1` kept for a repository that is its own upstream; the site refuses a transition whose root overlaps a subscribed view (`view-overlap`), ignores with a note a seed that would start a second view, and tries subscribed repositories first; checked at apply, since `agm subscribe` cannot know a view's suites before its first root.
- **B23** sync in two phases: every upstream's metadata, then a space check, then the data, subset views first, then full ones (`http` among them), each in `agm.toml` order, each view's selection saved when its files are in; a `404` on a listed file fails its view only ("upstream moved"); cargo counts files, not bytes, as its index gives no size: the byte check and its test come with B6.
- **B25** concurrent metadata fetches: `[sync] fetch_concurrency` (default 8) threads per host, each with a fork of the client; apt asks every suite's `InRelease` and `Release`, then `Release.gpg`, then every index's first variant at once, one URL per published hash; cargo a closure level at once; connections kept alive per host; a limit of 1 writes the same fetch index, selection and root.
- **B24** overlap is the site's check only (decision 38, the owner's decision): `agm.toml` accepts two upstreams naming one suite; roots overlap by the suite URLs they serve, or for cargo and PyPI by kind, whatever upstreams they name; apt roots list every name a suite is served at.

### Before the first deployment (D1–D4)

- **D1** the operator guide, `docs/operator.md`: machines, the online host (configuration, key, each release, media), a new site from the bootstrap medium, each release on the site, clients (names and the CA), `agm serve` and the static tree behind nginx, the wishlist in mode 0, health, updating `agm`, disk. Written from the rehearsal (DESIGN §11.3); D4 checks it.
- **D3** the licence, `MIT OR Apache-2.0` (decision 31): `LICENSE-MIT`, `LICENSE-APACHE`, the `license` field of every crate, and `cargo deny` checks agm's own crates.
- **D4** a dry run of the MVP by the guide, in three Debian 13 root filesystems in their own namespaces (online, site, client), sharing only media and a LAN of their own: the first run found nine faults (four fixed in the guide, then R48–R50, and R51 opened), the second went through without a fix. D2 was dropped from the MVP (decision 29).
