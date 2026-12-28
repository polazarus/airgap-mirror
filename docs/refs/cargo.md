# crates.io, for `agm`

**Status:** used by phase 2a (A1–A18, done) and phase 2c (cargo part, E1–E13, done; decision 36). Last verified 2026-12-18 (§9), L3 by `scripts/refcheck-cargo.sh`; cargo 1.100.1. The choices are in DESIGN §7.3 (selection), §9.5 and §11.3 (phases 2a and 2c); the formats in protocol §3.3.

## 1. Official references

- **The index:** [Registry index](https://doc.rust-lang.org/cargo/reference/registry-index.html) (the Cargo book): `config.json`, the file layout, the JSON lines of each version, the `v` schema version, sparse protocol caching and the status codes of nonexistent crates. [RFC 2789](https://rust-lang.github.io/rfcs/2789-sparse-index.html), the sparse protocol.
- **Clients and mirrors:** [Registries](https://doc.rust-lang.org/cargo/reference/registries.html) and [Source replacement](https://doc.rust-lang.org/cargo/reference/source-replacement.html) (the Cargo book); the [web API](https://doc.rust-lang.org/cargo/reference/registry-web-api.html), which `agm` does not mirror.
- **crates.io:** [its source](https://github.com/rust-lang/crates.io); [Data access](https://crates.io/data-access) (the database dump, and crawling rules) and [Policies](https://crates.io/policies).
- **Lockfiles:** there is no written specification of `Cargo.lock`; formats 3 and 4 are as cargo writes them (the fixtures of §7 are real ones).
- **Other tools** (§4): [panamax](https://github.com/panamax-rs/panamax), [romt](https://github.com/drmikehenry/romt).

## 2. What upstream publishes

- **`index.crates.io`, the sparse index** (the Registry index page):
  - `config.json`: `{"dl": "https://static.crates.io/crates", "api": "https://crates.io"}` (fixture `config.json`, 2026-12-12). `dl` has none of the `{crate}`, `{version}`, `{prefix}`, `{lowerprefix}` or `{sha256-checksum}` markers, so cargo appends `/{crate}/{version}/download` to it.
  - One file per crate, at `1/<name>`, `2/<name>`, `3/<first letter>/<name>` or `<first two>/<next two>/<name>`: one JSON object per line, one line per published version: `name`, `vers`, `deps` (with `package` when renamed, `target`, `optional`, `kind`), `cksum` (the SHA-256 of the `.crate`), `features`, `yanked`, and from schema `v: 2` `features2` (namespaced `dep:` and weak `?/` features, Rust 1.60 and newer).
  - A file changes when a version is published or yanked or unyanked; nothing else changes it. Versions are not removed from it, except under crates.io's deletion rules ([RFC 3660](https://rust-lang.github.io/rfcs/3660-crates-io-crate-deletions.html)).
- **`static.crates.io`:** the `.crate` files (gzipped tarballs), at `crates/<name>/<name>-<version>.crate`, also answered at `crates/<name>/<version>/download`; immutable once published. The database dump `db-dump.tar.gz` (Data access page). Both URL forms answered `200` for `syn` 3.0.10 on 2026-12-15.
- **Sizes:**
  - every version of every crate: 910 GB on 2026-12-14, about 11 GB a week (DESIGN decision 36);
  - the dump: 2,490,677,261 bytes (2.3 GiB) gzipped on 2026-12-13, downloaded in 54 s on the online test machine; it holds `crates.csv`, `versions.csv`, `dependencies.csv`, `deleted_crates.csv` and SQL files, and reading both large CSVs took 65 s of CPU for 35.7 million rows;
  - the index files of the fixtures: 76 B to 870 KiB.
- **The dump's layout** (the dump of 2026-12-17, listed with `tar tzv` and read through; crates.io's `crates/crates_io_database_dump/src/dump-db.toml` names the public columns): 2,534,933,760 bytes gzipped, one directory named after the export (`2026-12-17-020008/`) holding `README.md`, `metadata.json` (`timestamp`, `crates_io_commit`), SQL files, then `data/<table>.csv`, written in dependency order: `crate_downloads.csv`, `crates.csv`, …, `versions.csv`, …, `dependencies.csv`, `version_downloads.csv` last. Each CSV's header lists its columns in alphabetical order.
  - `crates.csv` (1.69 GB, mostly readmes): `id`, `name` and descriptive fields; no download count since crates.io moved it to `crate_downloads.csv` (`crate_id`, `downloads`, all-time).
  - `versions.csv` (2.67 GB): `id`, `crate_id`, `num`, `crate_size` (no row without it on that day), `downloads`, `yanked`, …
  - `version_downloads.csv` (1.06 GB): `version_id`, `date`, `downloads`, one row per version and day, from 2026-09-17 to 2026-12-17: the last 90 days and the export's own, partial, day.
  - 413,160 crates and 4,104,007 versions; 169 versions have a text longer than the 64 characters `agm` allows a `.crate` URL segment (such as `0.3.0-alpha-20251213163120-6ae46aee0b8c59c2c15e23065b1aba199d6aaf13`), so no snapshot carries them.
  - **Read for popularity** (E1, release build, the online test machine): the names, the all-time downloads, every version's size and its downloads in the 90 days ending on the dump's day, in one streaming pass of 131 s, with a peak of 661 MB resident including the 110 MB `cargo-popularity/1` blob it gives; memory grows with the number of versions, not with the dump's 7.7 GB of text.
- **Integrity:** no signature anywhere; the `.crate` is checked against `cksum`, and the index files are trusted through TLS only (DESIGN §7.2).

## 3. What clients fetch

- **Resolution:** cargo fetches `config.json`, then the index file of each crate the resolution reaches, then the `.crate` of each version it locks, checked against `cksum` (Registry index page). With a lockfile, only the locked versions' `.crate` files are fetched, but the index files are still read for every crate named.
- **Caching:** cargo keeps each index file with its `ETag` or `Last-Modified` and revalidates with `If-None-Match` or `If-Modified-Since` (Registry index page, "Caching"); the mirror answers `304` from the blob hash.
- **Missing crates:** `404`, `410` or `451` on an index file means the crate does not exist (Registry index page, "Nonexistent Crates"). Any other failure is an error. So the offline filtered index answers a crate it does not carry with `404`; `index.crates.io/.agm-names` carries the full public crate list from the dump, structural and never served (protocol §3.3, §10; DESIGN §9.5).
- **Hosts:** cargo reads crates.io through `sparse+https://index.crates.io/` by default since 1.70 ([the 1.70 announcement](https://blog.rust-lang.org/2023/06/01/Rust-1.70.0/)), so a client needs no configuration once `index.crates.io` and `static.crates.io` resolve to the site server and its CA is trusted (the operator guide, §5). The site's setup page (R52) publishes those host names, the CA and its fingerprint; cargo needs no configuration file there. Lockfiles name the source as `registry+https://github.com/rust-lang/crates.io-index`, which cargo maps to the same registry.
- **HTTP/2:** the sparse protocol makes one request per crate, multiplexed (DESIGN §5.3).
- **Source replacement:** a client can replace `crates-io` with `sparse+https://index.crates.io:443/` (the explicit default port keeps it a distinct source URL; cargo 1.100.1 refuses `sparse+https://index.crates.io/` as already defined by `crates-io`) and point `http.proxy` and `http.cainfo` at the site (`scripts/refcheck-cargo.sh`). The index's `dl` URL still sends `.crate` downloads to `static.crates.io`, which the site also serves.

## 4. What other tools do

| Tool | What it says it does | Source |
|---|---|---|
| panamax | mirrors crates.io and rustup's toolchains "for offline usage of `rustup` and `cargo`", and serves them | its README |
| romt | mirrors toolchains, rustup and crates.io "with sparse index support", downloads incrementally, transfers increments to the offline network | its README |

Both mirror whole registries or explicit lists and serve them under a host of their own, so clients set up source replacement; `agm` serves the original names instead. A closer comparison (yanked versions, incremental transfer) was not part of the cargo work.

## 5. Consequences for `agm`

- The index files are carried unchanged in the snapshot, structural; offline, the served index is filtered to the versions present (protocol §3.3, §7.1.1, DESIGN §5.3).
- `.crate` files are payload, fetched once by `cksum` whatever their URL (DESIGN §3.5): one in the store is not asked again (B19), as a published version never changes (§2). Index files change, so each sync asks for them, with validators, once for all the views of the upstream. The index files are the metadata phase and the `.crate` files the data phase (B23); the index gives no `.crate` size (§2), so an explicit view's space check counts files only, while a popularity or full view takes each `.crate`'s size from the dump and is refused before the data phase if they do not fit (E6, E7); a version published after the dump has no size there and counts as a file of unknown size. A closure is read a level at a time, each level's index files asked at once, up to `[sync] fetch_concurrency` per host (B25). A view's `.crate` files that the store lacks are asked in batches of 4,096 within the same limits (R66, E11). Each is checked against its `cksum` as it arrives and never stored otherwise; one that does not match fails its view, which keeps its previous selection, as a `404` on a listed version does (R68).
- `.agm-names` from the dump, at most once per `names_refresh` (A7, DESIGN §9.5). When a view has popularity `roots` or `mode = "full"`, the same read keeps the popularity list (`cargo-popularity/1`, E1), at once if the last read did not; the names document (`names/<upstream>.json`) names both blobs, with the count of versions left out, and the online GC keeps them (E5, E7).
- For a popularity view, the `.crate` sizes the budget and the space check count come from the dump (`versions.crate_size`), as the index gives none; so do the recent downloads `cover-recent` reads. A full view uses the same sizes for its space check and refuses `budget` (E6, E7).
- `mode = "full"` takes its crates from the dump and every version each index file lists, yanked ones included (E7), except a version whose text is longer than a `.crate` URL carries (64 bytes): 2 in a 1-in-10 sample of the index of 2026-12-17, such as `0.1.0-pre.20250413.c0fdcea-pre.20250414.9684eb9-…` (83 characters), left out with a note (E8).
- A yanked version is carried when a lockfile or a pin names it (DESIGN §7.3). A yank ends a version's stickiness (DESIGN §6.3, decision 40): it leaves at the next new snapshot unless one of those still names it. Cargo has no deprecation mark.
- **Reading upstream JSON** (R76, `agm-src-cargo` `parse_index_file`): each index line is read with `serde_json` straight into the fields `agm` uses: `name`, `vers`, `cksum`, `yanked`, `deps` with `name`, `req`, `optional` and, absent or `null` as none, `kind`, `package`, `target`. Every other field (`features`, `features2`, `v`, `links`, `rust_version`, any added later; the Registry index page lists them) is skipped whatever it holds, a float or an integer above 2^53 included. A line that is not an object, or with a field `agm` reads missing, repeated or of the wrong type, is refused, as is a `cksum` that is not 64 lowercase hex characters. Of the dump's `metadata.json`, only `timestamp` is read. The tests `unknown_fields_are_ignored_floats_included` and `rejects_a_missing_field` check this.
- **Alternatives** (I13, decision 68): for the answer's one run, an index line whose `cksum` a site named is left out of what the closure reads, so a requirement resolves to another version, or is dropped with a note if none is left.
- A cargo repository serves `index.crates.io` and, by default, `static.crates.io`; a custom `base_url` moves the `.crate` host, while `config.json` is carried unchanged and its `dl` still names `static.crates.io`, so clients of a custom host must override that URL or map it. A site takes one cargo repository, whatever the upstreams name (B20, B24); a view's root names its upstream (`upstream`, protocol §3.1).

## 6. Checking against the real thing

- **L1** ([`tests/fixtures/cargo/README.md`](../../tests/fixtures/cargo/README.md)): real index files (yanked versions, `features2`, renames, the four path layouts), `config.json`, four real `.crate` files, two real lockfiles (formats 3 and 4) and a hand-cut slice of the dump, each with its URL and date. Every cargo test reads them. `e2e::a_real_cargo_resolves_and_fetches_from_the_site` runs the installed cargo against a site built from them (skipped without cargo, unless `AGM_REQUIRE_INTEROP=1`). The directory held **2,731,987 bytes in 19 files**, measured 2026-12-19; this is why R81 revised the proposed current-kind recorded-fixture ceiling from 2 to 3 MiB rather than deleting coverage or claiming the old limit passed.
- **L2:** none in the repository; crates.io has no dated archive. The dump and a shallow index clone of a day served as the pinned real inputs for E1, E3 and E10 (§9), kept outside the repository.
- **L3, today's upstream (`scripts/refcheck-cargo.sh`, R54, R81):** generates a real `Cargo.lock` for a small `serde` project, syncs it from crates.io into a scratch directory, serves it with `agm serve`, and runs `cargo fetch --locked` with source replacement, a local CONNECT proxy and the site's CA. It is **heavy and explicit-opt-in**: without `AGM_ALLOW_HEAVY_REFCHECK=1` it exits before scratch creation or network access, because the names dump alone was 2,534,933,760 bytes on 2026-12-17. Run it by hand, never in normal or heavyweight CI. It prints actual scratch online/site bytes and cargo's crate-download count, and states that `agm` does not expose its upstream HTTP request count. The D4 dry run (2026-12-14) took a real lockfile from crates.io to `cargo fetch` and `cargo build` on a site, through `agm serve` and through nginx (DESIGN §11.3, "D4").
- **To refresh a fact:** fetch the URLs of the fixtures README again (the tests check shapes, not versions), and `curl -s https://index.crates.io/config.json`.

## 7. Watch

- [The Cargo CHANGELOG](https://github.com/rust-lang/cargo/blob/master/CHANGELOG.md) and [the Rust blog](https://blog.rust-lang.org/): index schema versions (`v`), new fields, lockfile versions (5 would need reading), the default protocol.
- [crates.io's repository](https://github.com/rust-lang/crates.io): the dump's columns, the index layout, the download host.
- **Moving facts:** the dump's size and columns; new index fields, which come with a new `v` schema version.

## 8. Open points

- Whether a crate deleted under RFC 3660 (its index file gone upstream) needs anything beyond the next snapshot: a site keeps what it has, and the filtered index follows the upstream file.

## 9. Verification log

- 2026-12-12, L1 (A1): index files, `config.json` and lockfiles fetched.
- 2026-12-13, L1 (A4, A5, A7): `syn`'s closure and four `.crate` files; the dump measured (§2).
- 2026-12-14, L3 (D4): a real lockfile from crates.io to `cargo build` on a site, twice.
- 2026-12-15: the links of §1 resolve; the Registry index page read for §2 and §3.
- 2026-12-17, L2 (E1): the dump of the day read whole for its popularity; its layout and columns checked against `dump-db.toml` (§2).
- 2026-12-17, L2 (E3): a shallow clone of the index (commit `3536881`, 413,612 files) with the dump of the day: every popular root closed by `agm-plan` (`agm-src-cargo`'s `top_n`), table in DESIGN §11.3.
- 2026-12-17, L2 (E10): the same index and dump, every row of the top-N table with optional dependencies followed, `cover-recent` and the share of 90-day downloads covered (DESIGN §11.3).
- 2026-12-18, L3 (R54, scripts/refcheck-cargo.sh): crates.io synced for a serde lockfile and served by agm serve over HTTPS; cargo 1.100.1 fetched 7 crates with source replacement through the site: proc-macro2 1.0.107, quote 1.0.47, serde 1.0.230, serde_core 1.0.230, serde_derive 1.0.230, syn 3.0.10, unicode-ident 1.0.27.
- 2026-12-19, CI split (R81): the 2.5 GB live L3 script was **not rerun**. Its no-opt-in guard was run and exited 1 before network/scratch use with the explicit heavy warning; the script now requires `AGM_ALLOW_HEAVY_REFCHECK=1` and reports actual scratch bytes/download count when an operator chooses to run it. Normal push/PR CI uses the recorded fixtures only.
- 2026-12-18, L1 (R52): a cargo site's setup page answered over HTTPS and plain HTTP on every served name, and at `/` on an unserved name; a local cargo client fetched the CA and page over plain HTTP, checked the fingerprint against `agm init`, and ran `cargo build` for `syn = "3"` with the CA from the page; `agm static` wrote the same files. The D4 lab was not available here.
- 2026-12-19, L3 (D5, R80): a lockfile with a git dependency, fetched and built on a client set up by the page, twice through `agm serve` and once, the git part cached, through nginx.
