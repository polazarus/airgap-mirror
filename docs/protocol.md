# agm online/offline protocol — v1

Status: **draft**. This document specifies everything that crosses the air gap, and how each side must handle it. It is normative for the formats it defines. [`DESIGN.md`](../DESIGN.md) gives the background and the reasons.

The key words MUST, MUST NOT, SHOULD and MAY are used as in RFC 2119.

## 0. Overview

```
 OFFLINE                          carried out                         ONLINE
 agm status  ── state code, e.g. 7QXM-2K9D-HV4R-T8WN-Z (on paper) ──────▶ agm plan / export
             ── optional: report.json (wishlist, scan, errors)  ───────▶
             ── recovery only: have.sha256 ────────────────────────────▶
 agm import  ◀── volumes (agm-<bundle>-v<k>/, signed, packed, chained) ── agm export
```

- **Store:** a content-addressed blob store, where a blob's id is its SHA-256 (§2).
- **Snapshot:** a coherent state of one source. It is a Merkle tree of blobs, and its root hash is its id (§3).
- **Site fingerprint:** one hash that determines the offline store exactly: the hash of the site id and the sorted set of snapshot roots it keeps (§4.1).
- **Volume:** one disk's worth of transfer. Volumes form a **chain**: each names the fingerprint it applies to and the fingerprint it produces, and also lists the full set of roots to keep (§5).
  - The online side therefore knows in advance every state the offline side can be in.
  - The normal return message is just the **state code**: 80 bits of the fingerprint, written down on paper. No device crosses the gap outward (§4.2).
- **Bundle:** the volumes produced by one export run.
- **Rules:** import and chain application (§6), activation (§7), in-flight rounds (§8), trust and keys (§9), wishlist handling (§10), review of the return path (§11).

### Return path tiers

| Tier | What crosses | Needs a device? | When |
|---|---|---|---|
| 0 | the state code (17 characters) | no: paper | every round |
| 1 | `report.json`: wishlist, scan results, import errors | yes (or a printout) | when the offline side wants something, or after an error |
| 2 | `have.sha256` + `report.json` | yes | recovery, when the online side doesn't recognise the state code (§4.5) |

### Assumptions

- **Sites:** there may be several offline sites. Every state and every volume names its site.

## 1. Conventions

- **H(x):** SHA-256 of the bytes `x`.
  - In binary formats: 32 raw bytes.
  - In text: 64 lowercase hex characters.
- **Integers in binary formats:** unsigned, big-endian (`u8`, `u16`, `u32`, `u64`).
- **Timestamps:** RFC 3339 UTC with second precision, e.g. `2026-12-08T19:47:50Z`.
- **Canonical JSON (CJSON):** used wherever bytes are hashed. It is the subset of RFC 8785 (JCS) below:
  - UTF-8;
  - object keys sorted by their UTF-16 code units (JCS); all keys are ASCII here, so this is plain byte order;
  - no insignificant whitespace;
  - no floating-point numbers; integers only, in `[0, 2^53)`;
  - strings escaped as JCS specifies.
- **Format tags:**
  - Every JSON document has a top-level field `"agm": "<kind>/<major>"`.
  - Every binary format starts with a 4-byte magic and a `u8` major version.
  - A reader MUST reject a major version it does not know.
- **Strict parsing:** all JSON defined here is parsed strictly.
  - Unknown fields, wrong types and duplicate keys are errors.
  - Strings have the length and character limits given with each field.
  - On the online side this is also a security control: it leaves no room to smuggle data out of the air gap (§11).
- **Site id:** `[a-z0-9][a-z0-9-]{0,31}`.
- **Source id:** the configuration key of a source, e.g. `cargo`, `apt.debian-bookworm`, `git`. Pattern: `[a-z0-9][a-z0-9.-]{0,63}`.

## 2. Blob store

- A **blob** is a byte string identified by `H(bytes)`. Blob kinds:
  - **leaves:** upstream files, LFS objects, git ref lists;
  - **tree nodes** (§3.2);
  - **snapshot roots** (§3.1).
- **Main store** (offline): holds exactly the blobs reachable from the **kept roots** (§4.1). This is the **store invariant**.
  - `agm import` and `agm gc` maintain it.
  - `agm verify` checks it, by walking every kept root and checking every blob's presence and hash.
- **Staging area** (offline): holds blobs from volumes that verified but can't be applied yet (§6.3). Staging isn't part of the fingerprint. Its blobs move to the main store when the volume that brought them is applied.
- **Local store** (offline): holds everything derived offline. It is never reported, and the online side never learns its hashes. It contains:
  - filtered cargo/PyPI indexes;
  - re-signed apt indexes;
  - the offline CA and the leaf certificates it issues;
  - the hardlink serving trees.
- **On-disk layout** (informative): `store/objects/<hex[0..2]>/<hex[2..]>`, and the same under `staging/`. Blobs are written to a temporary file, checked against their hash, then renamed into place.
- **Git objects** are not blobs. They live in bare repositories under `git/<host>/<path>.git` (§3.4).

## 3. Snapshots

### 3.1 Root

A root is a CJSON blob:

```json
{
  "agm": "snapshot/1",
  "source": "cargo",
  "kind": "cargo",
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
| `source`, `kind` | the source id, and its source type (`apt`, `cargo`, `pypi`, `rustup`, `uv`, `git`, `github-release`, `http`) |
| `created` | online clock time when the snapshot was built. Used for ordering (§7.2). |
| `upstream_point` | free text, at most 200 printable ASCII characters. Identifies the upstream state, e.g. the `Date:` of Debian's `Release`. |
| `parent` | the previous root of this source, as known online. For information only. |
| `tree` | the top tree node |
| `files`, `bytes` | totals over all leaves; checked at activation |

The **snapshot id** is `H(root bytes)`.

### 3.2 Tree nodes

A tree maps paths to leaves. The top level of a snapshot's tree has one entry per **host name**, e.g. `index.crates.io` and `static.crates.io`. Below that, each path segment of the URL is one tree level.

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
| `apt` | one archive host | `dists/<suite>/…` (InRelease, Release, indexes, by-hash) and `pool/…` |
| `cargo` | `index.crates.io`, `static.crates.io` | sparse index files (`config.json` included) and `.crate` files |
| `pypi` | `pypi.org`, `files.pythonhosted.org` | the JSON API pages (`/pypi/<p>/json`) as raw metadata, `simple/<p>/.` pages, distribution files, `.metadata` files |
| `rustup` | `static.rust-lang.org`, `sh.rustup.rs` | manifests with `.sha256` and `.asc`, components, rustup binaries |
| `uv` | `astral.sh`, `github.com` | installer, uv release assets, python-build-standalone assets |
| `github-release` | `github.com` | `<o>/<r>/releases/download/<tag>/<asset>` |
| `http` | any host | listed URLs |
| `git` | the repo's host | see §3.4 |

### 3.4 Git snapshots

- A git snapshot covers **one repository**. Its source id is `git:<host>/<path>`, e.g. `git:github.com/tokio-rs/tokio`.
- Its tree contains:
  - **`<host>/<path>.git/.agm-refs`:** a leaf with the ref list. The format is text: one line `<40- or 64-hex object id> <refname>\n` per ref, sorted by refname bytes, then `@HEAD <refname>\n` for the symbolic HEAD. These names begin with `.agm-` and so are never served.
  - **`<host>/<path>.git/info/lfs/objects/<oid>`:** one leaf per LFS object mirrored. The oid *is* the leaf hash.
- Git objects arrive in git bundles (§5.4), not as blobs.
- The snapshot is complete when:
  - every leaf is present (the usual check), and
  - every object id in `.agm-refs` exists in the offline bare repo, with full connectivity (`git fsck --connectivity-only` limited to those tips).

## 4. State (offline → online)

### 4.1 Site fingerprint

- The **kept set** `K` is the set of snapshot root ids the offline site keeps: the live roots plus the retained ones. `K` is always the `keep` list of the last applied volume (§5.3).
- The **site fingerprint** is:

  ```
  F = H( CJSON { "agm": "site/1", "site": <site id>, "keep": [ <root ids of K, sorted ascending> ] } )
  ```

- **F determines the main store exactly.** By the store invariant (§2), the main store is the set of blobs reachable from `K`. The git objects needed are those reachable from the tips in the `.agm-refs` of `K`'s git snapshots.
- **Not part of F:**
  - **which root of a source is live:** `agm activate` can switch among kept roots (rollback) without changing F;
  - **staging contents;**
  - **the local store.**
- **Before a site has applied any volume,** `K` is empty. The fingerprint of that empty state is `F0(site)`.

### 4.2 State code (tier 0)

- **Value:** the first 80 bits of `F`, in Crockford base32. That is 16 characters, written in groups of four, plus one check character: the Crockford mod-37 check symbol of the 80-bit value.
- **Example:** `7QXM-2K9D-HV4R-T8WN-Z`.
- **Display:** `agm status` shows it as text and as a QR code.
- **Input:** `agm plan --site lab-a --code 7QXM-…` takes it.
- **Reading:** input is case-insensitive, and Crockford's look-alike characters are accepted (`O`→`0`, `I`/`L`→`1`). The check character catches a single wrong or swapped character.
- **Why 80 bits is enough:** the online side only has to tell apart the fingerprints *it itself predicted* for that site, typically a few dozen. Matching needs no secrecy and no resistance to search.

### 4.3 `report.json` (tier 1, optional)

```json
{
  "agm": "report/1",
  "site": "lab-a",
  "fingerprint": "<hex F>",
  "created": "2026-12-09T08:00:00Z",
  "agm_version": "0.1.0",
  "formats": { "volume": [1], "pack": [1], "tree": [1], "snapshot": [1] },
  "trust": { "signers": ["<v6 fingerprint hex>"] },
  "imports": [
    { "bundle": "20261205T1010Z-3f2a9c1e", "volume": 1, "result": "applied", "errors": [] }
  ],
  "pending": [ { "bundle": "…", "volume": 3, "reason": "waiting-for-base" } ],
  "wishlist": [ { "url": "https://static.crates.io/crates/foo/foo-1.2.3.crate", "hits": 3 } ],
  "scan": {
    "cargo": [["serde", "1.0.210"]],
    "cargo-git": [["https://github.com/o/r", "<commit>"]],
    "pypi": [["numpy", "1.26.4"]],
    "rust-toolchain": ["1.83.0"],
    "python": ["3.12"]
  }
}
```

| Field | Rules |
|---|---|
| `fingerprint` | the full `F`. It MUST match a known fingerprint, or be backed by `have.sha256` (tier 2). |
| `created` | offline clock. Informative only. |
| `formats` | the format versions the offline `agm` can read. The online side MUST export only in versions listed here. Without a report, the online side uses the formats of the last report it accepted. |
| `trust.signers` | the fingerprints currently trusted offline (§9). |
| `imports` | each volume processed since the previous report. `result` is `applied`, `pending` or `rejected`. `errors` holds codes from §6.5 (at most 32 per volume). |
| `pending` | verified volumes waiting in staging (§6.3). |
| `wishlist` | at most 10,000 entries. `url` is `https://` on a **mirrored host** only, at most 2048 printable ASCII characters, with no query string or fragment. `hits` is an integer. |
| `scan` | entries collected by `agm status --scan` that passed the filters in §11.2. Names and versions must match each ecosystem's syntax. At most 50,000 entries in total. |

### 4.4 `have.sha256` (tier 2, recovery)

```
"AGMH"  u8 version=1  [3] reserved=0
u64 count
count × [32] hash        sorted ascending, unique
[32] H(all preceding bytes)
```

- It lists every blob in the main store.
- `report.json` then also carries:
  - `"have": { "count": …, "digest": "<hex H(have.sha256)>" }`;
  - `"keep": [ <root ids> ]`, the actual kept set.

### 4.5 Online handling

**Per-site record.** The online side keeps a **site record**, which maps each fingerprint `F` it has predicted or accepted to:
- the kept set `K`;
- the volume that produces it, and that volume's base.

It also keeps every root and tree node it built, so it can always rebuild the blob set of any recorded `K`.

**State code only (tier 0):**
1. Check the check character.
2. Find the recorded fingerprints of the site whose first 80 bits match.
   - **Exactly one match:** that is the current state. Plan from it.
   - **No match:** an unknown state. Ask for tier 2. Don't plan.
   - **More than one match** (practically impossible): ask for the full fingerprint in `report.json`.

**report.json (tier 1):**
- It MUST pass strict parsing and limits.
- Its `fingerprint` MUST be a recorded fingerprint, otherwise it needs tier 2.
- Its wishlist and scan go into planning.

**Recovery (tier 2).** The online side MUST reject the whole state if any of these holds:
1. `have.sha256` is malformed, unsorted, or doesn't match `have`;
2. it contains a hash the online side cannot account for: not a leaf named by upstream metadata it has seen, nor a blob or node it exported to or built for this site. An unknown hash means corruption or an exfiltration attempt;
3. a root in `keep` is unknown or not in `have.sha256`;
4. `F` recomputed from `keep` differs from `fingerprint`.

If it passes, the online side records `F` with its `K`. The next volume's base is that `F`.
- If the have set is a superset of what `K` reaches, the offline store breaks the invariant. The next volume's `keep` makes offline GC remove the extra blobs.
- If it is a subset (missing blobs, found by `agm verify`), the next volume re-ships them, re-planned from the actual have set.

**Why the return path stays narrow:** an offline insider can only report one of the fingerprints the online side itself predicted, or trigger recovery, where unknown hashes are rejected. A short code therefore carries at most `log2(number of predicted states)` bits per round.

## 5. Bundles and volumes (online → offline)

### 5.1 Identity and chaining

- **Bundle id:** `<YYYYMMDDTHHMMZ>-<8 hex random>`, taken from the online clock at export. A bundle has `m ≥ 1` volumes, numbered `1..m`.
- **Volumes are links in a per-site chain.** Each volume has:
  - a `base` fingerprint, which must be current offline before it can apply;
  - a `result` fingerprint, which holds after it is applied.
- **Within a bundle:** `v1.base` is the state the export was planned from, and `v(k+1).base = vk.result`.
- **Across bundles:** a later bundle may start from an in-flight volume's `result` (§8).

### 5.2 Volume layout

A volume is one directory at the top level of the transfer medium. One medium may hold several volumes.

```
agm-<bundle-id>-v<k>/
  volume.json
  volume.json.sig          OpenPGP v6 detached signature over volume.json (§9)
  packs/<hex>.agmpack      named by H(file)
  git/<hex>.bundle         named by H(file)
  bootstrap/               optional (§9.4)
  README.txt               human instructions; not trusted, not parsed
```

### 5.3 `volume.json`

```json
{
  "agm": "volume/1",
  "site": "lab-a",
  "bundle": "20261208T1947Z-3f2a9c1e",
  "volume": 1,
  "volumes": 3,
  "created": "2026-12-08T19:47:50Z",
  "base": "<hex F before>",
  "result": "<hex F after>",
  "keep": ["<root id>", "…"],
  "live": { "cargo": "<root id>", "git:github.com/tokio-rs/tokio": "<root id>" },
  "packs": [ { "file": "packs/<hex>.agmpack", "sha256": "<hex>", "size": 1073741824, "blobs": 51234 } ],
  "git": [
    {
      "source": "git:github.com/tokio-rs/tokio",
      "file": "git/<hex>.bundle",
      "sha256": "<hex>",
      "size": 123456,
      "prerequisites": ["<commit id>"],
      "tips": ["<commit id>"]
    }
  ],
  "trust": [],
  "totals": { "blobs": 51234, "bytes": 987654321 }
}
```

| Field | Rules |
|---|---|
| `base`, `result` | the chain link (§5.1). `result` MUST equal F computed from `site` and `keep`. |
| `keep` | the **complete** kept set after this volume is applied: the online side decides retention. Every root that leaves the set is GC'd offline (§7.4). |
| `live` | which root of each source in `keep` becomes live. Sources not listed keep their current live root. A live root that is no longer in `keep` must be replaced by an entry here. |
| `packs`, `git` | the files in this volume |
| `trust` | key-transition statements (§9.3), usually empty |
| `totals` | figures for this volume |

**Blobs a volume must carry:**
- every blob reachable from `keep` that isn't reachable from the kept set of `base`. Blobs carried by an earlier volume of the same chain count as reachable from `base`;
- for git snapshots, git bundles whose prerequisites are tips in the `base` kept set.

**Carry volumes:** a snapshot bigger than one disk is split by **carry volumes**.
- A carry volume has `keep` unchanged (so `result = base`), only packs, and no `live` entries.
- Its blobs wait in staging until the volume that adds the root is applied.
- That later volume lists the carry volumes it depends on in an extra field, `"needs": [{"bundle": …, "volume": k}]`.

**Placement:**
- The exporter SHOULD order volumes by planner priority: wishlist, then pins, then updates, then new roots.
- A lost later volume then blocks only the lowest-priority items. Everything after it waits until it arrives.

### 5.4 Pack format (`.agmpack`)

```
"AGMP"  u8 version=1  [3] reserved=0
u64 count
count × entry:
    [32] hash
    u64  length
    u8   encoding      0 = raw (the only value in v1)
    data[length]
[32] H(all preceding bytes)
```

- Packs are written sequentially and read as a stream, with no index.
- The target size is 1 GiB. The last pack of a volume may be smaller.
- Each blob appears at most once per bundle.
- Packs are always written to `*.tmp` and renamed when complete. A re-run of `agm export` skips packs that already exist with the correct hash, so exports can resume.

## 6. Import

`agm import <path>` processes every volume directory found under `<path>`. Volumes may arrive in any order.

### 6.1 Volume checks

All of these MUST pass, otherwise the volume is rejected:

1. `volume.json` passes strict parsing, and its versions are supported;
2. `volume.json.sig` is a valid signature over the exact bytes of `volume.json`, by a trusted signer, under the policy of §9.2;
3. `site` equals the local site id;
4. `result` equals F computed from `site` and `keep`;
5. every file listed exists, with the listed size and SHA-256. Hashing a file is the corruption check, and it happens before any blob from it is used.

### 6.2 Staging

- A verified volume is copied into **staging**: its blobs, after each entry's hash is checked, and its git bundles.
- Importing a volume that is already staged or applied is a no-op.

### 6.3 Applying the chain

After staging, the importer repeatedly looks for a staged volume `V` with:
- `V.base == current F`, and
- all of `V.needs` staged.

It then **applies** `V`:

1. **Git:** `git bundle verify`, then fetch each bundle into `git/<host>/<path>.git` under `refs/agm/incoming/<bundle>/…`. Prerequisites are tips of the base kept set, so they are present by the invariant. If they are missing anyway, the store is corrupt: stop with `missing-prerequisites` and tell the operator to run `agm verify`.
2. **Blobs:** move every blob reachable from `V.keep` from staging into the main store.
3. **Completeness:** check that every root in `V.keep` is complete (§7.1). Otherwise stop with `incomplete-snapshot` and leave `V` staged.
4. **Activation:** activate the `V.live` roots (§7.3), then set `K := V.keep`, so `F := V.result`.
5. **GC:** remove main-store blobs not reachable from `K` (§7.4).
6. Repeat until no staged volume applies.

**Forks:** if several staged volumes share the same `base`, the online side produced a fork, for example after a recovery. The importer picks the one with the latest `created`; the others stay pending.

**Ordering and rollback protection:**
- A volume can only apply on top of its exact `base`. A replayed old volume therefore never applies, because its `base` is no longer current.
- A forged chain would need valid signatures.

### 6.4 Staging retention

- Staged volumes that cannot apply are kept and listed in `report.json` `pending`.
- They are dropped after a configurable time (default 90 days), or when `agm import --drop-pending` is run.

### 6.5 Error codes

`bad-signature`, `untrusted-signer`, `policy-algorithm`, `wrong-site`, `unsupported-format`, `parse-error`, `missing-file`, `file-hash-mismatch`, `pack-entry-mismatch`, `result-mismatch`, `missing-prerequisites`, `git-error`, `incomplete-snapshot`, `totals-mismatch`, `waiting-for-base`.

## 7. Activation

### 7.1 Completeness

A root `R` is **complete** when:
- every blob reachable from it is in the main store,
- its `files` and `bytes` match the totals of its tree (otherwise `totals-mismatch`), and
- for git, the conditions of §3.4 hold.

### 7.2 Explicit rollback

- `agm activate <source> <root>` makes any **kept** root of the source live. The kept set does not change, so F doesn't either.
- The next volume's `live` entries apply as usual.

### 7.3 Atomic switch

For each source to activate:
1. Build the serving tree for the root in the local store: hardlinks into the main store, plus derived indexes.
2. For git, apply `.agm-refs` to the bare repo in one transaction (`git update-ref --stdin`), and prune refs that are gone.
3. Swap the source's `live` symlink.

### 7.4 Garbage collection

- After each applied volume, remove every main-store blob not reachable from `K`, so the store invariant holds again.
- Git repositories of sources no longer in `K` are deleted.
- Unreachable git objects are pruned with `git gc --prune=now`.
- **Retention is decided online** through `keep`. That includes how many previous roots to keep for rollback and for the apt grace period.
- Any manual change to the main store outside `agm import` breaks the invariant. It requires tier-2 recovery, and `agm status` says so.

## 8. In-flight rounds

- **Chaining onto volumes in transit:** the online side may export a new bundle before it hears back about the previous one. The new bundle's `v1.base` is then the `result` of the last volume in transit.
- **Confirmation:** a state code equal to some recorded `result` confirms that every volume up to it was applied.
- **A lost volume:**
  - The code stays at an earlier fingerprint. Later volumes wait offline in staging (`waiting-for-base`).
  - The online side can resend the lost volume unchanged, since its base is still current. Once it applies, the waiting volumes apply too.
  - Or it can drop the branch and export a new chain from the reported fingerprint.
- **Retention online:** a site record entry is kept until the site reports a fingerprint that is later in the chain, or the operator prunes it.
- **Lost site record online:** the online side doesn't recognise the code, so tier-2 recovery rebuilds it. Correctness never depends on the online side's memory, only efficiency does.

## 9. Trust and keys

### 9.1 Signer

- Online, the bundle signer is an OpenPGP v6 key (RFC 9580). Its primary key is algorithm 30, **ML-DSA-65+Ed25519** (RFC 9980), and is used for signing.
- Implementation: `pgp` (rPGP) with the `pqc` feature.
- The secret key never leaves the online signing host.

### 9.2 Verification policy

- **Trust store:** `trust/signers/<fingerprint>.pgp` on the offline side.
- **Policy file:** `trust/policy.json`:

  ```json
  { "agm": "trust-policy/1", "require": [[30]] }
  ```

  `require` is a list of acceptable algorithm sets. A volume is accepted if, for at least one set, every algorithm in it has a valid signature from a trusted signer. For example, `[[30, 32]]` would require both ML-DSA-65+Ed25519 and SLH-DSA-SHAKE-128s. The algorithm a signature file declares never relaxes this policy.
- **Reference time:**
  - Verification uses the **signature creation time**, not the offline clock.
  - At that time, the key must be valid (created before it, not expired) and not revoked in the trust store.
  - If the offline clock is earlier than `volume.json.created`, `agm import` warns, because TLS leaf certificates issued offline depend on that clock.

### 9.3 Key transition

- A volume may carry `trust` entries:

  ```json
  { "action": "add" | "revoke", "cert": "<base64 OpenPGP cert or revocation>", "sig": "<base64 detached sig>" }
  ```

- `sig` is made by a **currently trusted** signer, over CJSON `{"agm":"trust-statement/1","action":…,"fingerprint":…,"site":…}`.
- Statements are applied **after** the volume's own signature has been checked against the trust store as it was *before* the volume.
- Rotation therefore takes two steps: add the new key with the old one, then revoke the old key with the new one.
- Revocation can also be done by hand: `agm trust revoke`.

### 9.4 Bootstrap

- The first medium carries a `bootstrap/` directory:
  - `agm` static binaries for the offline platforms;
  - `signer.pgp`;
  - `SHA256SUMS`, signed;
  - instructions.
- **On the offline side:**
  1. Check the hash of the `agm` binary by hand, against a value received out of band.
  2. Run `agm init --site <id>`. It creates the store, the local CA (DESIGN.md §5.1) and the trust store.
  3. Run `agm trust add bootstrap/signer.pgp`. It shows the v6 fingerprint, which the operator confirms out of band.
- **Updates of `agm`:** later versions travel as an ordinary `http`-kind source named `agm`. `agm self-update` installs a binary from that live snapshot.

## 10. Wishlist

- **Recording offline:** `agm serve` records a request that ends in 404 only if:
  - its host is a **mirrored host**, and
  - its path is one the owning source recognises.

  Requests for other hosts are never recorded.
- **Online:** each source maps a URL to a request:

| Source | URL pattern | Request |
|---|---|---|
| cargo | `static.crates.io/crates/<n>/<n>-<v>.crate`, `index.crates.io/…/<n>` | `crate n = v` / `crate n` |
| pypi | `pypi.org/simple/<p>/`, `files.pythonhosted.org/…/<file>` | `project p` / the file's project and version |
| apt | `…/pool/…/<name>_<ver>_<arch>.deb` | `package name` (in the matching dist set) |
| rustup | `static.rust-lang.org/dist/<date>/<comp>-<ver>-<target>.tar.xz` | toolchain, component, target |
| uv | python-build-standalone asset URL | Python version and triple |
| github-release | `github.com/<o>/<r>/releases/download/<t>/<a>` | repo, tag, asset |
| git | `github.com/<o>/<r>(.git)/…`, LFS batch misses | repo (and LFS oid) |

- Requests for sources already configured are planned automatically, within budget, with top priority.
- Requests that would add something new, such as a git repo not yet mirrored, are **listed for operator approval** and never auto-added.

## 11. Return-path review

### 11.1 `agm status --review`

- Shows the state code, then the content of `report.json` in human-readable form: the sources, the full wishlist and scan lists, and the import results.
- The operator approves before anything beyond the state code leaves the air gap.
- The state code reveals only which predicted state the site is in.
- `have.sha256` is not human-reviewable, but it can only contain hashes of blobs that came *from* the online side. The online side rejects anything else (§4.5).

### 11.2 Filters applied offline

- **Scanned names:** a package name is included only if it appears in the **raw upstream index the offline side already holds**: crates.io index files, PyPI pages, apt `Packages`. Internal package names therefore never leave the air gap.
- **Git URLs** from `Cargo.lock` are kept only for hosts that are mirrored, and pass a configurable allow-list.
- **File paths, hostnames of clients and user names** are never recorded.
- **Config:** `redact` lists deny patterns for URLs and names, applied last.

## 12. Serving defaults (informative)

- **`Content-Type`** comes from the file extension, unless the tree node overrides it. Examples:
  - `.json` → `application/json`
  - `.deb` → `application/vnd.debian.binary-package`
  - `.crate` → `application/x-tar`
  - PyPI `.`-entries → `text/html`
  - anything else → `application/octet-stream`
- **`ETag`** is the quoted leaf hash.
- **Conditional requests** use the ETag and `last-modified`.
- **Paths:** a URL path is percent-decoded and split on `/`. A trailing `/` selects the `.` entry.

## 13. Open points

- Whether `agm export` writes volumes straight to removable media, or to a staging directory first (both will work; the CLI ergonomics are undecided).
- Compressing pack entries (encoding `1`), if text-heavy sources turn out to dominate.
- The tier-1 report on paper: its size is bounded by the wishlist and scan limits. A printed or multi-QR encoding is not specified yet.
