# Real apt metadata (task B3)

Two sizes, both from the archives' snapshot services at **2026-12-14T00:00:00Z** (`snapshot.debian.org`, `snapshot.ubuntu.com`).

## In the repository

Under `<distribution>/dists/<suite>/`, laid out as the archive is:

- `InRelease`: the real file, whole, signed (Debian `trixie`, 140,420 bytes; Ubuntu `resolute`, 135,549 bytes). The tests verify it against the archive keyrings kept with `agm-sign`'s fixtures, then parse its text, as the sync does.
- **excerpts**, uncompressed, of each index kind of `docs/refs/apt.md` §4, cut from the files that `InRelease` lists, so their hashes are not the listed ones:

| Excerpt | Debian `trixie` | Ubuntu `resolute` |
|---|---|---|
| `main/binary-amd64/Packages` | the first 20 stanzas, and `curl`, `libcurl4t64`, `libc6`, `zlib1g`, `base-files` | the same |
| `main/binary-all/Packages` | the first 10 stanzas | — (Ubuntu folds `all` into each architecture) |
| `main/source/Sources` | the first 10 stanzas and `curl` | the same |
| `main/i18n/Translation-en` | the first 30 entries | the same |
| `main/i18n/Translation-de` | the first 30 entries (from `.bz2`, its only form) | — (English only) |
| `main/dep11/Components-amd64.yml` | the header and 3 components | the same |
| `Contents-amd64` | `main/Contents-amd64`, the first 200 lines | at the top of the suite, the first 200 lines |
| `main/cnf/Commands-amd64` | — | the first 60 lines |

They were cut with a script that is not kept: decompress, take the stanzas named, write.

`debian/apt-install-curl.txt` and `ubuntu/apt-install-curl.txt` are what apt installs for `curl` on an empty system, against the cache below (check B5), one `package version` per line, sorted. apt 3.0 on Debian 13 made them, with no root and nothing of the host's:

```
# sources.list: deb [trusted=yes] file:<cache>/debian trixie main
#               deb [trusted=yes] file:<cache>/debian-security trixie-security main
# (Ubuntu: <cache>/ubuntu resolute main, and resolute-security main)
opts="-o Debug::NoLocking=1 -o APT::Architecture=amd64 -o Dir::Etc=<dir>/etc \
  -o Dir::State::Lists=<dir>/lists -o Dir::State::status=<dir>/empty-status \
  -o Dir::Cache=<dir>/cache -o Acquire::Languages=none \
  -o Acquire::Check-Valid-Until=false -o Acquire::Check-Date=false"
apt-get $opts update
apt-get $opts install --simulate curl | awk '/^Inst/{v=$3; gsub(/[()]/,"",v); print $2, v}' | sort
```

Debian's has 66 packages, Ubuntu's 68 (34 on Debian with `--no-install-recommends`). Separately, `tests/e2e/apt_clients.rs::real_apt_downloads_a_tiny_artificial_suite` generates a one-package suite with the shrunk-suite helper and runs real apt update and `--download-only` in normal CI: 1,783 offered fixture bytes and 3 loopback requests on 2026-12-19, with no cache variable or external request. The test enforces the 16 MiB offered-fixture and 100-request ceilings.

`debian/subset-curl.txt` and `ubuntu/subset-curl.txt` are agm's subset of `curl` over the same metadata, one `package version` per line (145 and 201; the closure adds `Essential` and `Priority: required`, DESIGN §7.3). `the_closure_of_curl_holds_what_apt_installs` checks them, and rewrites them when `AGM_WRITE_SUBSET_LIST` is set; `fetch.sh` fetches their `.deb` files for the real-client test (B10).

## Fetched on demand

`fetch.sh <cache-dir>` downloads, for `trixie` and `trixie-security` (Debian) and `resolute` and `resolute-security` (Ubuntu), the `InRelease` and one variant of every index it lists for `main` and amd64 (with `all`): the first of xz, gz, bz2, else the plain file; never pdiffs or `by-hash`. Each file is checked against its size and SHA-256 in `InRelease`. It then fetches the `.deb` files of `subset-curl.txt` into `<cache>/<archive>/pool/`, each checked against its `Packages`: 64 MB for Debian, 72 MB for Ubuntu (B10; `snapshot.ubuntu.com` answered slowly and with `503`s on 2026-12-16). Tests that need it read the cache `AGM_APT_FIXTURES` names and skip without it. **Only the manual `heavyweight-apt.yml` workflow fetches/caches it**, keyed on `fetch.sh`, `fetch-lib.sh` and both distributions' `subset-curl.txt`; normal push/PR CI has no fixture variable.

The proposed **500,000,000 reported-byte and 1,000-curl-call-plus-redirect thresholds are AFTER-THE-FACT TRIPWIRES, not hard caps**. One response/redirect chain may cross a threshold before it is checked. Retries are disabled; the count is curl's reported metadata, not packet-level wire accounting. `fetch-lib.sh` captures curl's status and records byte/redirect/status metadata even when a request fails, then returns the failure. Override thresholds with `AGM_APT_FIXTURE_MAX_BYTES`/`AGM_APT_FIXTURE_MAX_REQUESTS`. The script prints reported downloaded/cache bytes and calls + redirects. `tests/e2e/apt_fetch.rs` covers failure metadata, redirects, both tripwire boundaries and warm-cache skips against a loopback server, using `sh`/`curl` with the existing interop skip/`AGM_REQUIRE_INTEROP` pattern.

A **local same-workspace rerun** skips listed files whose size and SHA-256 are already correct (InRelease is refreshed), so it can resume correct local work after a failure. **A fresh hosted rerun does not inherit that partial directory**: `actions/cache` saves only after a successful job. It starts empty unless a complete cache was saved and restored; partial hosted work is not resumed, and the workflow does not use `save-always` with a cache-hit skip. The 8 GiB scratch/4 GiB RAM/60-minute workflow guardrails are also proposals, not R81 measurements; scratch and RAM are printed rather than cgroup-limited.

Sizes on 2026-12-14, 110 files in 63 s:

| Suite | Size | The largest files |
|---|---|---|
| Debian `trixie` | 128 MB | `Contents-all.gz` 38.2 MB, 38 `Translation-*.bz2` 23.1 MB, `Contents-amd64.gz` 12.7 MB, three icon tarballs 22.4 MB, `Sources.xz` 10.5 MB, `binary-amd64/Packages.xz` 9.7 MB, `Translation-en.xz` 6.5 MB, `Components-amd64.yml.xz` 5.2 MB, `binary-all/Packages.xz` 4.5 MB |
| Debian `trixie-security` | 1.1 MB | |
| Ubuntu `resolute` | 59 MB | `Contents-amd64.gz` 56.9 MB (every component: Ubuntu has one per suite), `Packages.xz` 1.5 MB |
| Ubuntu `resolute-security` | 35 MB | `Contents-amd64.gz` 34.8 MB |

Ubuntu's `main` alone is small (`Packages.xz` 1.5 MB, DEP-11 0.4 MB, `Translation-en` 0.5 MB); its `Contents` is not per component, so a mirror of `main` that keeps `contents` carries every component's, in every pocket.

## The shrunk suite

`tests/e2e/shrunk.rs` (B9) makes a full repository at the real package count from this cache: every `pool/` file a minimal `.deb`, `Packages` rewritten, `Release` regenerated and signed by the test's key. It needs `AGM_APT_FIXTURES` and runs serially in release in the manual heavyweight workflow: `cargo test --release --test e2e the_shrunk_suites -- --ignored --nocapture --test-threads=1`. B11 and B29 have adjacent steps there. The cache leaves out Debian's `Contents-source` (95 MB, B21).
