# agm online/offline protocol — v1

Status: **draft**. This document specifies everything that crosses the air gap, and how each side must handle it. It is normative for the formats it defines. [`DESIGN.md`](../DESIGN.md) gives the background and the reasons.

The key words MUST, MUST NOT, SHOULD and MAY are used as in RFC 2119.

## 0. Overview

```
 OFFLINE                          carried out                          ONLINE
 agm import  ◀── volumes: per-repository transitions, signed ────────  agm export
 agm status  ── when behind or wanting something, on paper: ─────────▶ agm plan
                "crates-top5000 41-QK" lines, repair lines
             ── optional: report.json (wishlist, scan, errors) ──────▶
             ── recovery only: have list for one repository ─────────▶
```

- **Store:** a content-addressed blob store, where a blob's id is its SHA-256 (§2).
- **Repository:** the unit of mirroring, configured online: one upstream source type plus a selection, for example `crates-top5000`, `debian-bookworm` (the suite with its updates and security pockets), or `git-rust` (a group of git repos). It is also the unit of dependency closure and budget. Online, a repository is a view of an upstream that several repositories may share (DESIGN decision 38); nothing in this protocol depends on it until B20 records the upstream in the root.
- **Snapshot:** a coherent state of one repository. It is a Merkle tree of blobs, and its root hash is its id (§3).
  - Each repository has a **linear history** online: snapshot `#1`, `#2`, … (its sequence number).
- **Transition:** moving one repository from snapshot `#a` to `#b`. It carries the blobs the site lacks and the snapshot roots to keep (§5).
- **Volume:** one disk's worth of transfer, carrying transitions for any number of repositories. Signed.
- **Repository state:** for each repository a site subscribes to, the sequence number it has reached.
- **Channels:** feedback-free update streams with a cadence, e.g. weekly or monthly releases covering every repository (§5.6). Subscribers send **nothing back**.
- **Feedback mode:** a site that is behind, or that wants something (wishlist, repair), sends short per-repository lines on paper (§4.2).
- **Holes:** a scanner or security policy on the way may remove or alter payload files.
  - The offline side records them as the **missing set** and still activates the snapshots: they are **partial snapshots**.
  - Missing files answer `410 Gone`. Everything that doesn't depend on them keeps working.
  - Holes stay offline knowledge. They are reported only to ask for a repair (§4.2.2).
- **Online memory:** only per-repository histories, which every site shares. Nothing links repositories to each other or to a site. Everything a site reports is used for one planning run, then deleted (§4.0).
- **Rules:** import and transitions (§6), activation (§7), in-flight rounds (§8), trust and keys (§9), wishlist handling (§10), review of the return path (§11).

### Return path tiers

| Tier | What crosses | Needs a device? | When |
|---|---|---|---|
| — | nothing | — | channel subscribers (§5.6) |
| 0 | repository state lines, optionally repair lines | no: paper | when a site is behind, or wants a repair |
| 1 | `report.json`: wishlist, scan results, repairs, import errors | yes: outbound media, write-once preferably | when the offline side wants something, or after an error |
| 2 | a have list for one repository + `report.json` | yes | recovery, when the online side doesn't recognise a repository state (§4.5) |

### Sites

There are several offline sites, and **the protocol carries no site identity**, not even indirectly:
- **No combinations online:** the set of repositories a site subscribes to would be a fingerprint of that site. The online side never stores one. Histories are per repository and shared by all sites.
- **Volumes are site-agnostic:** they carry transitions, each valid for any site at its base snapshot. One set of disks can serve every site.
- **Subscriptions are offline:** each site chooses which repositories it imports. Its site label is local only.
- **Combinations are transient:** they exist only on paper a site sends when it is behind, and the operator may even send one repository per sheet.

## 1. Conventions

- **H(x):** SHA-256 of the bytes `x`.
  - In binary formats: 32 raw bytes.
  - In text: 64 lowercase hex characters.
- **Integers in binary formats:** unsigned, big-endian (`u8`, `u16`, `u32`, `u64`).
- **Timestamps:** RFC 3339 UTC with second precision in the `Z` form, e.g. `2026-12-08T19:47:50Z`. Offsets such as `+00:00` are not used, so a timestamp is always exactly 20 characters.
- **Canonical JSON (CJSON):** used wherever bytes are hashed, and by every JSON document of this protocol:
  - UTF-8;
  - **an object's fields in the order its format lists them**: each format below gives its fields in order, in its example and its table, and an optional field that is absent leaves the others in that order. A format lists its small fields first and its long lists last, so a reader knows what a list belongs to before the list begins (decision 43);
  - **a map's keys sorted by their UTF-8 bytes**: a map is an object whose keys are data, not fields (a repository id in `report.json`'s `repositories`, a group name in `trust/groups.json`); each format says which of its objects are maps;
  - no insignificant whitespace;
  - no floating-point numbers; integers only, in `[0, 2^53)`;
  - strings escaped as RFC 8785 (JCS) specifies: `\"`, `\\`, `\b`, `\f`, `\n`, `\r`, `\t`, other control characters as `\u00xx` in lower case, nothing else escaped.

  CJSON is therefore not JCS: the field order comes from the format, not from sorting, and only the agm writer of a format makes its canonical form. Nothing needs another: every hash and signature is over the bytes as written, and a reader accepts the fields in any order (still strictly, below). The `tid` (§4.2.2) is the hash of the transition object's own bytes, as `volume.json` holds them.
- **Format tags:**
  - Every JSON document has a top-level field `"agm": "<kind>/<major>"`.
  - Every binary format starts with a 4-byte magic and a `u8` major version.
  - A reader MUST reject a major version it does not know.
- **Strict parsing:** all JSON defined here is parsed strictly.
  - Unknown fields, wrong types and duplicate keys are errors.
  - Strings have the length and character limits given with each field.
  - On the online side this is also a security control: it leaves no room to smuggle data out of the air gap (§11).
- **Repository id:** the configuration key of a repository, e.g. `crates-top5000`, `debian-bookworm`, `git-rust`. Pattern: `[a-z0-9][a-z0-9.-]{0,63}`.
- **Sequence number:** a repository's snapshots are numbered `1, 2, …` online, in creation order. `0` means "nothing yet".
- **Reference time and determinism:** every online planning run has a **reference time**, declared with its inputs (§9.5). Every time written online into a hashed or signed document (`created` in roots and in `volume.json`, the bundle id) is that reference time, never the clock. Snapshots, transitions and `volume.json` are then pure functions of the inputs, the configuration, the repository histories and the reference time: the same run gives byte-identical results, so a sign host can rebuild and compare them (§9.5). Transport archives need not be identical (§5.5).

## 2. Blob store

- A **blob** is a byte string identified by `H(bytes)`. Blob kinds:
  - **leaves:** upstream files, LFS objects, git ref lists;
  - **tree nodes** (§3.2);
  - **snapshot roots** (§3.1).
- **Structural blobs:** snapshot roots, tree nodes, `.agm-refs`, `.agm-names` (§3.3) and the raw upstream index files a source declares structural (e.g. `InRelease`, `Packages*`, crates.io index files, PyPI pages, rustup manifests). They MUST all be present for a snapshot to be used.
- **Payload blobs:** everything else (packages, archives, LFS objects, release assets). They MAY be missing (holes, §4.1).
- **Main store** (offline): holds exactly the blobs reachable from the **kept roots**, minus the **missing set** (§4.1). This is the **store invariant**.
  - `agm import` and `agm gc` maintain it.
  - `agm verify` checks it, by walking every kept root and checking every blob's presence and hash.
- **Staging area** (offline): holds blobs from volumes that verified but can't be applied yet (§6.3). Staging isn't part of the repository state. Its blobs move to the main store when the volume that brought them is applied.
- **Local store** (offline): holds everything derived offline. It is never reported, and the online side never learns its hashes. It contains:
  - filtered cargo/PyPI indexes;
  - re-signed apt indexes;
  - the offline CA and the leaf certificates it issues;
  - overlay trees: derived files stored as sha256-named blobs, with tree nodes in the §3.2 format, one overlay root per repository (§12);
  - the live pointers `live/<repository>` (§7.3).
- **On-disk layout** (informative, DESIGN.md §3.1): small blobs and all offline state in a `redb` database; large blobs as files under `objects/<hex[0..2]>/<hex[2..]>`, written to a temporary file, checked against their hash, then renamed into place. Staging uses the same scheme. Nothing in this protocol depends on the layout.
- **Git objects** are not blobs. They live in bare repositories under `git/<host>/<path>.git` (§3.4).

## 3. Snapshots

### 3.1 Root

A root is a CJSON blob:

```json
{
  "agm": "snapshot/1",
  "repository": "crates-top5000",
  "kind": "cargo",
  "seq": 42,
  "created": "2026-12-08T19:47:50Z",
  "upstream_point": "db-dump 2026-12-08",
  "parent": "<hex root id> | null",
  "tree": "<hex tree node id>",
  "files": 1834211,
  "bytes": 212345678901
}
```

| Field | Meaning |
|---|---|
| `repository`, `kind` | the repository id, and its source type (`apt`, `cargo`, `pypi`, `rustup`, `uv`, `git`, `github-release`, `http`) |
| `seq` | the snapshot's sequence number in its repository's history |
| `created` | the planning run's reference time (§1). Informative. |
| `upstream_point` | free text, at most 200 printable ASCII characters. Identifies the upstream state, e.g. the `Date:` of Debian's `Release`. |
| `parent` | the root of snapshot `seq - 1` of this repository, or `null` for `seq = 1`. |
| `tree` | the top tree node |
| `files`, `bytes` | totals over all leaves; checked at activation |

The fields come in the example's order (§1).

A repository that is a **view** of an upstream (decision 38) names it: the same document with two more fields, after `kind`.

| Field | Meaning |
|---|---|
| `upstream` | the upstream id, with the repository id's pattern (§1) |
| `suites` | apt only, and required there: the suites the snapshot serves, each the URL of its `dists/<suite>` directory (`https://deb.debian.org/debian/dists/trixie`), under the archive's base and under every other name the snapshot serves it at (`also`), 1 to 1024 of them, each 1 to 512 printable ASCII characters without a space, sorted bytewise and distinct. Absent for every other kind. |
| `repositories` | `github-release` and `git` only, and required there, sorted and distinct, 1 to 1024. For `git`, the repos of the group, `<host>/<path>` without `.git`, at most 200 bytes each: a lowercase host name, then segments of ASCII alphanumerics, `.`, `_`, `-`, `+` or `~` that are not `.`/`..`, do not start with `.agm-` and do not end with `.git`. For `github-release`, the `owner/repository` names whose release-asset paths the root serves. Owner and repository are 1–100 ASCII alphanumerics, `.`, `-` or `_`, and not `.`/`..` or a hidden `.agm-` prefix. Absent for every other kind. F2 uses this set for the overlap rule below; it contains no credentials or API/storage URLs. |

```json
{
  "agm": "snapshot/1",
  "repository": "debian-13",
  "kind": "apt",
  "upstream": "debian",
  "suites": [
    "https://deb.debian.org/debian-security/dists/trixie-security",
    "https://deb.debian.org/debian/dists/trixie",
    "https://deb.debian.org/debian/dists/trixie-updates"
  ],
  …
}
```

- A root is a view's exactly when it has `upstream`; `suites` or `repositories` without it is invalid. Apt, `github-release` and `git` roots always name their upstream, the last two with `repositories`; a `github-release` or `git` root without them is invalid on both reading and writing, so overlap cannot fall back to upstream comparison.
- A root that names no upstream is its own upstream, under its repository id.
- **Overlap.** Two roots of different repositories **overlap** when they would serve the same paths, and the site would answer each path from only one of them (§6.3). Whatever upstreams they name, two roots of one kind overlap when:
  - both list suites and share one;
  - both are `github-release` roots, or both `git` roots, and their `repositories` sets intersect (one shared name is enough; disjoint sets may share a host);
  - both are `rustup` roots: **every two distinct rustup roots overlap**, whatever their upstream names or selected leaves, because the kind serves the fixed `static.rust-lang.org` and `sh.rustup.rs` hosts (decision 52). Online configuration therefore allows exactly one rustup repository; this root rule also protects sites from hand-edited or older configurations;
  - otherwise, they name the same upstream, or their kind serves one index on a fixed host (`cargo`, `pypi`, §3.3).

  Roots of different kinds never overlap. They may still serve the same paths: a `uv` and a `github-release` repository that take the same releases both hold `github.com/<owner>/<repo>/releases/download/…`, the same files fetched from the same URLs. A site serves their union, each path from the first in lookup order (§12), a hole from another that holds the same file; `agm plan` warns of each path two of them hold with different content, an asset replaced upstream between their syncs (decision 65). Golden vectors: `tests/golden_formats.rs`, `ROOT_VIEW_CJSON`, `GIT_ROOT_CJSON` and `GITHUB_RELEASE_ROOT_CJSON` (the last also pins `repositories` field order and its root id).

The **snapshot id** is `H(root bytes)`.

### 3.2 Tree nodes

A tree maps paths to leaves. The top level of a snapshot's tree has one entry per **host name**, e.g. `index.crates.io` and `static.crates.io`. Below that, each path segment of the URL is one tree level.

Online, an upstream URL becomes a snapshot path only when it is `https://`, its host a plain lower-case DNS name (`[a-z0-9.-]`: no port, no user, no IP literal), and its path has no query, fragment, space, control character, `.` or `..` segment; any other URL is refused, one rule for every kind (`agm_core::url`).

**Entry names:**
- 1–255 bytes of UTF-8, the percent-decoded URL path segment;
- MUST NOT contain `/` or NUL, and MUST NOT be `..`;
- the name `.` is reserved: it stores the content served for the directory URL itself (a path ending in `/`), e.g. PyPI's `/simple/<project>/`.

**Directory node** (magic `AGMT`):

```
"AGMT"  u8 version=1  u8 node_type=0 (directory)  u16 reserved=0
u32 count
count × entry, sorted by name bytes, strictly increasing:
    u16 name_len   name[name_len]
    u8  type        0 = file leaf, 1 = tree node
    [32] hash
    u64 size        file: byte length; tree: sum of file bytes below it
    u16 attrs_len   attrs[attrs_len]   (TLV records, sorted by tag, unique tags)
```

**Attributes** are TLV records: `u8 tag, u16 len, value`.
- Tag `1`, `content-type`: an ASCII media type, at most 127 bytes. Present only when the source's default mapping (§12) gives the wrong type.
- Tag `2`, `last-modified`: an RFC 3339 timestamp. Optional; used for HTTP `Last-Modified`.
- Other tags are reserved. A reader MUST reject a node that has one.

**Bucket node**, for large directories:

- A directory with more than **T = 4096** entries in format v1 MUST be stored as a bucket node:

  ```
  "AGMT"  u8 version=1  u8 node_type=1 (bucket)  u8 depth  u8 reserved=0
  u16 count
  count × { u8 prefix  [32] child_hash  u64 bytes }   sorted by prefix, strictly increasing
  ```

- Entry `e` of a bucket at depth `d` goes to the child for `prefix = H(e.name)[d]`.
- Each child is a directory node, or a bucket node at depth `d+1` if it still has more than T entries.
- Empty children are omitted.
- Every encoding choice is fixed (sort order, bucketing, T, no optional padding). So both sides MUST produce byte-identical nodes for the same content. Any change requires a new version.

### 3.3 What a snapshot contains

- A snapshot contains exactly what is **served raw**: the upstream index files, unchanged, plus the files shipped.
- A raw index may mention files that are not shipped. Derived (filtered) indexes are not in the snapshot.
- Per source type:

| Kind | Top-level hosts | Notes |
|---|---|---|
| `apt` | the hosts of its archives and the other names each is served under, e.g. `deb.debian.org` and `security.debian.org` | `dists/<suite>/…`: `InRelease`, `Release`, `Release.gpg`, one compressed variant of each configured index kind (`docs/refs/apt.md` §4), and their `by-hash/<Hash>/<hex>` names; `pool/…`; and `.agm-keyring` at each archive's base, the keyring its suites were verified against (B16) |
| `cargo` | `index.crates.io`, `static.crates.io` | sparse index files (`config.json` included), `.crate` files, and `index.crates.io/.agm-names` |
| `pypi` | `pypi.org`, `files.pythonhosted.org` | `simple/<p>/.`: the PEP 691 page of each selected project, as `?format=application/vnd.pypi.simple.v1+json` gives it; `pypi/<p>/<v>/json`: the JSON API page of each selected version (decision 60), both as raw metadata; the selected distribution files, the `.metadata` file of each wheel among them that has one (`<file>.metadata`), and `pypi.org/.agm-names`. The root `simple/` page is an online input only, never a leaf (H6) |
| `rustup` | `static.rust-lang.org`, `sh.rustup.rs` | manifests: tracking `dist/channel-rust-<stable|beta|nightly>.toml`, explicit version `dist/channel-rust-<version>.toml`, dated `dist/<date>/channel-rust-<channel>.toml` (and `dist/<date>/channel-rust-<version>.toml` when mirrored), each with `.sha256` and `.asc`; component archives at their manifest URLs; `rustup/release-stable.toml`; `rustup/dist/<triple>/rustup-init[.exe]{,.sha256}` and `rustup/archive/<version>/<triple>/rustup-init[.exe]{,.sha256}` (Windows triples use `rustup-init.exe`/`rustup-init.exe.sha256`); the installer script at `sh.rustup.rs/` (unsuffixed on every platform; the host's `.` entry). Decision 48: `latest-n` takes the last N dated manifests, counting point releases separately; every selected release serves its dated and versioned manifest, only the newest selected release of each tracking channel also serves the canonical tracking path, and explicit version/dated-only selections serve only their own paths. The **only** online enumeration input is exactly `https://static.rust-lang.org/manifests.txt`; it is never a snapshot leaf (`docs/refs/rustup.md` §2–§3) |
| `uv` | `github.com`, `releases.astral.sh`, `astral.sh` | `github.com/astral-sh/uv/releases/download/<v>/<asset>`: of each selected uv release, the archive of each triple (`uv-<triple>.tar.gz`, `.zip` on Windows) with its `.sha256`, `uv-installer.sh`, `uv-installer.ps1`, `sha256.sum` and `dist-manifest.json`; `github.com/astral-sh/python-build-standalone/releases/download/<build>/<file>`: the builds the release's list names for the configured Pythons and triples, the `%2B` of the list's URL a `+` in the tree. Each also below `releases.astral.sh/github/<uv|python-build-standalone>/releases/download/…`, the same blob; each release's installer also at `astral.sh/uv/<v>/install.sh` and `releases.astral.sh/installers/uv/<v>/uv-installer.sh`, and the newest selected release's at `astral.sh/uv/install.sh` and `releases.astral.sh/installers/uv/latest/uv-installer.sh` (decision 61). Each release's list, `download-metadata.json` at its tag, is an online input only, never a leaf (H8) |
| `github-release` | `github.com` | `<o>/<r>/releases/download/<tag>/<asset>`, served directly with no redirect; the API host and the redirect's storage host are never snapshot hosts. Owner/repository segments and tags/asset names are restricted to `[A-Za-z0-9._+-]` (100/100/255 bytes), so `/`, non-ASCII, `%`, spaces and hidden `.agm-` segments are refused rather than ambiguously encoded or made structural/unservable. Every selected asset's exact canonical URL is validated before download. API `content_type` and `updated_at` are not carried; §12's extension default applies (`docs/refs/github-release.md` §2–§5) |
| `http` | any host | listed URLs |
| `git` | the repos' hosts, and those of the other LFS servers their `.lfsconfig` names | see §3.4 |

- **Rustup alias verification:** for every manifest alias required by decision 48, the online sync fetches that alias's `.sha256` first, requires its exact two-space `<64hex>  <alias filename>` form (with at most one trailing LF), then fetches the manifest and checks its bytes against that sidecar, and finally fetches its `.asc`, carried unchanged and unchecked (decision 37). Every alias and both sidecars are mandatory (decision 55); aliases of one release must have identical manifest bytes/hash, while different releases may differ. Explicit-version aliases must also be compatible with the manifest's actual release version, including rustup's partial-version and unspecified-beta forms. A missing sidecar/alias, hash/name mismatch, incompatible release, or cross-selector path/URL/hash/size conflict fails the view and preserves its previous selection. Component archives must occur at the exact URL/hash pair in the selected manifest; hidden paths, artifacts, unrelated hosts and `manifests.txt` cannot be injected as leaves.
- **Public name lists:** `.agm-names` is a structural leaf with every public package name of the registry, one per line, sorted by bytes: every crate name (from the db-dump) for `cargo`, every project name of the `/simple/` root the selection read, normalized by PEP 503, for `pypi`. It is used only to filter what leaves the air gap (§10, §11.2), and is never served.
- **Structural leaves:** besides every `.agm-` leaf, a source declares which raw upstream files are structural (§2). They travel in `meta/` with the tree (§5.2), so a scanner that removes payload files leaves holes, never a snapshot that cannot be read.
  - `cargo`: every leaf under `index.crates.io` (`config.json` and the index files). The `.crate` files are payload, on whichever host `base_url` names;
  - `http`: none;
  - `apt`: every leaf under `dists/` (`InRelease`, `Release`, `Release.gpg`, the indexes and their `by-hash/` names); the `pool/` files are payload, also a `pool/` below `dists/`, where Docker keeps its `.deb` files (`docs/refs/apt.md` §6);
  - `rustup`: channel manifests and their channel-manifest `.sha256` and `.asc` sidecars, and `rustup/release-stable.toml`, are structural; component archives, `rustup-init[.exe]` binaries, their `rustup-init[.exe].sha256` sidecars, and the `sh.rustup.rs/` installer script are payload (`docs/refs/rustup.md` §5);
  - `github-release`: none (assets are payload);
  - `uv`: none (assets, builds and installers are payload; H8);
  - `pypi`: every leaf under `pypi.org` (the simple pages, the JSON API pages, `.agm-names`); the distribution files and their `.metadata` files under `files.pythonhosted.org` are payload (H6);
  - the other source types declare theirs with their phase.
- **Filtered paths:** a source declares the paths whose served content is derived offline. Only the overlay answers there; the raw upstream file is never served (§12).
  - `cargo`: everything under `index.crates.io` except `config.json`;
  - `pypi`: `pypi.org/simple/` and `pypi.org/pypi/`. The overlay (H7) holds each project's simple page cut to the files the site holds (a file is kept when its leaf, at its URL's path, is neither a hole nor missing; its `.metadata` file is listed only when that leaf is too; `versions` keeps the versions of the files kept), in HTML (PEP 503, with PEP 592, 629, 658 and 714 attributes) at `simple/<p>/.` and in PEP 691 JSON, API version 1.1, at `simple/<p>/.agm-json`; the root `simple/` listing the projects served, in both forms likewise; and the JSON API page `pypi/<p>/<v>/json` of each version served, its `urls` cut to the files kept and every other key as upstream wrote it. A project with no file kept is not in the overlay, so its page is a `404`. The pages are written from the parsed upstream page: what `agm` does not read (other hashes, serials, project status) is not served;
  - `rustup`, `uv` and `github-release`: none; manifests, assets and builds are served raw.
- **Entry names starting with `.agm-`** are metadata for `agm` and are never served by their name; a `pypi` overlay's `.agm-json` is a simple page's JSON form, served at its directory URL by `Accept` (§12).

### 3.4 Git snapshots

- A git repository (kind `git`) is a **group of one or more git repos** that update together, e.g. `git-rust`. Grouping keeps the number of repositories, and therefore of state lines, small.
- Its tree contains, for each git repo:
  - **`<host>/<path>.git/.agm-refs`:** a leaf with the ref list. The format is text: one line `<40- or 64-hex object id> <refname>\n` per ref, sorted by refname bytes, then `@HEAD <refname>\n` for the symbolic HEAD. Like every `.agm-` name, it is never served.
  - **`<host>/<path>.git/info/lfs/objects/<oid>`:** one leaf per LFS object mirrored. The oid *is* the leaf hash. It is a payload blob, so it may be a hole. When the repo's `.lfsconfig` names another LFS server (G11), the leaf is `<server>/objects/<oid>` instead, `<server>` being its URL without `https://` and without a final `/`: a host without a port, and path names of `[A-Za-z0-9._~+-]`. Repos that share a server share its leaves.
- Git objects arrive in git bundles, one per git repo and transition (§5.3), not as blobs.
- **Refs offline:** each bare repo holds the live root's refs as ordinary refs, and the refs of every kept root under `refs/agm/kept/<root id>/<refname>`. `git gc` therefore never prunes objects a kept root needs: a fallback root, a rollback target, or the prerequisites of a future bundle, even after an upstream force-push. Everything under `refs/agm/` (kept and incoming refs) is hidden from clients with `transfer.hideRefs = refs/agm`.
- The snapshot is complete when:
  - every leaf is present (the usual check), and
  - for every git repo, every object id in `.agm-refs` exists in the offline bare repo, with full connectivity: every object those tips reach is there (`git rev-list --objects`, from the tips that a previous check did not cover).

## 4. State (offline → online)

### 4.0 What the online side may remember

The online side is internet-exposed. A record of what each air-gapped site holds, what its scanners removed and what its users want is exactly what an attacker would look for there. **Even the combination of repositories a site follows identifies it.** So:

- **Kept: one history per repository, shared by all sites.** For each snapshot `#n` it holds the root id and creation time. For each **release and seed** transition exported, it holds the bases, the result, `keep`, its `tid` (§4.2.2) and its `files` list. Nothing links two repositories, and nothing names a site.
  - **Catch-up transitions are not kept** by default (`keep_catchups = false`): a catch-up's base reveals that some site was at that snapshot at that time. Keeping them lets paper repair lines name their files, at that cost. Without them, repairs of catch-up files go in `report.json`, by hash.
  - Retention: 180 days per repository, configurable. Snapshot roots and nodes are kept longer (DESIGN.md §3.5), since they are global knowledge.
- **Not kept:** state lines, repair lists, reports, wishlists, scan results, have lists, import results, and volume compositions (which repositories travelled together). Each is used for **one planning or export run**, then deleted.
- **Configuration:** the list of repositories, each with its source type, selection, budget and retention. No sites, no profiles.
- **Global knowledge:** upstream metadata, the fetch index, and the snapshot roots and nodes built online. These are kept, and used to validate anything a site sends.
- **Authoritative rustup selection (F3, online-only):** `selection/<repository>.json` is `rustup-selection/1`, with fields `agm`, `repository`, `upstream_point`, `leaves`, `online_inputs`. Leaves record actual fetched `url`, served `path`, `sha256` and `size`; online inputs record actual `url`, `sha256` and `size`. The point is exactly `rustup <64 lowercase hex>` over the canonical resolved records. Strict reads/writes are bounded to 64 MiB, 1–1,000,000 leaves and at most 16 online inputs (currently only the exact `manifests.txt` URL above). **This document never crosses the gap and is not a snapshot, root, volume or other gap-crossing format.** Sync saves the fetch index first as a revalidation cache, then atomically renames the complete selection last; planning uses only the selection and actual stored blobs. GC roots every leaf and online input of the selection planning would use, including the old selection left by a crash before replacement, while a newer rustup fetch index alone roots nothing. An unreadable selection stops GC before removal. Online verify repairs only from the selection's exact URL/hash/size, without newer index validators or index rewrites, and reports a size-only metadata mismatch without deleting intact content (DESIGN §9.2). Local I/O/store/state errors propagate rather than becoming view failures, from the shared fetch path too (R82).
- **The pypi selection (H4, H16, online-only):** `selection/<repository>.json` is `pypi-selection/1`, with fields `agm`, `repository`, `upstream_point`, `conflicts`, `cut`, `new_cut`, `projects` (`name`, `serial`), `versions`, `now_only`, `new_only` (the two plans of decision 40, DESIGN §3.5), `leaves` (`url`, `path`, `sha256`, `size`) and `online_inputs` (`url`, `sha256`, `size`: the root of the simple API, then, for a repository with popularity `roots`, `https://hugovk.dev/top-pypi-packages/top-pypi-packages.min.json`, H10; nothing else). A simple page's leaf records the URL it was asked at, `https://pypi.org/simple/<p>/?format=application/vnd.pypi.simple.v1+json`, and the path without the query; every other leaf's path is its URL's, on `pypi.org` or `files.pythonhosted.org`. The point is `pypi <64 lowercase hex>` over the leaves and the online inputs. `ages/<repository>.json` is `pypi-ages/1`, the ages of the live snapshot, written when `agm plan` records one. **Neither crosses the gap.** Sync saves the fetch index first and renames the complete selection last; GC roots every leaf and online input it names; an unreadable selection stops GC before removal.

### 4.1 Repository state offline

For each repository it subscribes to, a site holds:
- **`seq` and `root`:** the result of the last transition it applied (`0` and none before the first);
- **`K_r`:** the kept roots of that repository, the `keep` list of that transition;
- **the live root:** normally `root`, but it can differ after a held activation (§6.3) or an explicit rollback (§7.2);
- **the overlay:** for a source type with filtered paths (§3.3), the overlay tree of the live root, built for the missing set before the root goes live, and again when `M` changes (§7.1.1, §7.3). For `cargo` it holds each raw index file of the snapshot cut to the lines whose `.crate` file is present (matched by `cksum`), then to the versions whose normal and build dependencies, optional ones included, are met by a kept version, repeated until nothing changes. Kept lines are byte-identical and in upstream order; a crate with no line left has no file.

The **missing set** `M` holds the payload blobs reachable from the kept roots that never arrived intact (§6.1). It is offline knowledge only. For each applied transition that left blobs of `M`, the site also keeps its `tid`, its result `seq` and the index of each such blob in its `files` list, as long as the blob stays in `M`: what a repair line names (§4.2.2). The `files` list of a split transition is the online history's: its carries' files in volume order, then its own (§5.3).

**Store invariant:** the main store holds exactly the blobs reachable from `⋃ K_r` over subscribed repositories, minus `M`, plus the overlay trees of the live roots and the derived files below them. Blobs shared by several repositories are stored once.

### 4.2 State on paper (tier 0)

#### 4.2.1 State lines

One line per repository the site wants something for:

```
crates-top5000 41-QK
debian-bookworm 17-4M
git-rust 9-ZT
```

- **Format:** repository id, a space, `seq`, a dash, then a two-character **check**.
- **Check:** the first 10 bits of `H(repository id ‖ "\n" ‖ root id hex)`, in Crockford base32. It catches copying mistakes, and it binds the line to the exact root, not just the number.
- **Input:** a file of typed lines, `agm export --catch-up <file>`. Input is case-insensitive; Crockford look-alikes are accepted (`O`→`0`, `I`/`L`→`1`).
- **Only send what is needed:** `agm status` prints every subscribed repository. The operator copies only the lines of repositories that are behind or need a catch-up, and may use one sheet per repository so that no combination ever travels together.

#### 4.2.2 Repair lines (optional)

Holes are only reported when the offline side **asks for a repair**: alternatives for packages whose dependencies were removed, or a retry of a file the scanner removed by mistake.

```
crates-top5000 42 7KQ2M9XA A: 118, 4021-4023 /AQ
```

- **Format:** the repository, the `seq` of the transition's result, the transition id `tid`, a request letter, the **indices** of the files in that transition's signed `files` list (§5.3) with ranges, and a two-character check.
  - **`tid`:** the first 40 bits of `H(CJSON of the transition object in volume.json)`, as 8 Crockford base32 characters; for a split transition, of the whole transition with its carries' files joined (§4.1). Several transitions produce the same snapshot (a release, a seed, catch-ups), each with its own `files` list, so the result `seq` alone is ambiguous. `agm status --repairs retry` or `--repairs alternatives` prints one line per transition that left holes.
  - **`A`:** find alternatives for whatever depended on these files.
  - **`R`:** retry these files.
  - **Check:** the first 10 bits of `H(line without the check)`, in two Crockford characters. The line is normalised first: upper case, single spaces. The check covers everything before the ` /` separator, which is itself not hashed.
- **Scope:** only transitions still in the repository's history can be named: release and seed transitions, and catch-ups only with `keep_catchups` (§4.0). Otherwise, the repair goes in `report.json`, by hash.
- **Limit:** at most 50 lines and 500 indices in total. Beyond that, `agm status` asks for tier 1.

### 4.3 `report.json` (tier 1, optional)

It leaves the air gap only on outbound media, preferably write-once, as the only file (`modes.md` mode 2). There is no paper encoding: paper carries state and repair lines only (§4.2).

```json
{
  "agm": "report/1",
  "created": "2026-12-09T08:00:00Z",
  "agm_version": "0.1.0",
  "formats": { "volume": [1], "archive": ["zip", "tar"], "tree": [1], "snapshot": [1] },
  "repositories": {
    "crates-top5000": { "seq": 41, "root": "<hex>" }
  },
  "recovery": { "repository": "crates-top5000", "have": { "count": 1048576, "digest": "<hex>" }, "keep": ["<hex>"] },
  "imports": [
    { "bundle": "20261205T1010Z-3f2a9c1e", "volume": 1, "result": "applied", "errors": [] }
  ],
  "pending": [ { "bundle": "…", "volume": 3, "reason": "waiting-for-base" } ],
  "held": [ { "repository": "git-rust", "reason": "payload-missing" } ],
  "repair": {
    "alternatives": ["<blob hash>"],
    "retry": ["<blob hash>"]
  },
  "wishlist": [ { "url": "https://static.crates.io/crates/foo/1.2.3/download", "hits": 3 } ],
  "scan": {
    "cargo": [["serde", "1.0.210"]],
    "cargo-git": [["https://github.com/o/r", "<commit>"]],
    "pypi": [["numpy", "1.26.4"]],
    "rust-toolchain": ["1.83.0"],
    "python": ["3.12"]
  }
}
```

The fields come in the example's order (§1), and so do those of each entry: an import's `bundle`, `volume`, `result`, `errors`; a pending volume's `bundle`, `volume`, `reason`; a held repository's `repository`, `reason`; a wish's `url`, `hits`. `repositories` is a map, by repository id, of `seq`, `root`; `formats`, `repair` and `scan` are objects whose fields are as shown. `recovery` is present only in a report that asks recovery (§4.4), with its fields as shown.

| Field | Rules |
|---|---|
| `created` | offline clock. Informative only. |
| `formats` | the formats the offline `agm` can read. The export for this run MUST use only these. |
| `repositories` | the repositories this report is about. Include only those concerned: a report about one repository says nothing about the others. |
| `recovery` | optional: the one repository of `repositories` whose `have.sha256` travels beside the report (§4.4), that list's `count` and `digest`, and its kept roots, sorted and unique, 1 to 64. A report with a recovery asks no repair: the recovery carries every hole again. |
| `imports` | volumes processed since the previous report. `result` is `applied`, `pending` or `rejected`. `errors` holds codes from §6.5 only (at most 32 per volume); any other string is a parse error. |
| `pending` | verified volumes waiting in staging (§6.3). |
| `held` | repositories whose new root could not go live, so their previous root stays live (§6.3). |
| `repair` | holes the offline side wants handled, by blob hash, each in `M`. At most 10,000 hashes. |
| `wishlist` | at most 10,000 entries. `url` is `https://` on a **mirrored host** only, at most 2048 printable ASCII characters, with no query string or fragment. `hits` is an integer. |
| `scan` | entries collected by `agm status --scan` that passed the filters in §11.2. Names and versions must match each ecosystem's syntax: Cargo names are 1–64 characters of `[A-Za-z0-9_-]`, PyPI names 1–128 characters of `[A-Za-z0-9._-]`, and versions 1–64 printable ASCII characters without spaces; `cargo-git` entries are an `https` URL and a 40- or 64-character commit id. At most 50,000 entries in total. |

**Writing one** (`agm status --report FILE REPOSITORY... [--repairs retry|alternatives] [--scan DIR...]`): the offline side fills each field for the repositories named only:
- `repositories`: each one's `seq` and root (one without a snapshot is refused);
- `imports`: from the site's log of imported volumes, `<store>/logs/imports.log`, one line per volume whose manifest was read, `<bundle> <volume> <result> <codes> <repositories>` (codes and repositories comma-separated, `-` for none); a volume is `rejected` when it failed, `pending` when it applied nothing and waits for its base, otherwise `applied`. Writing the report removes the lines it holds, those naming one of its repositories, so the next report holds only later imports;
- `pending`: the staged volumes with a transition of one of them, `waiting-for-base`; `held`: those whose live root is not their latest, `repository-held`;
- `repair`: their holes, in the list `--repairs` names; without it, none, and a note says how many were left out;
- `wishlist`: the lines of `<store>/logs/wishlist.log` on a host they serve that §11.2's filters still admit, counted, most hits first, then by URL;
- `scan`: that of `--scan` (§11.2), or empty;
- `recovery`: with `--have FILE` and one repository (§4.4), which writes its have list to `FILE`; refused with `--repairs`.

### 4.4 Have list (tier 2, recovery, per repository)

`agm status --report report.json --have have.sha256 <repository>` writes `have.sha256` for **one repository**: the blobs in the main store reachable from that repository's kept roots (roots, tree nodes and leaves), minus `M`; a leaf the store lacks that `M` does not name is left out too. The overlay is not in it. A store whose kept root or node cannot be read has no have list: run `agm verify` first.

```
"AGMH"  u8 version=1  [3] reserved=0
u64 count
count × [32] hash        sorted ascending, unique
[32] H(all preceding bytes)
```

`report.json` then carries, in `recovery`, for that repository only (§4.3):
- `"have": { "count": …, "digest": "<hex H(have.sha256)>" }`;
- `"keep": [ <root ids> ]`, its actual kept roots.

Both files go online together; `agm export --catch-up report.json have.sha256` (or `agm answer`) tells them apart by their first bytes.

Recovery is needed when the online side doesn't recognise the repository state: it is older than the history, or the offline store was changed by hand.

### 4.5 Online handling

**State lines (tier 0), per line:**
1. The repository must exist in the configuration.
2. Look up snapshot `#seq` in the repository's history, and verify the check against its root id.
   - **Found and valid:** plan a **catch-up transition** from `#seq` to the latest snapshot. Everything reachable from root `#seq` is treated as present (§5.1).
   - **Check fails:** a copying error. Re-check the paper.
   - **`seq` older than the history:** ask for tier 2 for this repository, or, if the operator prefers, send a full transition from `0`. Blobs the site already has are then sent again, but nothing about the site is revealed.

**Repair lines:** each must name a transition still in the history, by repository, result `seq` and `tid`, with indices inside its `files` list, and a valid check; it travels with its repository's state line, which says where the site is (`seq` at least the line's). The named files become this run's **repair input**, within the run's cap (`[feedback] max_repair`, 500 files by default).

**report.json (tier 1):**
- It MUST pass strict parsing and limits.
- Each entry of `repositories` is handled like a state line, with the full root id.
- Each `repair` hash MUST be reachable from the kept roots of the repository state it belongs to: the `keep` of the transition the history records as producing that snapshot, and its root. A retried hash travels as the file of that repository at its smallest path, as a repair line's would.
- Its `formats` MUST include what the export writes (format 1 volumes, trees and snapshots, ZIP archives); otherwise it is refused, and the site's `agm` is updated first.
- It is read up to 64 MiB, the size of a report at its limits.
- Its wishlist and scan go into this one planning run.

**Recovery (tier 2).** The online side MUST reject the have list if any of these holds:
1. `have.sha256` is malformed, unsorted, or doesn't match `have`;
2. it contains a hash that this repository's global knowledge doesn't account for: not a leaf named by upstream metadata for this repository, not in the fetch index, not a snapshot node or root built for it. An unknown hash means corruption or an exfiltration attempt. `agm` accounts for a hash by the trees of the repository's roots, in its history and among its retired snapshots (kept for `metadata_retention`, DESIGN §3.5): they name every root, node and leaf a site of the repository can hold. A site whose roots were forgotten too needs a seed;
3. a root in `keep` is not a root of this repository, or is not in `have.sha256`.

If it passes, the planner builds a transition from that actual state: blobs the site lacks are shipped, and `keep` makes the offline GC remove extra blobs. It has a `null` base, which any state matches (§6.3), the latest snapshot as its result, and that root alone in `keep`; its files are the payload leaves the latest root reaches that the list lacks, a hole included (`M` is not in the list), and a git repository's bundles whole. Nothing of the list is kept.

**Repairs:** both apply to this one run only.
- **Alternatives:** the answer's sync treats the named blobs as unavailable (decision 68). It leaves out every version one of whose files is named, as if upstream had not published it: a cargo index line whose `cksum` is named, a PyPI version with a named file among its files. The selection then picks other versions so that whatever depended on them is satisfied again, notes each version left out, and reports a pin or root that can no longer be satisfied as dropped. Only cargo and PyPI repositories take alternatives, as their selection closes over dependencies; for any other kind the line or report is refused, with a retry as the way out. The named files count toward `[feedback] max_repair` with the retries. The snapshot it plans is shared: the next run without the request may select those versions again. `agm export --catch-up` refuses alternatives: they need that sync first, which `agm answer` runs (decision 66).
- **Offline, meanwhile:** a site does not wait for the answer. Its holes are served as §7.1.1 says, and a cargo client resolves around them by itself.
- **Retry:** the named blobs are shipped again: in the repository's catch-up, or, for a site already at the latest snapshot, in a carry transition at it (§5.3), which only a site at that snapshot takes.

**Afterwards:** every planning input (state lines, repair lines, report, have list) is deleted. Only the exported transitions enter their repositories' histories.

**No repair, no resend:** a blob removed in transit stays reachable from the kept roots, so later transitions assume it is present and never send it again. The scanner isn't asked to remove the same file repeatedly, and the online side never needs to know which files were removed.

**Why the return path stays narrow:**
- A state line can only name a snapshot that exists in a public, shared history, so it carries a few bits at most.
- In recovery, unknown hashes are rejected.

**Repairs are a covert channel.** Choosing which `k` of `n` delivered files to name encodes up to `log2(C(n, k))` bits, about 17 bits per file when 100k files were sent. Mitigations:
- repairs are optional and occasional;
- the paper limit (§4.2.2);
- a per-run cap set online;
- the online side flags unusual requests: many files, or file types that scanners don't normally flag;
- operator review of every repair request offline before it leaves, and online before it is used.

## 5. Bundles and volumes (online → offline)

### 5.1 Identity and transitions

- **Bundle id:** `<YYYYMMDDTHHMMZ>-<8 hex>`: the run's reference time (§1), then the first 32 bits of H over the CJSON array of `[repository, bases, result]` of every transition in the bundle, sorted. It is deterministic, and unique in practice. A bundle has `m ≥ 1` volumes, numbered `1..m`.
- **A volume carries transitions.** A transition moves one repository to snapshot `#b` (its `result`) from any of its allowed `bases` (each `#a < b`, or `0`). Any site whose state for that repository is `#a` can apply it. There is no site in it.
- **A transition may allow several bases:** `bases` lists the snapshots it can be applied to (or `null` for "from nothing"). It carries every blob that **at least one** allowed base lacks:

  ```
  carried = reachable(keep) − ⋂ over allowed bases x of reachable(root_x)
  ```

  Only what the base root itself reaches is assumed present. A site at `#x` may also keep other roots, but which ones depends on how it got there (a release, a seed, a catch-up), so they are never counted. This sends a few blobs twice at worst, and never leaves one out. Holes are not an exception: a site at `#x` is assumed to hold its holes too, so they are never resent (§4.5).
- **Three kinds of export:**
  - **channel release** (§5.6): feedback-free, the same disks for every subscriber;
  - **seed:** a full transition (`bases = [null]`) for every repository, for new sites and sites that fell too far behind;
  - **catch-up:** built from state lines (§4.5), from a site's `#a` straight to the latest snapshot. An **answer** is one site's catch-ups, with the sync and plan its requests need, made by `agm answer` in one run (DESIGN decision 66).
- **One volume, many repositories:** a volume may carry transitions of many repositories, and several consecutive transitions of the same repository. A blob needed by several transitions is written once.

### 5.2 Volume layout

A volume is one directory at the top level of the transfer medium. One medium may hold several volumes.

```
agm-<bundle-id>-v<k>/
  volume.json
  volume.json.sig          OpenPGP v6 detached signature over volume.json (§9)
  meta/<nnnn>.zip          transport archives of structural blobs (§2). REQUIRED content.
  payload/<nnnn>.zip       transport archives of payload files (§5.5). MAY be altered in transit.
  bootstrap/               optional (§9.4)
  README.txt               human instructions; not trusted, not parsed
```

**Payload files:**
- Every payload blob and every git bundle has a **logical path** inside the volume:
  - payload blob: `files/<hh>/<h12>-<name>`;
  - git bundle: `git/<hh>/<h12>-<repo>.bundle`, where `<repo>` is the git repo's last path segment.
- By default these files travel inside **transport archives** (§5.5), except payload files of `loose_above` bytes or more (default: the archive size, 1 GiB), which are written beside them as plain files at their logical paths, so a scanner sees each whole under its own name. With `layout = "tree"` every file is written directly as a plain file at its logical path.
- Either way, the importer finds each file **by its logical path**, wherever it ends up (§6.1).

**Why one entry per blob, with the original name:**
- A scanner, or an operator acting on its findings, can remove exactly the files it objects to.
- A file-type policy can classify each file.
- Scanners and type policies rarely object to the small structural set. It travels in its own archives, so that a lost payload archive never takes structural data with it.

**Structural blobs:**
- Their logical path is `meta/<hh>/<h12>-<name>`, with the same readable naming as payload (below):
  - raw upstream index files keep their served name, e.g. `…-InRelease.txt`, `…-Packages.gz`, `…-serde.json` (a crates.io index file);
  - tree nodes are `…-tree.bin`, snapshot roots `…-snapshot.json`, git ref lists `…-refs.txt`.
- They are **not listed** in `volume.json`. Each is authenticated by being reachable from a signed root in `keep`, through hashes, so its archive needs no byte-exact identity either.

**One readable name per file.** Scanners and file-type policies look at names, so every file, payload or structural, has exactly one name that is readable and has a familiar extension. Logical paths are `files/<hh>/<h12>-<name>` (payload) or `meta/<hh>/<h12>-<name>` (structural), where:
- `<hh>` is the first 2 hex digits of the blob hash, and `<h12>` the next 12. They keep names unique and let the importer match files; the full hash is always checked on content;
- `<name>` is the last segment of the blob's first served path, or the name the source type gives a file served under a fixed last segment (`cargo`: `crates/<n>/<v>/download` is named `<n>-<v>.crate`), sanitised:
  - characters outside `[A-Za-z0-9._+-]` become `_`;
  - trailing dots and spaces are removed (NTFS);
  - Windows reserved names (`CON`, `NUL`, `COM1`, …) get a leading `_`;
  - **if it has no extension, one is added:** the source type's (`.json` for crates.io index files and PyPI's pages, which a snapshot carries in JSON, simple pages included); otherwise `.txt` for valid UTF-8 text, else `.bin`;
  - the whole file name `<h12>-<name>` is cut to **64 characters**, keeping the extension (the ISO 9660 Joliet limit).

For the rustup installer script only, `<name>` is the fixed readable name **`rustup-init.sh`**, so its payload logical path ends in `-rustup-init.sh`. This is an **export-only** scanner/transport name: the snapshot still serves the script at `https://sh.rustup.rs/`, stored as the host directory's `.` entry. The export walk may present that root-relative path with a leading `/` and as either `sh.rustup.rs/` or `sh.rustup.rs/.`; both normalize to the same readable name without changing the served URL (F3 review correction).

Every path in a volume, including an extraction directory prefix of up to 40 characters, stays under **200 characters** and **8 directory levels** (§5.8).

### 5.3 `volume.json`

```json
{
  "agm": "volume/1",
  "bundle": "20261208T1947Z-3f2a9c1e",
  "volume": 1,
  "volumes": 3,
  "created": "2026-12-08T19:47:50Z",
  "meta": [ { "file": "meta/0001.zip", "blobs": 4211, "bytes": 31457280, "max_blob": 52428800 } ],
  "archives": [ "payload/0001.zip", "payload/0002.zip" ],
  "trust": [],
  "totals": { "blobs": 51234, "bytes": 987654321 },
  "transitions": [
    {
      "repository": "crates-top5000",
      "bases": [ { "seq": 38, "root": "<hex>" }, { "seq": 41, "root": "<hex>" } ],
      "result": { "seq": 42, "root": "<hex>" },
      "keep": ["<root of #42>", "<root of #41>"],
      "needs": [],
      "files": [
        { "kind": "blob", "path": "files/3f/2a9c1e0b7d44-serde-1.0.210.crate", "sha256": "<hex>", "size": 78000 }
      ]
    },
    {
      "repository": "git-rust",
      "bases": [ null ],
      "result": { "seq": 9, "root": "<hex>" },
      "keep": ["<root of #9>"],
      "needs": [],
      "files": [
        {
          "kind": "git",
          "path": "git/7c/41d09a2b3e5f-tokio.bundle",
          "sha256": "<hex>",
          "size": 123456,
          "repo": "github.com/tokio-rs/tokio",
          "prerequisites": [],
          "tips": ["<commit id>"]
        }
      ]
    }
  ]
}
```

The fields come in the example's order (§1): `transitions` last, and in each transition `files` last. In order:
- the document: `agm`, `bundle`, `volume`, `volumes`, `created`, `meta`, `archives`, `trust`, `totals`, `transitions`;
- a transition: `repository`, `bases`, `result`, `keep`, `needs`, `files`;
- a base or a result: `seq`, `root`; an entry of `needs`: `bundle`, `volume`;
- a file: `kind`, `path`, `sha256`, `size`, then for `git` `repo`, `prerequisites`, `tips`;
- an entry of `meta`: `file`, `blobs`, `bytes`, `max_blob`; `totals`: `blobs`, `bytes`;
- a statement of `trust`: as §9.3.

| Field | Rules |
|---|---|
| `transitions[].bases` | the snapshots this transition applies to, sorted by `seq`. `null` means a site starting from nothing (`0`); it may only appear alone. |
| `transitions[].result` | the snapshot it produces. Its root MUST have `repository` and `seq` equal to these fields. |
| `transitions[].keep` | the **complete** kept roots of this repository after the transition, including `result`. Online retention decides it, and roots leaving it are GC'd offline (§7.4). |
| `transitions[].needs` | carry transitions this one depends on (below) |
| `transitions[].files` | this transition's payload files and git bundles, each with its logical `path`. **The array position is the file's index**, which repair lines use with the transition's `tid` (§4.2.2). A file shared by several transitions is listed in each, and stored once in the archives. |
| `meta` | the structural archives, for information and for limits: `bytes` is the total uncompressed size, and `max_blob` the largest structural blob. The importer uses both as read limits (§5.5). With `layout = "tree"` there are no archives, and one entry whose `file` is the directory `meta` carries the same figures for the plain structural files. |
| `archives` | the transport archives as written. For information only: the importer never requires an archive to be present or unchanged (§5.5). |
| `trust` | key-transition statements (§9.3), usually empty |
| `totals` | figures for this volume |

**Blobs a transition must carry:**
- every blob reachable from `keep` that isn't reachable from the root of **every** allowed base (§5.1);
- for git repositories, one git bundle per git repo in which some ref of a `keep` root names an object that some allowed base lacks, and none for the other repos: a ref that only moves to a commit every base has, or goes away, needs no object.
  - **Present in a base:** a commit that the base's refs reach; any other object (an annotated tag, a tree, a blob) that they name.
  - **`tips`:** the ids the refs of the `keep` roots name that are not present in every base, sorted.
  - **`prerequisites`:** the commits the bases' refs name or their tags point at that are present in **every** base, sorted: the tips of the oldest base, when history only grows. Requiring a ref of every base to *name* the commit would not do: a branch that moved between two bases would send its whole history again.
  - **Format:** a git bundle of version 2, or 3 with `object-format=sha256` for a SHA-256 repo. Each tip `<id>` is named `refs/agm/tips/<id>`, since one refname may have several ids in the `keep` roots; the refs come from `.agm-refs` (§3.4).

Blobs named as **alternatives** in this run's repair input (§4.5) are left out. They join `M` directly offline.

**Fallback root:** whenever a transition changes the live root, `keep` MUST still contain the newest allowed base root. A site at an older base keeps its own root as a fallback for this one transition, and the next transition's `keep` drops it. If the new root can't go live (a structural blob was lost), the repository stays on its previous root (§6.3); a lost git bundle stops the whole transition. For `bases = [null]` there is no fallback.

**Carry transitions:** a snapshot bigger than one disk is split.
- A **carry transition** has a single base equal to its `result` (so it changes nothing), and only `files` and structural blobs.
- Its blobs wait in staging until the transition that needs them is applied.
- That transition lists it in `needs`: `[{"bundle": …, "volume": k}]`.
- A carry whose repository is already at its `result` (the same `seq` and root) when its volume is imported is a late copy: its files fill holes on their own, and it records no holes of its own (§4.1, §6.3).

**Placement:**
- The exporter SHOULD fill volumes in planner priority order: wishlist, then pins, then updates, then new roots.
- It SHOULD keep each transition, with what it needs, inside one volume where possible. A lost volume then blocks only the transitions it carried.

### 5.4 Entry compression

Compression is decided **per entry**, so that already-compressed blobs cost no CPU:

1. **Already compressed → stored.** Detected by magic bytes, not by name:
   - gzip `1F 8B`, xz `FD 37 7A 58 5A 00`, zstd `28 B5 2F FD`, bzip2 `42 5A 68`;
   - ZIP `50 4B 03 04` (wheels, jars, nupkg), 7z, ar `!<arch>` (`.deb`), RPM;
   - PNG, JPEG, GIF, WebP, WOFF2, MP4/MKV.
2. **Small (under 512 bytes) → stored.**
3. **Otherwise, sample:** compress the first 64 KiB with deflate at **level 1**.
   - If the sample doesn't shrink below 90 %, the entry is stored.
   - Otherwise the whole entry is deflated at level 1.
   - If the result is still not smaller than the input, the entry is stored instead. The exporter streams entries and never holds one whole, so for an entry larger than the sample it deflates the entry once just to measure it, then reads it again to write it. This costs CPU, not memory.

Notes:
- **Speed:** level 1 is chosen for throughput. Export is normally limited by the transfer disk, not the CPU, and most bytes take path 1 at no CPU cost at all.
- **Typical results:** raw indexes (`Packages`, crates.io index files, PyPI JSON), `.agm-refs`, source files and other text usually compress 3–10×. Tree nodes compress less, since they are mostly hashes.
- **Format:** deflate is the only compression method used, because every ZIP reader, Windows tool and antivirus engine supports it. zstd in ZIP (method 93) is not used in v1.
- **tar** has no per-entry compression, so with `archive = "tar"` all entries are stored. ZIP is therefore the default.

### 5.5 Transport archives

Archives are **only a transport layer**. The signed `files` list (with logical paths and hashes) is the authority; an archive's own bytes are never authenticated.

**What the exporter writes:**
- **ZIP** by default (`archive = "zip"`), or POSIX **tar** (`archive = "tar"`, pax format).
- Entries are compressed per entry as in §5.4: stored or deflate.
- ZIP64 is used when needed: more than 65,535 entries, or entries or archives over 4 GiB.
- Each entry's name is its logical path.
- About 1 GiB per archive. Files of one source are kept together where possible.
- A payload file of `loose_above` bytes or more is not archived: it is a plain file at its logical path beside the archives (§5.2), written to `*.tmp` and renamed like an archive. `archives` does not list it; `files` does, as always. A file of 4 GiB or more cannot go on ISO 9660 media: there it is cut into parts (§5.8).
- Archives are written to `*.tmp` and renamed when complete. A re-run of `agm export` skips archives that already exist and pass a check against the entries they should hold, so exports can resume.

**What may legitimately happen in transit**, all of which the importer accepts:
1. the archive passes untouched;
2. the scanner, or an operator, deletes offending entries **inside** the archive and keeps the rest (ZIP entry removal);
3. the archive is **extracted** to a directory, offending files are deleted, and either the directory travels on, or it is **repacked** into a new ZIP or tar, possibly compressed (deflate, gzip), possibly under another name;
4. the whole archive is removed or quarantined. Its whole index range becomes holes.

**Security rules for reading archives offline:**
- Archive parsing is attack surface, so the importer never extracts by entry name.
  - It reads each entry as a stream.
  - It matches the entry to a `files` element, or to a structural blob, by logical path (§6.1).
  - It writes the bytes to staging under their hash, and only if the hash matches.
- It reads at most the listed `size + 1` bytes of a payload entry, or `max_blob + 1` bytes of a structural entry, then stops. Decompression bombs and oversized entries are therefore cut off: they become `payload-modified`, or are discarded.
- Entries that are not listed are ignored and logged. So are symlinks, hardlinks, device files and absolute or `..` paths.
- **A tar's extension entries** (GNU long names and long links, PAX headers) are read only up to 64 KiB each: a larger one fails the archive before any of it is read (R93). A PAX `path` or a GNU long name is the next entry's path, so a volume repacked by GNU tar or in pax format keeps paths over 100 bytes (R92); a PAX `size` is refused, as no entry is 8 GiB or more.
- Accepted compression: stored, deflate (ZIP), gzip (whole tar). Anything else, and encrypted entries, are ignored and logged; their files become holes.
- The archive kind is recognised by **content** first (ZIP `PK\x03\x04` or `PK\x05\x06`, gzip `1F 8B`, `ustar` at offset 257) and only then by file name, since a repacked archive may travel under any name. A plain directory is read as a tree (`layout = "tree"`).
- Implementation: the `zip` crate with only pure-Rust deflate (about 20 crates in total), and the `tar` crate (about 5), plus `flate2`, which is already a dependency.

### 5.6 Channels (feedback-free)

A **channel** is a configured update stream: a cadence, an overlap and a seed interval.

```toml
[channel.weekly]
cadence = "weekly"      # a release every Monday
overlap = 4             # a release applies to sites at any of the previous 4 weekly releases
seed    = "quarterly"   # a full seed every quarter

[channel.monthly]
cadence = "monthly"     # the weekly release at the month boundary
overlap = 3
seed    = "yearly"
```

- **Releases:** at each tick, the online side takes the latest snapshot of **every** configured repository. That set is the channel's **release** `R_n`.
  - Releases are global, the same for every subscriber, so they reveal nothing about sites.
  - Channels share snapshots. A monthly release is the weekly release at the month boundary, so a subscriber can move between channels at that point.
- **Release volumes:** for each repository whose snapshot changed, one transition to its snapshot in `R_n`, with `bases` = its snapshots in `R_{n-1} … R_{n-overlap}`.
  - A subscriber who missed up to `overlap - 1` releases still applies the newest one directly.
  - The cost is a larger disk: the blobs carried grow with the overlap window (§5.1).
- **Seed volumes:** at each seed tick, a full transition (`bases = [null]`) for every repository. It's for new sites, and for sites that missed more than the overlap. With seeds, no site ever needs to send anything back.
- **Subscribers:**
  - they receive every volume of their channel, which covers all repositories, and import only the repositories they subscribe to (§6.3);
  - nothing goes back;
  - wishlists and repairs need the feedback mode (§4), which a channel subscriber may still use occasionally.
- **Retention:** each release transition's `keep` holds the result and the newest base, as for any transition. A subscriber's store therefore stays at two snapshots per repository.
- **Online memory:** the channels' release lists: the snapshot per repository of each release, within the history window. This is global information, not site state.

### 5.7 Unidirectional transfer (data diode)

Volumes can travel over a **hardware data diode**: a one-way network link with no acknowledgement. Volumes are plain directories of files, so any diode file-transfer tool can carry them. This profile adds the rules for a link that can lose files and never answers.

**Sender** (the diode tool, following these rules; an `agm send --diode` that applies them is built only on request, DESIGN decision 26):
- **File size:** archives are cut at `archive_size` (default 1 GiB; set it lower if the diode tool needs smaller files).
- **Names:** every file keeps its path relative to the medium, `agm-<bundle>-v<k>/…`, so files of different volumes never collide.
- **Order:** for each volume, send `volume.json` and `volume.json.sig` first, then the `meta/` archives, then the `payload/` archives in planner priority order.
- **Repetition (carousel):** there is no retransmission on request. Each volume is sent `repeat` times (2 recommended), and the passes are spread over the channel's cadence. The link's bandwidth must therefore cover `repeat × release size` per cadence period.
- **Forward error correction** is left to the diode tool, if it has one.

**Receiver (`agm import --watch <landing dir>`):**
- **Any order:** files may arrive in any order and more than once. Every file is checked by hash, so a duplicate is harmless and a damaged copy is ignored.
- **Settling:** a volume is **settled** when its `volume.json` and signatures verify and either every listed file has arrived intact, or the `settle` timeout has expired. The offline side does not know the channel's cadence, so `--settle` defaults to one day; set it to the cadence period. Transitions are applied only once a volume settles, so a file still coming on the next pass isn't counted as a hole too early.
- **Late arrivals:** a payload file arriving **after** settling is still accepted. If it fills a hole, the blob is stored and removed from `M`, and the overlay indexes are refreshed. A structural blob arriving late completes a transition left `structural-missing`.
- **Losses:** a file missing after settling is a hole (`payload-missing`). A missing `meta` archive leaves its transitions waiting. A later pass, the next release within the overlap, or a seed repairs either. No feedback is needed.
- **Scanning** can sit on the receiving side, between the landing directory and import, exactly as with removable media.
- **Running it:** `agm import --watch <dir>` passes over the landing directory every `--interval` (default one minute); `--once` runs one pass and exits, for a timer. A volume is imported once every archive its manifest lists is present and the directory did not change between two passes, or once `--settle` has passed since it was first seen. A volume that changes after its import (late files) is imported again, which fills holes. A refused volume is not tried again until its directory changes. What the watcher has seen is kept in `<store>/watch.json`.

### 5.8 Transfer media

Volumes are written for **exFAT**, **NTFS** and **ISO 9660 images** (optical media or image files). FAT32 is not supported.

| Constraint | Source | Rule in volumes |
|---|---|---|
| file size | ISO 9660: 4 GiB per extent; multi-extent files are poorly supported | every file under 4 GiB. Archives default to 1 GiB. |
| file name length | Joliet: 64 characters | file names of at most 64 characters (§5.2) |
| path length | Joliet: about 240 bytes; Windows tools: 260 characters | paths under 200 characters, including an extraction prefix |
| directory depth | ISO 9660: 8 levels | at most 8 levels from the medium root, including archive entries once extracted |
| characters | NTFS/exFAT forbidden characters and reserved names; case-insensitive file systems | ASCII `[A-Za-z0-9._+-]`, no trailing dot or space, reserved names prefixed. Hashes in names are lowercase, and names are unique ignoring case. |
| links and permissions | not available on all media | never used. Import never relies on symlinks, hardlinks, executable bits or timestamps. |

**Destination:** `agm export --to <path>` writes either straight to a mounted transfer medium or to a local directory. Both are supported:
- **straight to the medium:** no extra disk space or copy step. Archives are written as `*.tmp` and renamed when complete (§5.5), so an interrupted export resumes, and a medium never holds a half-written archive under its final name. After writing, `agm export` re-reads and checks the medium unless `--no-verify` is given;
- **to a directory:** for several copies of the same volume, for ISO images, or for a diode. `agm copy <volume dir> <medium>` copies a volume and checks it.

**Media profiles:** `agm export --media <profile>` sets the volume size:
- `exfat` and `ntfs`: up to the free space at `--to`, minus 1% and at least 64 MiB. The export must then fit in one volume; for more, export to a directory with `--volume-size` and copy each volume to its own medium;
- `iso:<capacity>`: `cd` (737,280,000 bytes), `dvd` (4,700,372,992), `dvd-dl` (8,543,666,176), `bd25`, `bd50`, `bd100`, or an explicit size such as `iso:650MB`, minus 2% for the image's directories.
- `--volume-size` still applies when smaller.

**Checks before writing:** with `--media`, a volume is refused, before anything is written, when two of its paths differ only in case, when a part name would break the path rules, or on ISO when an archive could reach 4 GiB (`archive_size` plus `loose_above` must stay under 4 GiB less 64 MiB). On ISO every written file is also checked to be under 4 GiB before `volume.json` is written. The path rules themselves (length, depth, characters, reserved names) hold for every volume, with or without `--media`.

**Parts (ISO only):** a payload file of 4 GiB or more is a plain file beside the archives (§5.5) cut into parts of 2 GiB: `<logical path>.part001`, `.part002`, … (at least three digits, from 1), each 2 GiB but the last. Nothing about parts is signed: the importer joins parts 1, 2, … that it finds anywhere below the volume, matched by logical path like any file (§6.1), and checks the joined bytes against the listed `size` and `sha256`. A missing or damaged part makes the file a hole. Parts are opaque to a scanner, so the receiving side can join them first: `agm join <volume dir>` writes each file whole at its logical path, after checking it, and removes its parts. exFAT and NTFS hold files of any size, so nothing is cut there. A file bigger than a whole volume is still refused (§5.3).

**ISO images:**
- `agm export --media iso` writes one directory per volume, laid out to fit the image.
- `agm iso <volume dir> [-o <image>] [--bootstrap <dir>]` produces the image (ISO 9660 level 3 + Joliet + Rock Ridge, volume label `AGM_<bundle>_V<k>`, the volume directory at the image's root, and with `--bootstrap` the bootstrap directory of §9.4 beside it as `bootstrap/`) through `xorriso` when it is installed; the image goes beside the volume directory as `<volume dir>.iso` by default. It refuses a volume with a file of 4 GiB or more. `agm` itself does not write ISO images in v1, to keep dependencies down.
- Any other ISO tool works too, because the content already satisfies the constraints above.

## 6. Import

`agm import <path>...` processes each volume directory given, and every volume directory directly inside a `<path>` that is not one itself, in name order. Volumes may arrive in any order. `agm sign` reads its paths the same way.

### 6.1 Volume checks

All of these MUST pass, otherwise the volume is rejected:

1. `volume.json` is no larger than the site's limit (4 GiB by default; `agm import --max-manifest`), and is refused unread past it; it passes strict parsing, and its versions are supported. A larger one is a `parse-error`;
2. the signatures in `volume.json.sig` over the exact bytes of `volume.json` satisfy the trust policy (§9.2): enough distinct trusted signers, with every required algorithm;

   The importer reads `volume.json` off the medium once: it copies it into staging under the limit, then checks the digest an operator typed (`--expect-digest`), the trust statements, the signatures and the parse over that copy, and stages it. A medium that changes after the copy changes nothing. Neither the copy's text nor a tree of it is held: each check reads it as a stream;
3. in each transition, `result.root` is in `keep`, and the `seq` values are consistent: `result.seq` is greater than the `seq` of every allowed base, or equal to it for a carry transition (single base);
4. (none for structural data) Structural blobs are collected from whatever `meta` archives or extracted files arrive. Each is stored only if its content hash equals the hash in its logical path. Whether all needed ones arrived is checked when the volume is applied (§6.3, step 4).

**Finding payload and structural files.** The importer collects candidates from everything under the volume directory:
- every ZIP or tar archive (recognised by content, whatever its name), as streams of entries;
- every plain file.

A candidate matches a `files` element of any transition when the candidate's path **ends with** the element's logical path (`files/<hh>/<h12>-<name>` or `git/<hh>/<h12>-<repo>.bundle`), or when its `files/<hh>/<h12>` prefix names that element's hash. A candidate under `meta/<hh>/<h12>-…` is a structural blob if the SHA-256 of its content starts with `<hh><h12>`. Whether it is needed is decided by reachability from the signed roots. That covers extraction into any subdirectory and repacking under a different root. Every match is then confirmed by size and SHA-256.

**Payload files never cause rejection:**
- Each element of `files` with no matching candidate is a hole: `payload-missing`.
- Each element whose only candidates have the wrong size or hash (for example a file "cleaned" by a scanner) is a hole: `payload-modified`.
- A hole is recorded, and altered bytes are never stored.
- If the same file is present several times (the archive *and* an extracted copy), any intact copy is enough.

### 6.2 Staging

- A verified volume is copied into **staging**: its `volume.json`, its blobs, after each entry's hash is checked, its git bundles, and its list of holes. The staged `volume.json` is what later runs apply its transitions from, and what tells a transition that the carries it `needs` arrived. It is forgotten once none of its transitions can apply. With `--watch`, staging continues as files arrive, and transitions apply once the volume settles (§5.7).
- **Filling holes later:** a payload file of an already applied volume that turns up later, intact (a second copy, a later diode pass), is stored and removed from `M`.
- Importing a volume that is already staged or applied is a no-op.

### 6.3 Applying transitions

**Subscriptions:** a site applies transitions only for the repositories it subscribes to (`agm subscribe <repository>`). Other transitions are ignored and their staged blobs dropped. Subscribing starts at `0`, so the next transition with `bases = [null]` (a seed) applies.

**One view of a suite** (decision 38, B20): a site never holds two repositories whose roots overlap (§3.1). Before a transition applies, its result root is compared with the root and the live root of every other repository the site has a state for:
- when its own repository has a state (subscribed), an overlap stops it with `view-overlap`, naming both: the operator unsubscribes one;
- when it has none, a seed that would start it is ignored, with a note: a channel seed carries every view, and the site keeps the one it already serves;
- transitions of repositories with a state are tried first, so subscribing to a view before the first import chooses it over another view of the same suite in the same seed.

Only the site can check this. The online side plans and exports every view, including views that would overlap on a site, since it does not know which repositories a site holds (§4.0). `agm subscribe` cannot check it either: a view's suites are in its root, which the site has not seen before the view's first transition.

After staging, the importer repeatedly looks for a staged transition `T` of a subscribed repository with:
- one of `T.bases` equal to the repository's current state: the same `seq` and root; a `null` base (a full transition, such as a seed) matches any state, since it carries everything its result needs, so it starts a new site and catches up one that fell behind (§5.6), and
- all of `T.needs` staged.

If several match (from different channels, a seed, or a catch-up), it takes the one with the **highest `result.seq`**; if that one can't complete (step 4), it stays staged and the next candidate is tried. It then **applies** `T`:

1. **Git:** bring the objects of each bundle that arrived into `git/<host>/<path>.git`. Its header MUST be the one its `prerequisites` and `tips` imply (§5.3); the pack after it goes to git, and no ref of the bundle is used. Then every object that the refs of `T.keep` reach MUST be there (§3.4).
   - If one is not and a bundle of that repo was lost or damaged, `T` does not apply: the repository keeps its state and its live root, `T` stays staged, and the import reports it with `payload-missing`. An intact copy of the volume completes it, and so does any later transition that allows the site's state as a base. A lost bundle therefore never leaves a state whose objects are not there, which the next bundle would need. It is not added to `M`.
   - Prerequisites are commits present in every allowed base, so they are present by the invariant. If they are missing anyway, the store is corrupt: stop with `missing-prerequisites` and tell the operator to run `agm verify`.
2. **Blobs:** move every blob reachable from `T.keep` from staging into the main store.
3. **Missing set:** add `T`'s holes to `M`, and remove anything just delivered.
4. **Usability:** check the `result` root (§7.1).
   - If a structural blob is missing (a `meta` archive was lost or damaged), stop with `structural-missing`, leave `T` staged, and report it. Re-importing the same volume from an intact copy, or a resend, completes it.
5. **Activation:** if the `result` root is usable, make it live (§7.3).
6. **State:** set the repository's state to `T.result`, and `K_r := T.keep`, plus the site's previous root if `keep` doesn't contain it (the fallback for a site at an older base, §5.3). That extra root is dropped at the next transition.
7. Repeat from the top until no staged transition applies.
8. **GC,** once at the end of the run, not per transition: remove main-store blobs no longer reachable from any subscribed repository's kept roots, drop from `M` what they no longer reach, and drop staging copies of the applied transitions (§7.4).

**Ordering and rollback protection:**
- A transition applies only on top of one of its exact `bases`.
- A transition whose `result.seq` is not above the current `seq` is already behind: it is ignored. A replayed old volume therefore never rolls a repository back.
- A forged transition would need a valid signature.

### 6.4 Staging retention

- Staged transitions that cannot apply yet (`waiting-for-base`) are kept and listed in `report.json` `pending`.
- They are dropped after a configurable time (default 90 days, `agm import --pending-retention`), or when `agm import --drop-pending` is run.
- Staged copies of applied transitions are dropped at the end of each import run (§6.3 step 8). Offline GC keeps the blobs that the kept roots of waiting transitions reach, so the structural blobs an early volume brought survive until its base arrives.

### 6.5 Error codes

`bad-signature`, `untrusted-signer`, `policy-not-met`, `policy-loosening-unconfirmed`, `signature-too-old`, `trust-statement-invalid`, `unsupported-format`, `parse-error`, `structural-missing`, `file-hash-mismatch`, `seq-mismatch`, `payload-missing`, `payload-modified`, `missing-prerequisites`, `git-error`, `incomplete-snapshot`, `totals-mismatch`, `waiting-for-base`, `repository-held`, `not-subscribed`, `view-overlap`.

## 7. Activation

### 7.1 Usable and complete roots

A root `R` is **usable** (it can go live) when:
- every **structural** blob reachable from it is in the main store,
- its `files` and `bytes` match the totals of its tree (otherwise `totals-mismatch`), and
- for git, the conditions of §3.4 hold: every object its refs reach is there.

A usable root is **complete** if no blob it reaches is in `M`, and **partial** otherwise.

### 7.1.1 Serving a partial snapshot

- **Removed file:** a request for a payload blob in `M` gets `410 Gone`, with a short text body: "blocked in transfer", and the blob hash in an `x-agm-hole` header, so an operator can match the request against `agm holes`. It goes to a separate **blocked log**, not the wishlist: one line per request, the URL, a space and the blob hash.
- **apt index not carried** (B28): a request below `dists/<suite>/` that no snapshot answers, for an index the suite's `Release` in the live snapshot lists (by its path or its `by-hash/SHA256/` name), of a kind (`docs/refs/apt.md` §1.2) no variant of which the snapshot holds, gets `404` and goes to the blocked log as the URL, a space and `not-carried <kind>`, e.g. `not-carried contents`. The site reads `Release` from the snapshot (`Release`, else the text of `InRelease`, whose signature the sync checked), never from the configuration. Another compression of a carried index, a pdiff, or a path `Release` does not list is a plain `404`. So an operator sees which `indexes` its clients want: such a client fails `apt update`.
- **Git LFS:** the batch API returns a per-object error (`404`, message "blocked in transfer") for oids in `M`, which go to the blocked log; the other objects of the request are answered as usual (§12).
- **cargo:** the filtered index treats files in `M` as absent. Versions whose dependencies can no longer be satisfied from what is present are then removed too, repeated until nothing changes. The dependencies that count are the required ones (normal and build, not optional): an optional one is needed only with a feature the mirror cannot know (DESIGN §7.1). The resolver therefore never chooses a version it can't install, and the closure guarantee holds for everything listed.
- **PyPI:** the overlay's pages treat files in `M` as absent (§3.3): a file that is a hole is not listed, nor a version with no file left, nor a project with none. As for cargo, a file one of whose required dependencies no file left meets is then removed too, repeated until nothing changes (I17), so a client resolves to an older version rather than failing on the hole. Its dependencies are the `Requires-Dist` of its `.metadata` file, when the site holds it (a file without one stays). A requirement counts unless only an extra asks for it: one conditioned on the platform or Python counts everywhere, as a client elsewhere and a universal lock need it, so a hole on one platform may cost every platform the newer version, never an install. A requirement on a project the snapshot does not carry, or by URL, does not count. A complete snapshot is served as its closure chose.
- **apt:** the upstream index stays unchanged. The archive works for everything except the removed packages and what needs them.
  - `apt` only notices a missing `.deb` when downloading, and then the whole transaction fails. Packages that only *recommend* a removed package fail too (Recommends are installed by default), unless `--no-install-recommends` is used.
  - With `Depends: a | b` where `a` is missing, apt picks `a` and fails; installing `b` explicitly works around it.
  - `agm holes <repository> --affected` lists the removed packages and every package affected through `Pre-Depends`, `Depends`, `Recommends` or a first alternative, so operators know what to avoid (B8). It reads the live snapshot: every `Packages` index it serves, as one universe, and the leaf each `Filename` names below its archive; a leaf in `M` is a removed package. A name is broken when the newest version of the package of that name is (apt installs the newest), or, for a name no package has, when every package that `Provides` it is; what needs an affected package is affected too. One line each: `removed <package> <version> <arch>`, then `affected <package> <version> <arch> (<field> <name>)`, with the first relationship that breaks it.
- **Other sources** (rustup, uv, release assets, generic URLs): a removed file is simply unavailable and answers `410` when its leaf is in `M`. A toolchain missing a component of its profile fails to install as a whole. For rustup, `agm holes <repository> --affected` (F4) reads the live snapshot's channel manifests and lists `removed <path>` for each hole, then what they break, under every name of the toolchain (`stable`, `stable-<date>`, `<version>`):
  - `affected toolchain <name> <host> (profile <profile>: <components>)`: for each profile whose archives the snapshot has for that host, holes included;
  - `affected component <name> <component> <target>`, the component by its `renames` name, and `affected target <name> <target> (rust-std)`;
  - `affected installer <host> (new installation)` for `rustup/dist/`, `affected installer <host> (self-update to <version>)` for `rustup/archive/`, and `affected installer script (https://sh.rustup.rs/)`.

  Only the archive rustup requests counts: xz, or gzip where the manifest lists no xz. An installer's `.sha256` is listed as removed and breaks nothing, as clients do not fetch it. Structural files are never holes of a live snapshot (§3.3).

### 7.2 Explicit rollback

- `agm activate <repository> <root>` makes any **kept** root of the repository live. Its state (`seq`, root) does not change.
- It is refused with `view-overlap`, and changes nothing, when that root overlaps the root or the live root of another repository (§3.1, §6.3), which may have taken a suite or a git repo that this one dropped since.
- The next transition makes its `result` live as usual.

### 7.3 Atomic switch

For each repository to activate:
1. Build the repository's overlay tree for the new root (derived indexes) in the local store. This MUST complete before step 3, so a filtered path (§3.3) is never live without its overlay.
2. For git, apply each git repo's `.agm-refs` to its bare repo in one transaction (`git update-ref --stdin`), refs that are gone included. Where a branch `a` gives way to `a/b`, or the reverse, git needs two: the deletions, then the rest. The kept refs of the new roots are set at the same time, and the state is saved after: a run cut short between them is settled by the next import or `agm gc`, which set the refs from the state. The refs of the other kept roots stay under `refs/agm/kept/` (§3.4).
3. Replace the repository's live pointer (`live/<repository>`: the root id and the overlay root id), atomically, in the same store transaction as the repository state (§6.3). The server picks up the new root on its next lookup.

Nothing is laid out by path. All content is served from sha256-named blobs (§12).

### 7.4 Garbage collection

- At the end of each import run (§6.3 step 8), remove every main-store blob not reachable from the kept roots of any subscribed repository, and drop from `M` what they no longer reach, so the store invariant holds again.
- `agm unsubscribe <repository>` drops its kept roots; GC then removes what only it used.
- Git repos no longer in any kept root are deleted. In the others, `refs/agm/kept/` is set to the refs of the current kept roots, then `git gc --prune=now` removes what no ref reaches (§3.4).
- **Retention is decided online** through `keep`, per repository. That includes how many previous roots to keep for rollback and for the apt grace period (§12), which lasts as long as `keep` retains a root.
- Any manual change to the main store outside `agm import` breaks the invariant. It requires tier-2 recovery for the repositories concerned, and `agm status` says so.

## 8. In-flight rounds

- **Channel releases need no answer** (§5.6). A subscriber that missed fewer than `overlap` releases applies the newest one directly. One that missed more waits for the next seed, or uses the feedback mode.
- **A lost or late volume** blocks only the repositories whose transitions it carried. Their later transitions wait offline in staging (`waiting-for-base`). Any of these unblocks them:
  - the same volume is copied again: volumes are site-agnostic, so any copy works;
  - the next channel release, if the missed one is within its overlap;
  - a seed;
  - in feedback mode, state lines for the blocked repositories, answered by a catch-up transition.
- **The newest wins:** a transition to `#latest` makes waiting transitions to older snapshots obsolete, and they are dropped.
- **Holes don't break anything:** transitions chain on snapshots, which holes don't change.
- **Expired history online:** a state line older than the repository's history isn't recognised. Recovery for that repository (tier 2), or a full transition from `0`, resolves it. Correctness never depends on the online side's memory, only efficiency does.

## 9. Trust and keys

### 9.1 Signers

- Online, a **signer** is an OpenPGP v6 key (RFC 9580). Its primary key is algorithm 30, **ML-DSA-65+Ed25519** (RFC 9980), and is used for signing. A signer may also hold an SLH-DSA-SHAKE-128s signing subkey (algorithm 32) for the hash-only hedge.
- Implementation: `pgp` (rPGP) with the `pqc` feature.
- A secret key never leaves its signing host, and ideally lives in a hardware module there.
- **Several signers:** `volume.json.sig` holds **one or more** detached OpenPGP signatures over the same `volume.json`, concatenated (a standard OpenPGP signature file can hold several signature packets).
  - `agm sign` writes the first signature; `agm cosign` appends one.
  - Each signer SHOULD sign only after its own verification of the volume (§9.5).
  - Third parties check the count with `sqv --signatures <N> --keyring signers.pgp --signature-file volume.json.sig volume.json`. `sqv` counts distinct certificates, not signatures.

### 9.2 Verification policy

- **Trust store:** `trust/signers/<fingerprint>.pgp` on the offline side. Each signer may belong to named **groups**, recorded in `trust/groups.json`:

  ```json
  { "agm": "trust-groups/1", "groups": { "build": ["<fp>", "<fp>"], "security": ["<fp>"] } }
  ```

  `groups` is a map by group name (§1).

- **Policy file:** `trust/policy.json`:

  ```json
  {
    "agm": "trust-policy/1",
    "accept": [
      { "all": [ { "group": "build", "signers": 1, "algorithms": [30] },
                 { "group": "security", "signers": 1, "algorithms": [30] } ] }
    ]
  }
  ```

  - The fields come in the example's order (§1); a clause's are `group`, `signers`, `algorithms`.
  - A **clause** `{ group?, signers, algorithms }` is satisfied when at least `signers` **distinct** trusted signers (from `group`, if given) each have a valid signature over `volume.json` **for every algorithm** in `algorithms`. "Distinct" means distinct primary-key fingerprints.
  - An **`accept` entry** is satisfied when all of its clauses are. The volume is accepted if **any** `accept` entry is satisfied.
  - **A signer counts once per clause.** The same signer can satisfy two clauses only if it belongs to both groups. A deployment wanting strictly separate people uses disjoint groups.
  - **Examples:**
    - default: `[{ "all": [{ "signers": 1, "algorithms": [30] }] }]`;
    - hash-only hedge: `"algorithms": [30, 32]`;
    - two-person rule: `{ "signers": 2, "algorithms": [30] }`.
  - The algorithm a signature file declares never relaxes this policy.

- **Trust index:** `trust/1` is the index over those files. It is what an implementation writes and reads to find the trust store:

  ```json
  { "agm": "trust/1", "epoch": 0,
    "keys": [ { "fingerprint": "<fp>", "certificate": "<armored cert>",
                "label": "bootstrap", "added_at": "<RFC 3339 UTC>",
                "revoked_at": null } ] }
  ```

  - The fields come in the example's order (§1): `agm`, `epoch`, `keys`, and in a key `fingerprint`, `certificate`, `label`, `added_at`, `revoked_at`.
  - `epoch` is the current trust epoch of §9.3, a non-negative integer, `0` at bootstrap (§9.4). `keys` holds one entry per trusted signer, sorted by `fingerprint`, revoked ones included with `revoked_at` set; each entry's `fingerprint` must be the fingerprint of its `certificate`.
  - The certificates may live in this index, in `trust/signers/<fingerprint>.pgp`, or in both; where both exist they must agree, and the index is what names the signers.
  - Groups and the policy stay in their own documents, `trust/groups.json` and `trust/policy.json`; the index carries neither.
  - Parsed strictly, like every document of §1: unknown fields are errors.

- **Reference time:**
  - Each signature is checked at **its own creation time**, not the offline clock.
  - At that time, the key must be valid (created before it, not expired) and not revoked in the trust store.
  - If the offline clock is earlier than `volume.json.created`, `agm import` warns, because TLS leaf certificates issued offline depend on that clock.
  - **Expiry is not a security boundary.** The signer chooses the creation time, so whoever steals a key, even an expired one, can backdate signatures. Only revocation stops a stolen key.
  - **Age bound:** as a partial guard, a signature created more than `max_age` (default 90 days, like staging retention) before the newest volume already accepted is rejected: `signature-too-old`. "Newest" is the latest signature creation time among accepted volumes; the site keeps it in `<store>/newest-signature` (one RFC 3339 UTC line) and only ever moves it forward.

### 9.3 Key transition

- A volume may carry `trust` statements:

  ```json
  {
    "epoch": 7,
    "action": "add" | "revoke" | "set-groups" | "set-policy",
    "cert": "<base64 OpenPGP cert or revocation>",
    "groups": { "…": ["<fp>"] },
    "policy": { "…": "…" },
    "sigs": "<base64 OpenPGP signature file>"
  }
  ```

- `sigs` holds signatures over CJSON `{"agm":"trust-statement/1","epoch":…,"action":…,"fingerprint":…,"groups":…,"policy":…}`, with only the fields the action uses, in that order. A statement's own fields come in the example's order: `epoch`, `action`, `cert`, `groups`, `policy`, `sigs` (§1).
- **Epochs prevent replay.** The offline trust store has an epoch, `0` at bootstrap (§9.4). A statement applies only if its `epoch` is exactly the current epoch + 1, which then becomes current.
  - Statements with an epoch at or below the current one are already applied, and are skipped. Replaying an old statement, e.g. a `set-groups` that still listed a since-removed signer, therefore does nothing.
  - Every volume carries **every** statement since epoch 1. They are small, and a site that missed volumes catches up from any later one.
- **Each statement must satisfy the policy in force at its epoch,** exactly as a volume does. Otherwise a single key could add a rogue signer and get around a multi-signer policy. Failing statements stop the chain (`trust-statement-invalid`).
- **Order:** statements are applied first, in epoch order, each checked against the trust store as it stands at that point. The volume's own signatures are checked after that. A volume signed by a newly added key is therefore accepted, but only through a chain of statements the old signers approved.
- **Tightening is immediate; loosening is deliberate:** `set-policy` may make the policy stricter in one step. Making it looser also requires an operator to confirm offline (`agm trust accept-policy`), since a looser policy is what an attacker would want. The chain waits at that statement until then.
- Rotation takes two epochs: add the new key while the old one is trusted, then revoke the old one.
- Revocation can also be done by hand: `agm trust revoke`. It doesn't change the epoch.
- **Encoding details:**
  - `cert` is the base64 of the binary certificate, for `add` and for `revoke` (the certificate of the signer revoked); the signed `fingerprint` is the certificate's.
  - `groups` is the map of `trust/groups.json` and `policy` the object of `trust/policy.json`, both without their `agm` tag.
  - A statement holds exactly the field its action uses, and a volume holds at most one statement per epoch.
- **Failure:** a statement that cannot apply (a gap in the epochs, signatures that do not satisfy the policy in force, adding a signer already trusted) refuses the volume with `trust-statement-invalid`. Nothing of the chain is kept unless the volume's own signatures are accepted.
- **Online:** `agm statement add (--add|--revoke <cert> | --set-groups|--set-policy <file>)` appends an unsigned statement at the next epoch to `trust-statements.json` in the online directory; `agm statement sign --epoch <n> --key <key>` adds a signature, once per key. `agm export` carries the statements up to the first unsigned one.
- **Offline:** a waiting loosening is kept in `trust/pending.json`; `agm trust list` shows it and `agm trust accept-policy` applies it. The trust index, groups and policy are written through a journal (`trust/applying.json`), so a crash never leaves the epoch and the policy out of step.

### 9.4 Bootstrap

- The first medium carries a `bootstrap/` directory, written by `agm bootstrap --to <medium> --key <key> [--binary <arch>-<os>=<path>]…` (this `agm` when no `--binary` is given):
  - `agm-<arch>-<os>` static binaries for the offline platforms (`<arch>` and `<os>` as Rust names them, such as `x86_64-linux`), executable;
  - `signer.pgp`, the certificate of the signing key;
  - `SHA256SUMS` in `sha256sum` format, over the binaries and `signer.pgp`, and `SHA256SUMS.sig`, its detached OpenPGP signature. Any verifier that knows ML-DSA checks it: `sqv --keyring signer.pgp SHA256SUMS.sig SHA256SUMS`;
  - `README.txt` with the steps below, the hashes and the signer's fingerprint. `agm bootstrap` prints the same values, for the operator to send out of band.
- **On the offline side:**
  1. Check the hash of the `agm` binary by hand, against a value received out of band.
  2. Run `agm init --site <label>`. It creates the store, the local CA (DESIGN.md §5.1) and the trust store, at epoch 0. The label is local only and never leaves the site.
  3. Run `agm trust add bootstrap/signer.pgp`. It shows the v6 fingerprint, which the operator confirms out of band.
- **Updates of `agm`:** later versions travel as an ordinary `http`-kind source named `agm`. `agm self-update` installs a binary from that live snapshot: the leaf named `agm-<arch>-<os>` for the running platform, or the one `--path <host>/<path>` names when the snapshot holds several. Its bytes came in signed volumes and are read from the store by hash; it is written beside the running binary as `<binary>.new`, checked, made executable and renamed over it. A binary already identical is left alone, and a binary that is a hole is an error.

### 9.5 Split fetch and sign hosts

In the split layout (`modes.md` §3.2), the **fetch host** is internet-connected and untrusted beyond availability. **Sign hosts** have no internet access and hold the signing keys. A sign host signs only what it has rebuilt and checked itself; it never signs the fetch host's output as is.

**What the fetch host hands over:** a **candidate** directory, by one-way media or an isolated link, written by `agm candidate` (J3):

```
candidate-<id>/
  candidate.json     the run: reference time, configuration, starting state, requests, transitions
  blobs/<hh>/<hex>   each blob named below, once, by its SHA-256
```

`<id>` is the first 16 hex digits of the SHA-256 of `candidate.json`. `candidate.json` is a proposal, not a trusted document: a sign host reads it strictly and bounded, and checks every part of it against its own rebuild. **`blobs/`** holds the body of each `body` and `response` request, the lists of a `crates-dump` one, and each payload file of the transitions (their `files`, §5.3), git bundles included. Nothing else: not an `unchanged` body, which the state's fetch index already names, and no root, tree node or structural leaf, which a sign host builds or has as a request's body. Git itself is not replayed from requests: a sign host fetches from those bundles (J4).

**`candidate.json`** is CJSON (§1), `candidate/1`, with these fields in this order:

- **`agm`:** `"candidate/1"`.
- **`at`:** the reference time, RFC 3339 UTC: the sync's and the plan's.
- **`export`:** `"seed"`, or `{"channel": "<name>"}`: which export the transitions are those of.
- **`config`:** the configuration the run read, sorted by `path`, each `{"path", "sha256"}` of the file's bytes, paths relative to the online directory:
  - `agm.toml`;
  - each apt repository's `keyring`;
  - each file a cargo `lockfiles` or PyPI `requirements` pattern matches.
- **`state`:** the state the run started from, sorted by `name`, each `{"name", "sha256"}`:
  - the files `selection/*.json`, `ages/*.json`, `names/*.json`, `releases/*.json`, `retired.json`, `github-api-budget.json` and `trust-statements.json` present, named by their path and hashed as bytes;
  - `history/<repository>` and `snapshots/<repository>` of each repository the store has a history of: the SHA-256 of the record's CJSON;
  - `fetch-index/<upstream>` of each upstream and `http` repository of the configuration whose fetch index has an entry: the SHA-256 of the concatenation, in URL order, of each entry's URL, a LF, its stored CJSON value and a LF.
- **`requests`:** the record of the run's requests (J2; DESIGN §11.3, the study of split hosts), sorted by `url`, each with `outcome`, then `url`, then the outcome's fields:
  - `"body"`: `sha256`, `size`, then `etag` and `last_modified` when there are: a body the sync used;
  - `"unchanged"`: `sha256`, `size`: a `304`, the sync keeping the body its fetch index names;
  - `"status"`: `status`: a response with a failed status;
  - `"failed"`: `message`: a transfer or a body that failed;
  - `"response"`: `status`, then `etag`, `last_modified` when there are, `headers` (an object of `link`, `retry-after`, `x-ratelimit-remaining`, `x-ratelimit-reset`, the ones present), and `sha256`, `size` when it had a body: a GitHub API answer;
  - `"crates-dump"`: `names` and `popularity` when there is one, each `{"sha256", "size"}`, then `crates` and `left_out` when there is a popularity list: what cargo derived from the crates.io dump (decision 69).

  No URL is signed, and none carries a credential (DESIGN §11.3).
- **`transitions`:** the transitions an export of `export` would write after the run's plan (§5.1), in repository order, each `{"repository", "bases", "result"}`: `bases` as in `volume.json` (§5.3), `result` `{"seq", "root"}`.

**Bounds:** `candidate.json` is at most 256 MiB, `requests` at most 4,000,000 entries, a URL at most 2,048 bytes, a message at most 4,096 bytes. Unknown fields are refused.

**What a sign host keeps:**
- **its own copy of the configuration:** repositories, selections, channels, retention;
- **upstream trust anchors:** the Debian and Ubuntu archive keyrings, the rustup signing key, and any others available;
- **the roots and nodes of every snapshot it has signed:** global, not site, data.

**Procedure:** a sign host MUST do all of the following, and refuse to sign on any failure:

1. **Same configuration, state and time:**
   - the candidate's `config` equals the sign host's own, computed the same way;
   - its `state` equals the sign host's own: otherwise the state diverged, and the fetch host must take back the sign host's (J13);
   - its `at` is the time the sign host's operator gives (`agm check-candidate --at`), and is not earlier than the latest snapshot the sign host made (decision 72).
2. **Upstream authenticity,** wherever upstream signs:
   - apt: `InRelease` signature against the archive keyring, then `Release` → index hashes → package hashes;
   - rustup: **sidecar first, separately for every required manifest alias**. Fetch/read the alias's `.sha256` before its manifest, require the exact two-space `<64hex>  <alias filename>` form (with at most one trailing LF), verify the manifest bytes against that hash, then require and carry the alias's `.asc` unchanged and unchecked, since Rust's key has only SHA-1 self-signatures (decision 37). Every decision-48 alias and both of its sidecars are mandatory (decision 55); aliases of one release must have identical manifest bytes/hash, and explicit/dated/channel/version compatibility must hold. Component archives must match the exact URL/hash pair chosen from that manifest. Selected zst fails closed (decision 54); xz is preferred, `["xz", "gz"]` carries xz and also gzip when advertised (both when both exist), gz-only with xz is refused, and gzip's `else url` fallback applies when xz is absent (decision 49). For **every configured host**, both the current `rustup/dist/<host>/rustup-init[.exe]` and the `release-stable.toml`-named `rustup/archive/<version>/<host>/rustup-init[.exe]` are always carried with their sidecars, which are read before the binaries. Linux's real sidecar is named `<64hex> *./rustup-init\n`; the real current and archive Windows `.exe.sha256` responses read on 2026-12-19 are identical 65-byte bare `<64hex>\n` values, accepted only for the exact `.exe` sidecar URL. A missing alias/sidecar/installer or any hash/name/size mismatch refuses the candidate; `release-stable.toml` and `sh.rustup.rs/` remain required, with the script at the significant trailing-slash URL (DESIGN decisions 50, 55; `docs/refs/rustup.md` §2.4, §5);
   - other sources (crates.io index, PyPI JSON, git refs, release assets) carry no upstream signature. For them, check **consistency**: every file matches the hash its own index states. Optionally, add **independent fetches** below.
3. **Rebuild the selection:** replay the run's requests (J2) and run the planner on what they give. Planning is deterministic: the same inputs and configuration give the same snapshots, with sorted iteration, no clock, no randomness. It must produce exactly the proposed `result` roots, byte for byte.
4. **Rebuild every transition:** check that each `bases` root is the result of a transition it exported before, and compute the transitions and the carried set (§5.1) itself. The rebuilt transitions must be the proposed ones, in order.
   - The candidate's `blobs/` must contain exactly that set's payload files and the bodies of its requests, as `blobs/` is defined above, every blob matching its hash.
   - An unreferenced extra blob is a failure: it is either a bug or a smuggling attempt.
   - A `blobs/` entry not at `<hh>/<hex>` of its own hash is a failure.

   The rebuild writes the sign host's state: its replayed sync, its plan. It runs between a savepoint of the store and a copy of the state files, so that a refusal, or a check that stopped half way, leaves the state as it was; the next check undoes an interrupted one first. An accepted candidate leaves the rebuild, from which the sign host writes the volumes.

   Until J14, a sign host whose configuration has a `git` repository refuses every candidate: it does not yet fetch from the candidate's bundles.
5. **Write the volumes itself:** archives, `volume.json` and the signature. Only blobs it has checked go in. The candidate's archive bytes are never reused.
   `agm check-candidate --to` writes them after the check, as `agm export` would at the candidate's reference time, from the sign host's store, which holds only blobs it checked. Writing them is part of the check: if it fails, the state is as it was.
6. **Sign** (`agm sign`), or **co-sign** (`agm cosign`) a volume written by another sign host. A co-signer runs steps 1–4 on the same candidate (`agm cosign --candidate`) and checks that the volumes are its own rebuild:
   - it is given every volume of the bundle, numbered 1 to `volumes`;
   - each has the bundle id (§5.1) and `created` of its rebuild, and its own trust statements (§9.3);
   - joined whole (the carries' files first, as in the history, §4.0), the transitions are its rebuilt ones: the same `bases`, `result` and `keep`, and the same files by path, hash and size. Git bundles are compared by their refs and object ids (decision 70) once sign hosts rebuild git (J14); until then no candidate has git.

   The files the site reads are named in `volume.json` by hash, and its structural blobs are reached from `keep`; the archives' bytes are not authenticated (§5.5). So the co-signer need not compare them.

   It then records the volumes' transitions, and a channel's release, as its own export would: its state stays the signer's. All this is part of its check, and a refusal leaves its state as it was.

**Independent fetches (optional):** for sources without upstream signatures, a **second fetch host**, on a different network path, fetches the same indexes and files. The sign host requires the two candidates to agree on every hash. A targeted man-in-the-middle would then have to control both paths.

**Several sign hosts:** run by different people, possibly with different builds of `agm`, and combined with a two-signer policy (§9.2). No single host or operator can then authorise a volume.

**Feedback-mode inputs** (state lines, repairs, wishlists) are not in `candidate/1`, which carries channel releases and seeds: `agm answer` runs on one host. A later format may carry them, to be deleted with the candidate after signing.

## 10. Wishlist

- **Recording offline** is optional, and off by default: `agm serve --wishlist` turns it on. It records a request that ends in 404 only if:
  - its host is a **mirrored host**,
  - its path is one the owning source recognises, and
  - the package name it names passes the name filter of §11.2. A request for an unknown name, such as an internal crate asked of crates.io by mistake, is never recorded.

  Requests for other hosts are never recorded. `agm wishlist --from-log` records the misses of another web server's access log by the same rule.
- **Online:** each source type maps a URL to a request in the repository that serves that URL:

| Source | URL pattern | Request |
|---|---|---|
| cargo | `static.crates.io/crates/<n>/<v>/download`, `index.crates.io/…/<n>` | `crate n = v` / `crate n` |
| pypi | `pypi.org/simple/<p>/`, `files.pythonhosted.org/…/<file>` | `project p` / the file's project and version |
| apt | `…/pool/…/<name>_<ver>_<arch>.deb` | `package name` (in the matching dist set) |
| rustup | `static.rust-lang.org/dist/<date>/<comp>-<ver>-<target>.tar.xz` | toolchain, component, target |
| uv | python-build-standalone asset URL | Python version and triple |
| github-release | `github.com/<o>/<r>/releases/download/<t>/<a>` | repo, tag, asset |
| git | `github.com/<o>/<r>(.git)/…`, LFS batch misses, raw file URLs | repo (and LFS oid, or ref) |

Any other request, such as a miss on an `http` repository's host, is not recorded.

- **Within an existing repository:** the request is added to that repository's selection, within budget, with top priority.
  - The repositories are those the input names (a report's `repositories`), of the kind that serves the URL; a scan entry goes to each of them of its ecosystem's kind (`cargo` to cargo repositories, `pypi` to PyPI ones).
  - The sync takes each request as a pin of that run only, before the popularity roots, so it is first within the budget: `crate n = v` is the pin `n@=v`, `crate n` the pin `n`, and so for projects.
  - A name upstream does not have, or a version it does not list, is dropped, with a note in the sync's report; the request is not an error.
  - Nothing of the input is written: the requests live in memory for the run, and only the snapshot it plans keeps what they selected.
  - Every kind takes a request into a run, in memory for that run only:
    - cargo, PyPI, and apt in `subset` mode (a package of a dist set whose archive serves the URL) as pins of the run, as above;
    - rustup, uv and `github-release` by widening the repository's settings for the run: a rustup file adds its toolchain (`<channel>-<date>` for a nightly or beta, from its `dist/<date>/` directory), and its target to `targets` for `rust-std`, its host to `hosts` for the host tools, any other component to `components`; a uv release adds its version to `versions`, a Python build its Python to `pythons` and its triple to `triples`; a release asset of a repository the view lists adds its tag (exact) to that entry's `tags` and its name to its `files`. A scanned `rust-toolchain` or Python version widens `toolchains` or `pythons`;
    - git: a miss on a mirrored repository is a ref or an LFS object it does not carry, so its LFS objects are all mirrored for the run (`lfs` policy `all` for that repo).
  - The next run without the request plans as configured: the widening is never written.
  - An apt repository in `full` or `newest` mode already carries every package its indexes list, so a miss there is listed as upstream's.
  - Repositories are shared, so the next snapshot carries it to **every** site subscribing to that repository, not only the one that asked.
  - That is deliberate: a per-site addition would bring back site-specific state online.
- **Something new,** such as a git repo not yet mirrored, is **listed for operator approval** and never auto-added. It goes into an existing repository or a new one, which sites then subscribe to.

## 11. Return-path review

### 11.1 `agm status --review`

- Shows the state lines, then the content of `report.json` in human-readable form: the repositories concerned, the full wishlist and scan lists, and the import results.
- The operator approves before anything leaves the air gap.
- A state line reveals only that some site is at snapshot `#n` of a shared repository history. Sending one repository per sheet avoids revealing even which repositories go together.
- A repair list is shown with file names, so the operator can see exactly what it reveals: which files were removed in transit.
- **Running it:** `agm status --review FILE`, FILE a report or a text file of the lines copied for paper. A state line is shown with whether it names the site's latest snapshot; a repair line with each file it names, by index, and that file's paths in the repository's kept snapshots (`<repository>:<host>/<path>`); a report section by section, empty ones as `(none)`, each repair hash with its paths.
- `have.sha256` is not human-reviewable, but it can only contain hashes of blobs that came *from* the online side. The online side rejects anything else (§4.5). The review shows a report's `recovery`: the repository, the list's size and digest, and the roots it keeps.

### 11.2 Filters applied offline

- **Package names** (scan and wishlist alike): a name is included only if it appears in an upstream index the site holds (crates.io index files, PyPI pages, apt `Packages`) or in the repository's **public name list** (`.agm-names`, §3.3). So a public package that isn't mirrored yet can be requested, but an internal package name never leaves the air gap.
- **Git URLs** from `Cargo.lock` are kept only for hosts that are mirrored, and pass a configurable allow-list: the globs of `<store>/scan-allow.txt` over `host/path`, none by default.
- **Scanned files** (`agm status --scan`): `Cargo.lock` (crates.io and git packages), `uv.lock` (packages from PyPI's index), `requirements*.txt` (exact `==` pins), `rust-toolchain.toml` or `rust-toolchain`, `.python-version`. Links are not followed, and `.git`, `target`, `node_modules` and virtual environments are skipped.
- **File paths, hostnames of clients and user names** are never recorded.
- **Config:** `redact` lists deny patterns for URLs and names, applied last: the lines of `<store>/redact.txt`, globs matched against `host/path` and against the package name (`*` and `?` within a segment, `**` across).

## 12. Serving defaults (informative)

- **`Content-Type`** comes from the file extension, unless the tree node overrides it. Examples:
  - `.json` → `application/json`
  - `.html` → `text/html`
  - `.pem` → `application/x-pem-file`
  - `.txt` → `text/plain`
  - `.deb` → `application/vnd.debian.binary-package`
  - `.crate` → `application/x-tar` (a crate at its download path, `…/<n>/<v>/download`, has no extension, so it gets the default)
  - PyPI simple pages (`pypi.org/simple/…/`, H7): answered by the request's `Accept` (PEP 691): the overlay's JSON form, `application/vnd.pypi.simple.v1+json`, when `Accept` names `application/vnd.pypi.simple.v1+json` or `…latest+json` with a quality above 0 and no lower than that of every HTML form it names (`text/html`, `…v1+html`, `…latest+html`); otherwise, and without `Accept`, the HTML form, `text/html; charset=utf-8`. Both answers carry `Vary: Accept`. A static tree holds the HTML form;
  - PyPI JSON API pages (`pypi.org/pypi/<p>/<v>/json`) → `application/json`
  - anything else → `application/octet-stream`
  - the setup page's files carry their own types (decision 34): `index.html` → `text/html; charset=utf-8`, `ca.pem` → `application/x-pem-file`, `trust-setup.txt`, apt `.sources`/`.apt.conf` and a `github-release` repository's `.assets.txt` → `text/plain; charset=utf-8`, a `.keyring` → `application/octet-stream`
- **`ETag`** is the quoted leaf hash, a strong validator: it names the bytes.
- **`Last-Modified`** is the node's `last-modified` (§3.2), sent in the HTTP date form (`Tue, 08 Dec 2026 19:47:50 GMT`), never as RFC 3339.
- **Conditional requests:** an `If-None-Match` that names the `ETag` (or `*`) answers `304`. A `Range` with an `If-Range` that is neither the `ETag` nor the `Last-Modified` of the leaf now served is ignored, and the whole leaf is sent with `200`: a path's leaf changes when a snapshot goes live, and a client resuming across the change must not splice two versions.
- **Paths:** a URL path is percent-decoded and split on `/`. A trailing `/` selects the `.` entry. A path with a segment starting with `.agm-` is a `404`. `/.agm/` is reserved for the setup page on every served name: its files are answered before lookup, and a path below `/.agm/` that is not a setup file is a `404`, never a snapshot leaf. A static tree's internal `.agm/` metadata lists stay outside the hosts' roots and are not served.
- **Lookup:** the server keeps, for each host, the subscribed repositories whose live snapshot tree has that host at its top level. Several can share one: `github.com` is used by `git`, `uv` and `github-release`. For a request it tries, in this order:
  1. each repository's overlay tree, then its live snapshot tree, in **lookup order**: `uv` repositories first, then the others, each group by repository id (decision 65). Under a **filtered path** (§3.3), only the overlay is consulted: a path missing there is a `404`, never the raw upstream file;
  2. the **grace period** of apt (B27): each apt repository's other kept roots (its `keep`, §7.4), newest first, for payload paths only (§3.3: the `pool/` files, never `dists/`). There only a file or a hole answers; a directory is left to step 1. A client whose lists are older than the live snapshot still gets the `.deb` files the live snapshot dropped, and never an index of an older snapshot. The period lasts as long as `keep` retains the root: with the default retention (§5.6), until the next transition. The static tree writes the same answers.

  The first leaf found wins.
  - Its hash in the missing set → the next repository in step 1 whose leaf at that path has the same hash and is not missing answers it (decision 65); else `410 Gone`. A leaf of another hash never answers for a hole.
  - Otherwise the server streams the blob from the main or local store.
  - No leaf anywhere → `404`, logged to the wishlist, except an apt index not carried, logged to the blocked log with its kind (§7.1.1).
- **Git clients (G5):** on the host of a live git snapshot, `<repo>/info/refs?service=git-upload-pack` (`GET`) and `<repo>/git-upload-pack` (`POST`) are answered by `git http-backend` from the bare repository, with or without `.git` and whatever the case of `<repo>`.
  - Any other service, a push or dumb HTTP among them, is `403`; another method is `405`; a repo no live git snapshot names is `404`, and `https://<host>/<repo>` goes to the wishlist.
  - **A static tree (G7)** serves the same repos as plain files ("dumb" HTTP), below `<host>/<repo>/` and `<host>/<repo>.git/`: `HEAD`, `info/refs` (the live root's refs, with what each annotated tag points at, never `refs/agm/`), `objects/info/packs` and the repository's packs with their indexes. It answers the exact case of `<repo>` only.
  - `refs/agm/` is hidden (§3.4), and an object is given by its id even if only a hidden ref reaches it. Plain HTTP serves no git.
  - **The LFS batch API (G8)**, `POST …/info/lfs/objects/batch` with the same names for `<repo>`, answers `operation: download` with the `basic` transfer. Each object the live snapshot holds gets an `href` to `https://<Host header>/<repo>.git/info/lfs/objects/<oid>`, its leaf, served as any file; a hole is §7.1.1's error; another oid is a `404` ("this object is not mirrored") and a line of the wishlist. `upload` is `403`; another hash than `sha256` is `409`; a body that is no such request, or knows no `basic` transfer, `422`; one above 1 MiB `413`. Locks and the rest of `info/lfs/` are `404`. The content type is `application/vnd.git-lfs+json`.
  - **Another LFS server (G11):** a `POST` of `<server>/objects/batch`, on any host, is the same request for the leaves `<server>/objects/<oid>`. The site knows such a server by its objects alone: when it has none of those asked for, whole or as a hole, and the server is not that of a mirrored repo, the answer is `404` with one line of the wishlist.
- **Single files of git repos (G9):** `GET` and `HEAD` of these URLs, for a repo of a live git snapshot (`<o>/<r>` in any case), are answered from its bare repository:

  | URL | Answer |
  |---|---|
  | `raw.githubusercontent.com/<o>/<r>/<ref>/<path>` | the file; an LFS pointer as it is |
  | `media.githubusercontent.com/media/<o>/<r>/<ref>/<path>` | the LFS object the pointer there names, else `404` |
  | `github.com/<o>/<r>/raw/<ref>/<path>` | `302` to the second for a pointer, to the first otherwise |
  | `<host>/<repo>/-/raw/<ref>/<path>` (GitLab) | the LFS object for a pointer, else the file |

  - `<ref>` is the first of these that names a commit, for any split of the path: `HEAD` or a whole commit id, `refs/heads/…` or `refs/tags/…` in full, a tag, a branch, a commit id of 4 digits or more. `refs/agm/` is none of them. The file is then looked up in that commit alone.
  - The `ETag` is the blob's object id; ranges and conditions work as for a leaf. The content type comes from the content (`docs/refs/git.md` §2), and the headers forbid a browser to run it. An LFS object is answered as its leaf, a hole included.
  - A ref or file that is not there, or a directory, is a `404` and a line of the wishlist, as any path.
  - `raw.githubusercontent.com` and `media.githubusercontent.com` are names the site serves as soon as a live git snapshot has a repo of `github.com`. A static tree does not answer these URLs.
  - The LFS object of a repo whose `.lfsconfig` (at the HEAD the site has) names another server is that server's leaf (§3.4).
- **Handlers before lookup:** git smart HTTP, the LFS batch API and the raw file URLs are matched by URL pattern first. The setup page (decision 34) is answered first too: `/.agm/` and its files on every served name, and `/` on any name the site does not serve (its own address); on a served name `/` stays the snapshot's. The files are generated deterministically from the live snapshot trees, their roots and the site CA, with no clock and no randomness; `agm static` writes the same bytes into its generation.
- **Node cache:** tree nodes, validated once and then read in place (their encoded bytes and an offset per entry), are kept in a bounded in-memory cache keyed by hash, shared by every repository's view and approximately least recently used. Nodes never change, so the cache needs no invalidation, and a new view after an update finds the nodes it shares with the old one.

## 13. Open points

F2 is resolved: decisions 44–47 are implemented, and §3.1 records the accepted per-`owner/repository` site-overlap rule in each `github-release` root's `repositories` field. No F2 protocol point remains open. **F3's rustup protocol and online-selection behavior are implemented** under decisions 48–55: §3.1 records distinct-root overlap, §3.3 the exact online-only `manifests.txt` input and per-alias verification, §4.0 authoritative online selection/GC retention, §5.2 the export-only script name, and §9.5 sidecar-first and installer verification. The online-only `rustup-selection/1` document is deliberately not a gap-crossing snapshot format. Independent-review corrections are applied; the full workspace build/test/clippy/fmt/cargo-deny/diff gate and independent final review pass. F3 is done, and phase 3 is closed (F8). R82 (transport-level error typing) is done. The deferred `/archive/` and uv-host proposals are not protocol decisions made by F2. No other protocol point is open.
