# airgap-mirror (`agm`) — Design

Status: **draft**. Open decisions are listed in [§12](#12-open-decisions).

## 1. Goals

- Mirror parts of the internet for use in an air-gapped network:
  - package repositories: Debian, Ubuntu, crates.io, PyPI (later npm, Go, OCI, rustup, …);
  - Rust toolchains through rustup, and Python toolchains through uv (plus the `uv` binary itself);
  - Git repositories from GitHub and GitLab, with full history and Git LFS: clone/fetch plus a web viewer for browsing, nothing more.
- Cross the gap **incrementally**. The offline side produces a small status file. It goes back online and is used to prepare a disk holding **only what is missing**.
- On the air-gapped side, serve everything **under the original domain names over HTTPS**. Clients use their default configuration: `cargo`, `pip`, `apt` and `git clone https://github.com/...` work unchanged.
- With a limited budget, get the best coverage: choose by popularity, follow dependencies conservatively, and support pins.
- Keep dependencies to a minimum: one Rust core does almost everything.

### Non-goals

- Mirroring GitHub/GitLab features such as issues, PRs, CI or the API.
- Bit-exact mirroring of full archives as the default. Full mirrors remain possible but are not the target.

## 2. Overview

```
            ONLINE side                                OFFLINE side (air-gapped)
 ┌──────────────────────────────┐             ┌────────────────────────────────────┐
 │ agm sync   (fetch upstream)  │             │ agm import  (verify + apply)       │
 │ agm plan   (select + budget) │             │ agm serve   (HTTPS, all domains)   │
 │ agm export --state S --to D  │ ──disk D──▶ │ agm verify  (closure invariant)    │
 │                              │ ◀─state S── │ agm status  (what I have and want) │
 └──────────────────────────────┘             └────────────────────────────────────┘
```

One binary, `agm`, is used on both sides.

## 3. Data model

### 3.1 Blob store

- Every file is stored by its content address: `objects/ab/cdef…` keyed by **SHA-256**.
- SHA-256 is the hash Debian, crates.io and PyPI already publish, so every blob can be checked against upstream metadata, and duplicates are stored once.

### 3.2 Snapshots

A snapshot is a coherent state of one source: for example one apt archive host, crates.io, or one git repo. Snapshots are content-addressed like files, as a tree of hashed nodes in the same blob store (the same idea as git commits and trees).

```
root  = { format, source, upstream_point, parent, created, tree: <sha256> }
tree  = sorted entries: name → (kind: tree|file, sha256, size [, attrs])
leaf  = a file (.deb, .crate, InRelease, Packages.gz, LFS object, …)
```

- **Identity:** every root and tree node is a blob stored under its own SHA-256, in a canonical encoding. The **snapshot id is the hash of its root**.
- **Root fields:**
  - `upstream_point` records which upstream state it is: the `Date` in Debian's `Release`, the db-dump date, the rustup manifest date, and so on;
  - `parent` points to the previous snapshot. It is history only; nothing depends on it for correctness.
- **Large directories:** a node above a threshold (for example 4096 entries, as in `static.crates.io/crates/`) is split into buckets by the first byte of `sha256(name)`. The split is deterministic, so a small change rewrites only a small node.
- **What a snapshot contains:** exactly what is served raw, meaning the raw upstream indexes plus the files shipped.
  - A raw index can list more than we shipped. That is fine: the index is just a file in the snapshot.
  - The filtered cargo/PyPI indexes are not in snapshots. They are computed offline from the live snapshot and the store, so they grow as files arrive, without a new snapshot.
- **Completeness:** a snapshot is complete when every node and file it references is in the store. Only a complete snapshot can go live. Import walks the tree to check this, and with several disks it waits until all have arrived.
- **Refs:** each source has a live ref, pointing to a root hash, plus a few retained previous roots.
  - Activation is atomic: rebuild the hardlink tree, then one symlink swap.
  - Rolling back is `agm activate <source> <id>`.
- **GC:** mark and sweep starting from the live roots, the retained roots and the pins.

What one snapshot covers, per source:

| Source | One snapshot | Coherence point |
|---|---|---|
| apt | one archive host: `dists/<suite>/…` (InRelease, Release, indexes, by-hash) + the `pool/` files shipped | `InRelease` → `Release` → index hashes all match |
| crates.io | raw sparse index files + `.crate` files shipped | db-dump or index fetch time; published crates never change, so this point is weak |
| PyPI | raw project pages (JSON) + files shipped | fetch time |
| rustup | channel manifests + their component files | each manifest with its `dist/<date>/` files |
| uv | download metadata + Python build archives + uv binaries | uv release |
| git | a ref set (ref → commit), stored as one blob | git's commit hashes; `git fsck --connectivity-only` checks completeness |
| LFS | files referenced by LFS pointers in the git snapshot | the git ref set |

**apt grace period:** a client with stale lists may ask for `.deb`s that the new snapshot dropped. For a configurable grace period, `pool/` paths are also served from the retained previous snapshots of that source. Indexes always come from the live snapshot only. This is the same idea as Debian's by-hash directories.

### 3.3 State (offline → online)

The state says **what the offline side holds**, not which bundles it received. The online side needs no record of past exports. A lost record, a different online machine, or a disk lost in transit are all handled the same way: the next state shows exactly what is missing.

The state is a directory of two files:

- **`have.sha256`:** the full list of SHA-256 hashes in the offline blob store. It covers files (packages, LFS objects, raw upstream indexes) and snapshot nodes, but not derived (filtered) indexes. Format: a small header (format version, count), then the raw 32-byte hashes in sorted order. `agm status --show` prints it as hex.
- **`state.json`:** small and human-readable:
  - the format version and the `agm` version;
  - the live and retained snapshot root of each source;
  - the git ref tips of each repo (git objects are not in the blob store, so `have.sha256` does not cover them);
  - the **wishlist**: URLs that offline clients requested and got a 404 on (logged by `agm serve`), and missing LFS oids;
  - optionally, names and versions collected by `agm status --scan <dir>` from `Cargo.lock`, `uv.lock`, `requirements*.txt`, `rust-toolchain.toml` and similar files;
  - the import log: bundles applied or rejected, with errors (for information only; planning never depends on it).

**Planning matches on hashes.** Upstream metadata carries a SHA-256 for every file: crates.io `cksum`, PyPI `sha256`, the `SHA256` field in Debian's `Packages`, rustup manifests, LFS oids. A package version is offline exactly when its file hashes are in `have.sha256`. For files without an upstream hash (generic URLs, release assets), the online side keeps a cache mapping URL to hash.

**Rejecting unknown hashes.** Every hash in `have.sha256` must be one the online side knows, either from upstream metadata or from its own cache. An unknown hash means corruption or an attempt to smuggle data out; the whole state is rejected.

**Size:** 32 bytes per blob, and hashes don't compress, so about 32 MB per million blobs. This is fine on a USB disk. If the outbound channel turns out to be narrow (paper or QR codes), a short form could be added later: the hashes added and removed since the last state, plus a digest of the full set.

This is the only data path out of the air gap, so it carries hashes, names and versions only, never file contents. `state.json` stays reviewable by a human.

### 3.4 Bundle (online → offline)

A bundle is **every blob the offline side lacks, plus the new snapshot roots, signed**.

- Snapshot changes need no diff format. A subtree that didn't change keeps its hash, which is already in `have.sha256`, so only the changed files and the nodes above them are sent.
- Git is the exception: its objects live in git repos. They go as `git bundle` files, made incrementally from the ref tips in `state.json`.

```
bundle-<id>/
  manifest.json        # format version, bundle id, new roots per source, git bundles, blob count/size
  manifest.json.sig    # OpenPGP v6 detached signature (ML-DSA-65+Ed25519) over manifest.json
  objects/…            # missing blobs: files and snapshot nodes (packed layout still open, §13)
  git/<host>/<owner>/<repo>.bundle
```

- **Signed once:** only `manifest.json` is signed. Everything else is reached by hash from the roots it lists, so one signature covers the whole bundle (§4).
- **Import:**
  1. verify the signature;
  2. store each blob and check its hash on arrival;
  3. apply the git bundles;
  4. activate every new root that is now complete.
  Importing the same bundle twice is harmless.
- **The online side is mostly a cache.** Given the state and upstream metadata, it can compute what is missing and stream it straight to the disk, so it does not need to hold the whole mirror.

## 4. Trust and integrity

- **Upstream content is served byte-identical.** Where upstream signs (apt's `InRelease`), clients check that signature end to end.
- **Hashes catch corruption.** Every blob is checked against its SHA-256, and every node against the hash its parent records.
- **Hashes don't catch forgery.** Someone with access to the disk in transit could build their own files, nodes and roots with consistent hashes. Most upstream content has no signature to fall back on: the crates.io index, PyPI pages, git refs, LFS, release assets, generic URLs, and in practice rustup (it only checks a `.sha256` file from the same server). And the mirror serves all of it under real domains, with a CA that every offline client trusts.
- **So the snapshot roots are authenticated:**
  - **By default:** a detached **OpenPGP v6 signature** (RFC 9580) over `manifest.json`. It uses the post-quantum hybrid **ML-DSA-65+Ed25519** (algorithm 30, RFC 9980), which is valid only if both halves verify.
    - The online side holds the secret key. The offline side gets the certificate on the first disk and confirms its v6 fingerprint (a SHA-256) by hand.
    - **Anyone can verify a bundle without `agm`,** using any tool that supports RFC 9980, for example a current Sequoia `sqv`:
      `sqv --keyring agm-signer.pgp manifest.json.sig manifest.json`.
    - **Library:** `pgp` (rPGP) ≥ 0.22 with only the `pqc` feature: pure Rust, built on RustCrypto `ml-dsa` / `slh-dsa`.
    - **Tested 2026-12-08:** rPGP 0.22.0 made a v6 ML-DSA-65+Ed25519 key and signature (3.4 KB signature, 8.9 KB certificate, ~4 ms to sign).
      - Sequoia 2.6.0 (pure-Rust backend) verified it and rejected a tampered file.
      - Debian 13's packaged `sqv` 1.3 (Sequoia 2.0, Nettle) is too old to know algorithm 30. GnuPG can't import v6 keys at all.
    - **Optional:** a second signature with SLH-DSA-SHAKE-128s (hash-based only) in the same `.sig` file. `agm` would require both; third-party tools usually accept either.
  - **Optional, no keys:** an operator confirms a short digest of `manifest.json`, read out on the online side (on paper or by phone), before import.
- **Not covered:** a compromised online machine. It signs whatever it fetched; the signature authenticates the channel, not upstream.
- **The returned state is not signed.** The online side rejects unknown hashes (§3.3), so a tampered state can only make the next export larger or smaller.
- **Derived files are generated offline.** The filtered indexes (§7) are computed by the offline side from the raw upstream indexes in its own store.

## 5. Serving on the air-gapped side

### 5.1 PKI

- Built in, using `rcgen`.
- The root CA is **generated on the offline side and its key never leaves it**.
- The server picks a leaf certificate per hostname from the TLS SNI field, using rustls `ResolvesServerCert`. Leaf certificates are issued on demand and cached.
- Optional: put **name constraints** on the CA, limiting it to the mirrored domains, so a leaked key can't impersonate anything else. The cost is that adding a new domain then needs an intermediate certificate.
- `agm` generates client trust setup: `update-ca-certificates`, `PIP_CERT` / `REQUESTS_CA_BUNDLE`, `NODE_EXTRA_CA_CERTS`, the Java keystore, and so on.

### 5.2 DNS

Both modes are supported, chosen per site:

- **Built in:** `agm serve --dns` runs a small authoritative DNS responder. It answers mirrored domains with the mirror's address and refuses everything else.
- **External:** `agm` emits a hosts file and dnsmasq/unbound/BIND snippets for an existing DNS server.

The usual setup is one Linux mirror host serving a LAN, but nothing assumes a single host. The served tree is plain files plus one binary.

### 5.3 HTTP

- The live tree is `www/<snapshot>/<host>/<path>`, built from **hardlinks** into the blob store. Most requests are therefore static file serving.
- One HTTPS server, virtual-hosted by SNI and `Host`. Rust handlers cover what static files can't:
  - git smart HTTP (§8);
  - the git web viewer (§8);
  - the Git LFS batch API (§8.3);
  - generating filtered indexes, if they are not materialized at import;
  - logging 404s into the wishlist.
- HTTP/2 is enabled; it helps cargo's sparse protocol, which makes many small requests.

## 6. Selection: the planner (`agm-plan`)

The planner is a pure function:

```
plan(upstream metadata, popularity data, offline state, config) -> Plan + Report
```

- `agm plan --dry-run`: a report per ecosystem with sizes, what was chosen, and what was cut and why.
- `agm plan --explain <pkg>`: why one package is in or out.

### 6.1 Roots by popularity

| Ecosystem | Popularity source | Per-version downloads |
|---|---|---|
| crates.io | Daily `db-dump.tar.gz`: all-time, recent (90-day) and per-version downloads | yes |
| PyPI | top-pypi-packages monthly list (30 days); BigQuery public dataset if available | BigQuery only |
| Debian | popcon (`by_inst`, `by_vote`), `Priority`, tasks | n/a (one version per suite) |
| Ubuntu | `main` component and seeds; Debian popcon as a stand-in for `universe` (Ubuntu popcon is dead) | n/a |
| Git | source repos of mirrored packages (`repository`, `project_urls`), plus an explicit list | n/a |

**Version policy per root:** `latest`, `latest-per-major`, `latest-n`, or `cover-recent = <fraction>`. The last one keeps the fewest versions that together account for the given share of recent downloads.

### 6.2 Budget: greedy by marginal cost

```
selected   = pins ∪ lockfile entries ∪ wishlist ∪ closure(have.sha256)      # mandatory
candidates = ranked roots with score (weighted all-time / recent downloads)
loop:
    for each candidate: cost = size(closure(candidate) − selected)          # marginal
    take the best score / cost that still fits
    selected ∪= closure(candidate)                                          # all or nothing
```

Dependencies are shared, so marginal cost falls as the set grows. A root whose closure doesn't fit is skipped whole, never added partly.

There are two budgets:

- **store budget:** total offline capacity, per ecosystem or global with weights;
- **export budget:** the size of the transfer disk.

When the export budget binds, priority runs: wishlist → pins and lockfiles → updates of what is already offline (security fixes) → new popular roots. Anything cut stays queued for the next round.

### 6.3 Retention

- Nothing is removed offline unless a GC policy says so.
- GC also respects the closure rule (§7), so it never breaks a dependency chain.

## 7. Dependency closure

### 7.1 The rule

> For every package version that is offline, every dependency it declares (for the configured targets) is met by at least one version that is also offline.

`agm verify` checks this rule mechanically on the offline side.

### 7.2 Why served indexes must be filtered

- Cargo and pip pick the **newest** version that fits a requirement.
- If the served index lists versions we don't have, they choose a missing one and fail.
- So the served index lists only what is present:

| Ecosystem | Upstream index signed? | Served index |
|---|---|---|
| crates.io sparse index | no (checksums per file, inside the index) | filtered to versions we have; `.crate` files byte-identical |
| PyPI simple (PEP 503/691) | no | filtered to files we have; files byte-identical |
| apt | yes (InRelease, GPG) | upstream unchanged by default. Safe because apt has one candidate version per package, so following dependencies through the upstream index is deterministic. Optional: filtered index re-signed with an offline key, so `apt search` only shows what's installable. |

The filtered indexes are computed **offline**, from the raw upstream index and the full store. Content from earlier bundles therefore counts automatically.

Limit: if two pinned roots genuinely conflict (pip allows one version per package per environment), install fails online too. The planner reports such conflicts.

### 7.3 Per-ecosystem rules (conservative)

**Cargo**

- Dependencies followed: normal and build dependencies, plus **all optional dependencies** (enabled features are unknown).
- Dev dependencies only if `dev_deps = true`.
- For each requirement: the newest matching version that isn't yanked, plus any version that a pin or lockfile requires.
- Cargo allows several semver-incompatible versions side by side, so the rule is close to a full guarantee. The exceptions are `links` conflicts and exact `=` pins.

**PyPI**

- Environment markers are evaluated against a configured **target matrix** (Python versions × platforms), taking the union over targets.
- Extras: all, except those on a deny-list (for example `all`, `dev`, `test`, `docs`).
- Wheels: only those whose tags match a target; the sdist is always included as a fallback.
- sdists: their `build-system.requires` are also included (setuptools, hatchling, …).
- Metadata comes from PEP 658 `.metadata` files, with `PKG-INFO` as a best-effort fallback. Packages that used the fallback are flagged in the report.

**apt**

- **Recommended mode: `full`.** Mirror an entire suite × component × arch. The served index is upstream's signed index unchanged, so a full mirror means every package apt lists is actually installable. Debian main amd64 is roughly 100–150 GB per release.
- **`subset` mode** (for tight budgets) selects roots by popcon and follows dependencies. apt then lists packages that aren't present, and only those fail.
- Relationships followed in `subset` mode: `Pre-Depends`, `Depends` and `Recommends` (apt installs Recommends by default).
- For `a | b`: every alternative. For a virtual package: every provider.
- Always included: `Essential: yes` and `Priority: required`.
- A **dist set** (for example `bookworm + bookworm-updates + bookworm-security`) is resolved as one universe.
- Optional: source packages and `Build-Depends`.

## 8. Git

Repositories are mirrored with **full history** (all branches and tags).

### 8.1 Repositories

- **Fetching online:** `git clone --mirror` / `git fetch`.
- **Transfer:** `git bundle create <file> ^<offline_tip>… <new_tip>…`, using the ref tips from the state file. Only the new objects cross.
- **Serving:** smart HTTP through `git http-backend`, at `https://github.com/<owner>/<repo>(.git)` and the GitLab equivalents.
- **Web viewer:**
  - built into `agm-serve`, on the same URLs;
  - shows tree, blob, log, commit and diff, and renders the README;
  - reads the repo through a long-running `git cat-file --batch`, so it adds no Rust crates;
  - shows LFS files with their real content, not the pointer.
- **`raw.githubusercontent.com`:** answered from the git objects. LFS pointer files are served as pointers, as upstream does.

### 8.2 Release assets and archives

- **Release assets:** the `github-release` source (§9.3) mirrors `github.com/<o>/<r>/releases/download/<tag>/<file>`. Offline, the file is served directly at that URL, with no redirect.
- **`/archive/` tarballs:** not guaranteed to be byte-stable, so they are mirrored as plain files only on demand (wishlist or explicit list).

### 8.3 Git LFS

- **Finding LFS objects:** scan the repo for LFS pointer blobs (small blobs starting with `version https://git-lfs.github.com/spec/v1`). Each pointer gives an `oid sha256:<hex>` and a size.
- **Which objects:** set by a per-repo policy (§10):
  - `tips`: pointers reachable from branch and tag tips (default);
  - `tags`: as `tips`, plus every tag in history;
  - `all`: every pointer in history.
  The planner counts LFS sizes against the budget.
- **Fetching online:** our own Rust client for the LFS batch API, so no `git-lfs` binary is needed online.
  - It POSTs `<repo>.git/info/lfs/objects/batch` with `operation: download`, then downloads each returned `href`.
  - The LFS URL comes from `.lfsconfig` when the repo sets one (that host is mirrored too); otherwise the default `<repo>.git/info/lfs` is used.
- **Storage:** an LFS oid *is* the SHA-256 of the content, so objects go straight into the blob store and are checked on arrival.
- **Serving offline:**
  - `agm-serve` implements the batch API at the same URL. For download requests it answers with `href`s pointing back to itself (`…/info/lfs/objects/<oid>`).
  - Objects that are missing are reported as `404` errors in the batch response and logged to the wishlist.
  - `media.githubusercontent.com/media/<o>/<r>/<ref>/<path>` serves the resolved LFS content.
  - Upload and locking endpoints answer "not supported": the mirror is read-only.
- **Clients:** they need the `git-lfs` client installed. Its binaries are mirrored through `github-release` (`git-lfs/git-lfs`) and apt.

## 9. Sources

Each source is a plugin implementing one trait:

- `metadata()`: versions, dependencies and sizes from upstream indexes;
- `popularity()`: ranking data;
- `deps(version, targets)`: dependencies for the planner;
- `fetch(objects)`: download into the store;
- `serve_index(raw_index, present)`: build the filtered index (offline).

| Source | Upstream hosts |
|---|---|
| `cargo` | `index.crates.io`, `static.crates.io` |
| `pypi` | `pypi.org`, `files.pythonhosted.org` |
| `apt` | `deb.debian.org`, `security.debian.org`, `archive.ubuntu.com`, `security.ubuntu.com`, … |
| `git` | `github.com`, `gitlab.com`, `raw.githubusercontent.com`, `media.githubusercontent.com`, LFS hosts |
| `rustup` | `static.rust-lang.org`, `sh.rustup.rs` |
| `uv` | `astral.sh`, `github.com` (uv and python-build-standalone releases) |
| `github-release` | `github.com/<o>/<r>/releases/download/…` |
| `http` | any explicit URL list |

### 9.1 apt

Pinning an old apt version uses `snapshot.debian.org`. The package is published in a small extra repo signed with the offline key.

### 9.2 Rust toolchains (`rustup`)

- **What upstream serves:**
  - rustup itself: `sh.rustup.rs` (install script), `static.rust-lang.org/rustup/dist/<triple>/rustup-init`, and `rustup/release-stable.toml` for self-update;
  - channel manifests: `static.rust-lang.org/dist/channel-rust-<channel>.toml` with `.sha256` and `.asc`, where the channel is `stable`, `beta`, `nightly` or a version like `1.83.0`. Dated copies live under `dist/<date>/`;
  - component tarballs listed in each manifest, with hashes.
- **Selection:** toolchains × host triples × cross targets × components.
  - **Toolchains:** for example the last N stables, explicit versions, a few dated nightlies.
  - **Components:** the profile (`minimal`, `default` or `complete`) for each host, `rust-std` for each cross target, and extra components such as `rust-src`, `rust-analyzer` or `llvm-tools`.
  - **Dependencies:** a toolchain is always mirrored with every component of its profile for each host. Otherwise `rustup toolchain install` fails.
- **Pins:** `rust-toolchain.toml` files collected by `status --scan` become toolchain pins.
- **Manifests:** served byte-identical, so rustup's `.sha256` check passes. Only the `xz` artifacts are mirrored by default (rustup prefers them); `gz` is an option.
- **Clients:** rustup works unchanged, with no `RUSTUP_DIST_SERVER` to set, because we own the domains.

### 9.3 Python toolchains and uv (`uv`)

- **uv binary:**
  - from `github.com/astral-sh/uv/releases/download/<ver>/uv-<triple>.tar.gz` (via `github-release`);
  - plus the installer script at `astral.sh/uv/install.sh`;
  - uv is also on PyPI, so the `pypi` source covers `pip install uv`.
- **Python builds:**
  - `uv python install` downloads python-build-standalone archives from `github.com/astral-sh/python-build-standalone/releases/download/<date>/cpython-<ver>+<date>-<triple>-<flavor>.tar.gz`;
  - uv knows the URLs and SHA-256s from download metadata embedded in each uv release.
- **Selection:** uv versions × Python versions (CPython, optionally PyPy and free-threaded builds) × triples × flavor (`install_only_stripped` by default).
  - The metadata of every mirrored uv version is read, so each uv offline finds the exact builds it expects.
  - `[pypi] targets` and the Python toolchains chosen here should match.
- **To verify during implementation:** whether recent uv versions fetch download metadata at run time rather than embedding it. If they do, that URL is mirrored as well.
- **Pins:** `.python-version` and `uv.lock`'s `requires-python`, collected by `status --scan`.

### 9.4 GitHub release assets (`github-release`)

- Per repo: which tags (`latest`, `latest-n`, a pattern) and which asset name patterns.
- Assets are fetched through the API's redirect and stored by SHA-256.
- Offline, they are served at the original `releases/download` URL.

## 10. Configuration (sketch)

```toml
[cargo]
budget    = "150GiB"
roots     = [{ rank = "recent", top = 5000 }, { rank = "all-time", top = 3000 }]
versions  = { policy = "cover-recent", threshold = 0.9, max = 4 }
dev_deps  = false
pins      = ["serde@=1.0.210", "tokio@1.40", "rustls@0.23"]   # forced in, with closure
hold      = ["openssl-sys@=0.9.103"]                          # exactly this version only
exclude   = ["windows-*"]                                     # never a root
lockfiles = ["inputs/**/Cargo.lock"]

[pypi]
budget       = "200GiB"
targets      = [{ python = ["3.11", "3.12"], platform = ["manylinux_2_28_x86_64"] }]
extras       = { default = "all", deny = ["all", "dev", "test", "docs"] }
pins         = ["numpy==1.26.4", "django>=4.2,<5"]
requirements = ["inputs/**/requirements*.txt", "inputs/**/uv.lock"]

[apt.debian-bookworm]
mode       = "full"                    # recommended; or "subset"
dists      = ["bookworm", "bookworm-updates", "bookworm-security"]
components = ["main"]
arch       = ["amd64"]

[apt.ubuntu-noble]
mode       = "subset"
dists      = ["noble", "noble-updates", "noble-security"]
components = ["main", "universe"]
arch       = ["amd64"]
roots      = [{ component = "main" }, { rank = "popcon-inst", top = 8000 }]
pins       = ["postgresql-16"]

[rustup]
toolchains = [{ stable = "latest-n", n = 4 }, "1.75.0", "nightly-2026-11-01"]
hosts      = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]
targets    = ["wasm32-unknown-unknown", "x86_64-unknown-linux-musl"]
profile    = "default"
components = ["rust-src", "rust-analyzer", "llvm-tools"]
formats    = ["xz"]

[uv]
versions = { policy = "latest-n", n = 3 }
pythons  = ["3.10", "3.11", "3.12", "3.13"]
triples  = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]
flavors  = ["install_only_stripped"]

[git]
repos         = ["github.com/rust-lang/rust", "gitlab.com/gitlab-org/gitlab-runner"]
from_packages = true                    # source repos of mirrored crates/packages
lfs           = "tips"                  # tips | tags | all | none

[git.repos."github.com/example/datasets"]
lfs = "all"

[github-release]
"git-lfs/git-lfs"   = { tags = "latest-n:2", assets = ["*linux-amd64*", "*linux-arm64*"] }
"BurntSushi/ripgrep" = { tags = "latest", assets = ["*x86_64-unknown-linux-musl*"] }

[http]
urls = ["https://example.org/some/file.tar.gz"]
```

## 11. Implementation

### 11.1 Dependencies

| Need | Choice | Note |
|---|---|---|
| async runtime, HTTP client and server | `tokio`, `hyper`, `hyper-util` | one stack for both sides |
| TLS | `rustls` with the `ring` provider | avoids aws-lc's cmake build |
| certificates | `rcgen` | |
| hashing | `sha2` | |
| bundle signatures | `pgp` (rPGP) with `default-features = false, features = ["pqc"]` | OpenPGP v6, ML-DSA-65+Ed25519 (§4). About 157 crates in total, no C. Chosen over `sequoia-openpgp` (about 172 crates), whose pure-Rust backend Sequoia itself still calls "not production ready" |
| formats | `serde`, `serde_json`, `toml` | |
| decompression | `flate2` (miniz_oxide backend) | Debian ships `.gz` indexes; rustup `.tar.xz` and Python archives are stored as-is, never unpacked |
| CLI | `lexopt` (or `clap`) | |
| Git | system `git` binary | transfer (bundles), serving (`http-backend`) and viewer (`cat-file --batch`) |
| Git LFS | own batch-API client and server | no `git-lfs` binary needed on the mirror |
| metadata store | JSON manifests + filesystem | `redb` (pure Rust) if full-scale crates.io makes this slow |

The only external runtime dependency is `git`.

### 11.2 Workspace layout

```
crates/
  agm-core/      store, snapshots, state file, bundle format, signing
  agm-plan/      planner, closure, budget, reports
  agm-pki/       CA, leaf issuing, trust-setup generation
  agm-serve/     HTTPS server, vhosts, index filtering, git http + viewer, 404 log
  agm-src-http/  generic URL source
  agm-src-cargo/
  agm-src-pypi/
  agm-src-apt/
  agm-src-git/   (incl. LFS)
  agm-src-rustup/
  agm-src-uv/
  agm-src-ghrel/  GitHub release assets
  agm/           CLI binary
```

### 11.3 Phases

1. **Core loop:** blob store, snapshots, `status` / `export` / `import` with signing, the generic `http` source, and `serve` with the PKI. This proves the sneakernet loop end to end.
2. **Planner + cargo:** popularity from the db-dump, closure, budget, filtered sparse index, `verify`.
3. **Toolchains:** `github-release`, `rustup`, then `uv` with Python builds.
4. **PyPI.**
5. **apt** (Debian, then Ubuntu): full mode first, subset mode after.
6. **Git:** bundles, smart HTTP, web viewer, then LFS.
7. **Refinements:** built-in DNS responder, filling the wishlist, `status --scan`, splitting across disks, GC, re-signed apt indexes, more ecosystems.

## 12. Decisions

Decided 2026-12-08:

1. **Filtered indexes for cargo and PyPI:** yes (§7.2).
2. **apt index:** upstream unchanged. Full-suite mirroring (`mode = "full"`) is recommended for Debian and Ubuntu, and subset mode stays available (§7.3).
3. **Dependency defaults:** all optional Cargo dependencies; all PyPI extras except a deny-list (§7.3).
4. **Git implementation:** system `git` for transfer, serving and the viewer. gix was ruled out: it has no server side, no bundle support and no delta compression (gitoxide `crate-status.md`, checked 2026-12).
5. **Git history:** full history.
6. **DNS:** both a built-in responder and generated configs for external DNS servers (§5.2).
7. **State returned to the online side:** the full list of blob SHA-256s, not bundle ids (§3.3).
8. **Snapshots:** content-addressed trees in the blob store, identified by root hash (§3.2). Bundles are simply the missing blobs plus the new roots.
9. **Bundle authentication:** post-quantum hybrid, kept OpenPGP-compatible so third parties can verify: a v6 ML-DSA-65+Ed25519 signature (RFC 9980) made with rPGP. Manual digest check as an option (§4).
10. **Ecosystems on day one:** Debian, Ubuntu, crates.io, PyPI, Git with LFS, rustup toolchains, uv and its Python toolchains, plus GitHub release assets.

## 13. Open questions

- Online/offline interface details still to specify: exact encodings (root, tree node, manifest, `have.sha256`) and format versioning, in-flight rounds, splitting across disks, pack files instead of one file per blob on the transfer disk, keys and getting started, a review step and redaction for the return path.
- rPGP: read its security status (`docs/SECURITY_STATUS.md`, which mentions an audit by Radically Open Security) and check the `ml-dsa` advisory it once ignored in `cargo-deny`, before relying on it.
- Is the uv download metadata embedded in the binary, or fetched at run time (§9.3)? To verify during implementation.
