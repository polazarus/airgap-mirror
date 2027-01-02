# airgap-mirror (`agm`) — Design

Status: **draft**. Decisions are listed in [§12](#12-decisions), open questions in [§13](#13-open-questions).

## 1. Goals

- Mirror parts of the internet for use in an air-gapped network:
  - package repositories: Debian, Ubuntu, crates.io, PyPI (later npm, Go, OCI, …);
  - Rust toolchains through rustup, and Python toolchains through uv (plus the `uv` binary itself);
  - Git repositories from GitHub and GitLab, with full history and Git LFS: clone/fetch plus browsing through cgit or gitweb, nothing more.
- Cross the gap **incrementally**, usually with nothing going back: sites subscribe to weekly or monthly releases of every repository. When a site needs something, a few lines on paper (or a reviewed report) go back, and the next disk carries **only what is missing**.
- On the air-gapped side, serve everything **under the original domain names over HTTPS**. Clients use their default configuration: `cargo`, `pip`, `apt` and `git clone https://github.com/...` work unchanged. apt's default sources are plain `http://`, on Debian and Ubuntu alike ([`docs/refs/apt.md`](docs/refs/apt.md) §1.3), so the apt hosts are answered on port 80 as well (decision 33).
- With a limited budget, get the best coverage: choose by popularity, follow dependencies conservatively, and support pins.
- Keep dependencies to a minimum: one Rust core does what only it can do (deciding what crosses the gap, crossing it verifiably, applying it), and does it well.
- **Lean, with open seams:** every other job (transport, scanning, signing tools, TLS termination, load balancing, serving, storage, monitoring, git browsing) sits behind a documented format or interface, so a tool that does it better, in general or in one organisation, can take it over. Deployment parameters that are unknown in advance are options with simple defaults, never requirements. Full static serving is one such seam ([`docs/proposal-roles.md`](docs/proposal-roles.md)).

### Non-goals

- Mirroring GitHub/GitLab features such as issues, PRs, CI or the API.
- Bit-exact mirroring of full archives as the default. Full mirrors remain possible but are not the target.

## 2. Overview

```
            ONLINE side                                   OFFLINE side (air-gapped)
 ┌─────────────────────────────────┐             ┌──────────────────────────────────┐
 │ agm sync    (fetch upstream)    │             │ agm import  (verify + apply)     │
 │ agm plan    (select + snapshot) │             │ agm serve   (HTTPS, all domains) │
 │ agm export  (release, seed,     │ ─volumes──▶ │ agm verify  (store invariant)    │
 │              catch-up)          │             │ agm status  (state, review)      │
 │ agm sign                        │ ◀╌╌paper╌╌╌ │   optional: state or repair      │
 │                                 │  (optional) │   lines, report.json             │
 └─────────────────────────────────┘             └──────────────────────────────────┘
```

One binary, `agm`, is used on both sides; per-role builds of it come from Cargo features, when a deployment asks for them (decision 25). [`docs/proposal-roles.md`](docs/proposal-roles.md) describes, after the principle of decision 22: full static serving and one process that imports and serves (phase 2a), and, when a deployment needs them, an issuing CA with two modes (`agm`'s own CA for small one-machine sites, an intermediate from the organisation's PKI for larger ones) and a signed replica for a server on its own machine (§11.3).

The exact formats and rules for everything that crosses the gap are specified in [`docs/protocol.md`](docs/protocol.md). This document explains the model; the protocol spec takes precedence on details.

How to run it for a given security level (one-way, paper feedback, reviewed reports, recovery, and hardening options) is in [`docs/modes.md`](docs/modes.md).

## 3. Data model

### 3.1 Blob store

- Every file is stored by its content address, keyed by **SHA-256**.
- **Hybrid storage** (the same on both sides):
  - **small blobs** (under `inline_max`, default 3 KiB) live in a **`redb` database**, `store.redb`. They are mostly roots, small index files and ref lists: millions of tiny files that would each cost an inode, a 4 KiB block, and an `fsync` and rename on write;
  - the limit is below one redb page: a value that does not fit in a 4 KiB page costs about 2.5 times its size in the file, and makes the small values inserted beside it cost 10 times theirs (measured for R25);
  - **large blobs** stay plain files, `objects/<hh>/<hex>`, streamed to clients and written by temp file, hash check and rename.
- **Metadata** is in the same database: repository state, kept roots, the missing set `M`, live pointers, staging state, histories (each with its snapshots and one entry per exported transition, whose files are rows of their own since R73) and the fetch index online.
- **Cache:** each open database has a page cache of 64 MiB by default, set with `agm --db-cache <MiB>`; redb's own default is 1 GiB per database (R29).
- **Backend seam:** the database sits behind an internal trait, `agm-core::backend`: blobs, the history document and its per-transition records, the format number, a write batch with commit, a read snapshot and space statistics. `store.rs` keeps every rule of the store and the only place the engine is named is its `redb` implementation, so a second engine need not imitate redb's tables (R33). The store root records its backend in a `backend` marker file, so a store of another engine is refused with a clear message instead of being misread, as a newer format is.
- **Staging** on the offline side is a second store of the same kind, `staging/blobs/`: small blobs wait in memory and are written in batches of up to 8 MiB, one transaction each, and a volume counts as staged only after its blobs are written.
  - Applying a transition (protocol §6.3) commits blobs, `M`, kept roots, state and the live pointer **in one transaction**, so a crash can't leave them inconsistent.
  - Thousands of small blobs share one commit and one `fsync`.
  - GC marks reachable hashes in a table and deletes the rest, rather than walking millions of directory entries.
- **Cost:** the store can't be checked with `ls` and `sha256sum`, only with `agm verify`. Backups must copy `store.redb` consistently, with `agm backup` or with `agm` stopped.
- The layout is local only. Nothing that crosses the gap changes: blobs keep their SHA-256 identity.
- **Format version:** the database records its format (`meta` table, format 1: each transition record a row of its own, its head, each of its files a row (R73), and the fetch index a table (R72)). A store of any other format is refused rather than misread. Before the first release the format stays 1 and changes in place, with no migration (decision 64): a store of an earlier build is refused and made afresh. A deployed site cannot rebuild its store from upstream, so from the first release on a format change takes a new version, with its migration.
- SHA-256 is the hash Debian, crates.io and PyPI already publish, so every blob can be checked against upstream metadata, and duplicates are stored once.

### 3.2 Snapshots

A snapshot is a coherent state of one repository (§3.3): for example a Debian suite with its updates and security pockets, a selection of crates.io, or a group of git repos. Snapshots are content-addressed like files, as a tree of hashed nodes in the same blob store (the same idea as git commits and trees).

```
root  = { repository, kind, seq, created, upstream_point, parent, tree: <sha256>, files, bytes }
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
- **Completeness:** a snapshot can go live once all its structural data (nodes, raw indexes) is in the store. Payload files removed in transit are holes, which make it partial but usable (§3.3). Import walks the tree to check this, and with several disks it waits until all have arrived.
- **Refs:** each repository has a live ref, pointing to a root hash, plus a few retained previous roots.
  - Activation is atomic: one pointer to the new root id is replaced (an atomic rename). Nothing is rebuilt.
  - Rolling back is `agm activate <repository> <id>`.
- **GC:** mark and sweep starting from the live roots, the retained roots and the pins.

What one snapshot covers, per source type (a repository has one source type):

| Source | One snapshot | Coherence point |
|---|---|---|
| apt | one dist set: its archives (base URLs such as `deb.debian.org/debian` and `deb.debian.org/debian-security`, each with the other names it is served under) and their suites: `dists/<suite>/…` (InRelease, Release, the index kinds of [`docs/refs/apt.md`](docs/refs/apt.md) §4, by-hash) + the `pool/` files shipped | `InRelease` → `Release` → index hashes all match |
| crates.io | raw sparse index files + `.crate` files shipped | db-dump or index fetch time; published crates never change, so this point is weak |
| PyPI | raw project pages (JSON) + files shipped | fetch time |
| rustup | channel manifests + their component files | each manifest with its `dist/<date>/` files |
| uv | download metadata + Python build archives + uv binaries | uv release |
| git | for each git repo of the group, its ref set (ref → commit), stored as one blob | git's commit hashes; every object the refs reach must be there (`git rev-list --objects`) |
| LFS | files referenced by LFS pointers in the git snapshot | the git ref set |

**apt grace period:** a client with stale lists may ask for `.deb`s that the new snapshot dropped. So `pool/` paths are also served from the repository's other kept roots, newest first, as long as `keep` retains them: with the default retention, the previous snapshot until the next transition (protocol §12, B27). No clock on the site, like stickiness (decision 40). Indexes always come from the live snapshot only. This is the same idea as Debian's by-hash directories.

### 3.3 State (offline → online)

**State is kept per repository.** A **repository** is the unit of mirroring, configured online: one upstream source type plus a selection, for example `crates-top5000`, `debian-bookworm` (with its updates and security pockets), or `git-rust` (a group of git repos). It is also the unit of dependency closure and budget.

**Upstreams and views** (decision 38). What is downloaded and what sites receive are configured apart. An **upstream** (`[upstream.<id>]`) is what the fetch host downloads and verifies, once: for apt, its archives, releases, components, architectures and index kinds. A repository is a **view** of one upstream (`from`): it may only narrow it (fewer releases, architectures, components, languages, index kinds; a subset mode), and everything after the plan (snapshots, history, transitions, channels, state lines) is per view, as above. `agm sync` works per upstream and fetches the union of what its views need; `agm plan` plans every view of an upstream from the same synced state. So crates.io full and its top 5,000, or Debian in full for large sites and a subset for small ones, are one download. Views are made for classes of sites, never for one site, which they would identify. A repository without `from` is its own upstream, under its own name, as before.

**Why per repository:** the online side is internet-exposed, so it must not hold an inventory of the air-gapped sites. **Even the combination of repositories a site follows identifies it**, so whole-site states, even anonymous ones, are ruled out.

- **History:** each repository has a **linear history** online: snapshot `#1`, `#2`, …, shared by every site. Nothing links repositories to each other or to a site.
  - It is a CJSON document per repository (`agm-core`) holding the snapshots with their root and reference time, and one CJSON entry per transition record for every release and seed transition: its bases, result, `keep`, `tid` and `files` (protocol §4.0).
  - Its fields come in this order (decision 43): the document `agm` (`history/1`), `repository`, `snapshots`, `transitions`; a snapshot `seq`, `root`, `created`; a record `tid`, `bases`, `result`, `keep`, `files`, a base and a file as in `volume.json` (protocol §5.3). A record's row holds it with an empty `files`, and each file is a row of its own (R73). Records stored before R75 have their fields sorted; they are read as they are, since a reader takes the fields in any order, and nothing hashes them.
  - The records are stored one per key, not as one value per repository: an export appends the transition it wrote instead of rewriting the whole history, and a reader that only wants the snapshots does not load every file list (R32, check C5). The key sorts them by result sequence number, then `tid`: two transitions that produce the same snapshot (a release and a catch-up) come back in `tid` order, not in the order they were written, and nothing depends on that order.
  - It is stored in the same `redb` transaction as the blobs of the applied transition, so a crash can't separate the two.
- **The other internal documents** are CJSON with their fields in this order (decision 43, R75); a map's keys are in byte order, and a reader takes the fields in any order:
  - `state/1`, a site's line per repository: `agm`, `repository`, `seq`, `root`, `live`, `overlay` (absent without an overlay), `keep`, `missing`, `structural_missing` (absent when empty);
  - `static-tree/1`, a served generation: `agm`, `generation`, `repositories` (a map by repository id of `root`, `overlay`);
  - `releases/1`, a channel's releases: `agm`, `channel`, `releases`, each `n`, `created`, `bundle`, `snapshots` (a map by repository id of `seq`, `root`);
  - `retired/1`: `agm`, `snapshots`, each `repository`, `seq`, `root`, `created`;
  - `cargo-names/1`: `agm`, `repository`, `sha256`, `size`, `crates`, `read_at`, `popularity` (`sha256`, `size`, `left_out`; absent without a list);
  - `trust-statements/1`, the online list of protocol §9.3 statements: `agm`, `statements`, each as a volume's `trust` list holds it.
- **Transitions:** a volume carries **transitions**, each moving one repository to snapshot `#b` from one or several allowed bases `#a`. A transition holds every blob that at least one allowed base lacks, plus the roots to keep (retention is decided online). Any site at an allowed base can apply it, so one set of disks serves every site.
- **Subscriptions:** each site chooses offline which repositories it imports. Its name exists only offline.
- **Store invariant:** the offline store holds exactly what the kept roots of its subscribed repositories reach, minus holes.

**Usually nothing goes back: channels.** Most sites are **subscribers** to a feedback-free channel, for example weekly or monthly updates of all mirrored repositories:
- **Releases:** at each tick, the online side publishes a **release**, the latest snapshot of every repository. It's global, so it says nothing about any site.
- **Release volumes** carry one transition per repository. It applies from any of the last few releases (`overlap`), so a subscriber that missed some still applies the newest directly.
- **Seed volumes** (full transitions from nothing) appear periodically, e.g. quarterly. They're for new sites and for sites that missed more than the overlap.
- **Shared snapshots:** weekly and monthly channels share snapshots. A monthly release is the weekly release at the month boundary.
- **Subscribers** receive every volume of their channel and import only the repositories they subscribe to. Nothing ever goes back; wishlists and repairs need the feedback mode below.

**Feedback mode.** When a site wants something (wishlist, repair), or is behind and doesn't want to wait for a seed, it sends **state lines** on paper, only for the repositories concerned:

```
crates-top5000 41-QK
```

Each line is the repository, the snapshot number and a two-character check bound to the exact root. The online side answers with a **catch-up transition** straight from `#41` to the latest. An operator may use one sheet per repository, so not even the combination travels together.

| Tier | What goes back | Device? | When |
|---|---|---|---|
| — | nothing | — | channel subscribers |
| 0 | state lines, optionally repair lines | no, paper | a site is behind, or wants a repair |
| 1 | `report.json`: wishlist, lockfile scan, repairs, import errors | yes: outbound media, write-once preferably | when the offline side wants something |
| 2 | a have list for one repository, plus the report | yes | recovery, when a state is older than the history |

- **Online memory:** per-repository histories only: snapshot roots, and the release and seed transitions with their file lists (180 days by default). Catch-ups aren't kept, since their base would show that some site was at that snapshot. Everything a site sends (state lines, reports, repairs, have lists) is used for one planning run, then deleted. Volume compositions, i.e. which repositories travelled together, are not kept either.
- **Wishes are shared:** a requested package is added to the shared repository, so every subscribing site gets it. A per-site addition would bring back site state online.
- **Matching on hashes:** upstream metadata carries a SHA-256 for every file (crates.io `cksum`, PyPI `sha256`, Debian `SHA256`, rustup manifests, LFS oids), so "is this version offline?" is a set lookup against a snapshot's kept roots.
- **Narrow return path:** a state line can only name a snapshot of a shared history, and in recovery unknown hashes are rejected. Very little can leak out.
- **Lost volumes and expired history** only cost efficiency, never correctness:
  - a lost volume blocks only the repositories it carried, until any copy of it, a later release within the overlap, a seed, or a catch-up arrives;
  - a state older than the history needs a seed, recovery for that repository, or a full resend from `#0`.

**Holes: files removed in transit.** An antivirus or security-policy station on the way may delete or alter files. Snapshots then go live **partially**:
- **Transfer layout:** packages and other payload travel as **one archive entry per blob, under their original name**, inside standard **ZIP** (default) or **tar** archives of about 1 GiB. The archive is only a transport layer:
  - a scanner may pass it whole, delete entries inside it, or extract it, delete files and repack it, or leave it extracted;
  - the importer finds each file by its logical path in whatever arrives, and checks it against the signed list of hashes.

  The small structural set (roots, tree nodes, raw indexes) travels in separate archives of the same kind. It is authenticated through the signed roots, not by archive bytes.
- **Compression** is decided per entry, so already-compressed blobs cost no CPU. Entries that are already compressed (detected by magic bytes) are stored. Others are sampled and deflated at a fast level only if they shrink.
- **What is required:** structural data. If it is missing, the volume waits until an intact copy is imported.
- **What may be missing:** payload files. The offline side records them in a **missing set** and still activates the snapshot.
  - A missing file answers `410 Gone`.
  - The filtered cargo/PyPI indexes hide it and every version that depended on it, so resolvers only see installable versions.
  - apt keeps its upstream index. Everything works except the removed packages and what needs them; `agm holes --affected` lists those packages.
  - rustup keeps its channel manifests. `agm holes --affected` lists the toolchains, components, targets and installers that a hole breaks (F4).
- **Holes are offline knowledge.** They don't change snapshot numbers, so state lines still match and transitions still apply.
  - The online side assumes everything reachable from the kept roots is present, so it never resends a removed file on its own.
- **Repairs (optional):** when the offline side wants alternatives for packages whose dependencies were removed, or a retry of a false positive, it sends a short **repair list**. On paper that's repository, snapshot number, request letter, file indices and a check, e.g. `crates-top5000 42 7KQ2M9XA A: 118, 4021-4023 /K7`, where `7KQ2M9XA` identifies the transition. The online side uses it for one plan and forgets it.
- **Covert channel:** choosing which files to name could leak a few bits per file, so repairs are optional, capped, flagged when unusual, and reviewed on both sides.

Details: [`docs/protocol.md`](docs/protocol.md) §4–§8.

### 3.4 Volumes (online → offline)

A volume carries **transitions** for any number of repositories: for each, every blob a site at the base snapshot lacks, plus the roots to keep, signed.

- **No diff format:** a subtree that didn't change keeps its hash, and the base snapshot already reaches it. So only the changed files and the nodes above them are sent.
- **Git is the exception:** its objects travel as `git bundle` files, made incrementally from the tips in the base snapshot.
- **Self-contained:** each volume (a disk may hold several) can be checked and imported on its own. A snapshot goes live only when everything it references has arrived.
- **Transport archives:** blobs travel in standard ZIP archives of about 1 GiB, one entry per blob, so copying to removable media stays fast and can resume. A scanner on the way can still remove single files (see §3.3).
- **Rollback protection:** a transition applies only on top of one of its allowed base snapshots, and anything not newer than the current one is ignored. A replayed old volume can't roll a repository back.
- **Three kinds of export:** channel releases and seeds (feedback-free, the same disks for every site), and catch-ups (feedback mode, straight from a reported snapshot to the latest).
- **The online side streams from its store:** given the base snapshot and upstream metadata, it computes what is missing and writes it straight to the disk.

See [`docs/protocol.md`](docs/protocol.md) §5–§8 for the volume layout, transitions, import, activation and in-flight rounds.

### 3.5 Online store

The online side uses the same sha256-named blob store as the offline side.

- **Downloads:** each file is streamed to `tmp/`, hashed on the fly, then stored (§3.1): renamed into `objects/<hh>/<hex>`, or inserted into the database if small. Interrupted downloads resume with HTTP `Range`, sending as `If-Range` the strong `ETag` (or `Last-Modified`) of the response that started them, so a file that changed upstream in between is fetched again whole, never spliced. A download whose server gave no such validator starts over.
- **Skip what is known:** when upstream metadata gives the SHA-256 in advance (crates.io `cksum`, PyPI `sha256`, Debian `SHA256`, rustup manifests, LFS oids), a blob already in the store is never downloaded again, whatever its URL or site. Done for apt indexes, `.crate` files and F3 rustup metadata/components/installers: rustup checks the recorded and actual stored size as well as the expected hash before reusing a blob.
- **Two phases** (B23). A sync reads every upstream's metadata first: signatures, indexes, closures, and so every view's list of data files and the bytes still missing, de-duplicated across views and upstreams. It checks those bytes against the free space before any large download, then fetches the data: the subset views' files first, then the full views', each view's selection written as soon as its own files are in, so small sites are served early whatever the size of the full views. Upstream may republish between the phases (Debian, several times a day) and drop a file its old index lists: a `404` on a listed file fails that view only, as "upstream moved", keeps its previous selection, and the next sync reads fresh indexes. A public mirror fetches `pool/` before `dists/` so that its live clients never see an index naming a missing file; a snapshot only goes live whole, so `agm` needs no such order. Done for cargo and `http` (B23): the data order is the subset views, then the full ones (`http` repositories among them), each in the order `agm.toml` declares them. A cargo index gives no `.crate` size, so an explicit view's space check counts files only; a popularity or full view takes each `.crate`'s size from the crates.io dump and is refused before the data phase if they do not fit (E6, E7), while a version published after the dump has no size there and counts as a file of unknown size. It refuses on bytes from B6, where `Packages` gives each `pool/` file's `Size`: a full `trixie` with its security pocket (main, amd64) is 147.9 GB to fetch, so a store with less is refused before its first `.deb` (`docs/refs/apt.md` §4.9). apt's data phase is the `pool/` files (B6), fetched straight into the store, never copied: a downloaded file is moved there. A full view that keeps `sources` adds every file its `Sources` lists, by `Directory` and `Checksums-Sha256` (B26): 107.0 GB more for Debian, 254.8 GB in all.
- **Concurrent fetches** (B25). The metadata phase is many small files: a few dozen indexes per apt suite, and one sparse-index file per crate of a cargo closure, so a request's round trip outweighs its bytes, and fetching them one at a time is the cost. Indexes of every suite are asked at once once their `InRelease` is verified, and a cargo closure a level at a time; at most `fetch_concurrency` requests per host (default 8), over connections kept alive per host. Output does not depend on the order requests finish: results go into sorted maps and the store by content, so determinism holds (decision 15). Done (B25): the sync code stays blocking; a batch of URLs is split by host, and each host gets up to `fetch_concurrency` threads, each with its own fork of the client (its own runtime and connections). apt asks every suite's `InRelease` and `Release` at once, then each `Release.gpg` beside a `Release` served, then the first listed variant of every index not in the store, one URL per published hash, so the same index under two archives is still downloaded once; a variant that is `404` is followed by the next one as before. Cargo asks each round of its closure at once, and since R66 a view's missing `.crate` files as one batch. Nothing is asked that the sequential sync would not ask, except `Release.gpg` beside a `Release` that turns out not to be `InRelease`'s text. A limit of 1 writes the same fetch index, selections and snapshot (the B25 test). B6 fetches `pool/` through the same batches. R61 replaced the threads and forks by one async engine (decision 39), `agm-fetch`: one tokio runtime for the whole sync, one client on it that keeps its connections per host from one request to the next, and two limits, `fetch_concurrency` per host and 64 requests over all hosts, each a semaphore that lives as long as the engine. A batch starts its jobs a host at a time in turn, no more than may be in flight, so a batch of a whole suite's `pool/` holds few at once, and returns the results in the order of the jobs, whatever order the responses came in. A body is hashed as it streams into its partial file and a mismatch is never stored; putting a finished file in the store blocks (redb, a rename), so it is done on a writer thread while the other requests go on. An `http` repository's URLs are now one batch too. Since R59 the kinds' sync is async too: a whole sync is one future on the engine's runtime, the kinds await its batches, and one writer thread serves the sync; the crates.io dump's body is read on the runtime and handed in chunks to its parser, which blocks, on a thread of its own. On the shrunk suite (B11, the fake upstream, so the overhead alone), the sync went from 34.8 s to 26.1 s, and to 24.4 s with R59 (2026-12-17).
- **Check on arrival:** a download whose hash differs from the upstream metadata is rejected and never stored. apt's `pool/` files are checked against the SHA-256 of `Packages` (B6), cargo's `.crate` files against the index `cksum` (R68); one that differs fails its view, which keeps its previous selection.
- **Fetch index:** a table mapping URL → hash, size, ETag and Last-Modified, per upstream (or per `http` repository). It serves two purposes:
  - conditional revalidation of indexes and other mutable URLs;
  - naming the hash of files without upstream hashes (generic URLs, release assets), which lets recovery states be checked (protocol §4.5).

  Since R72 it is a table of the online store, `fetch_index`, keyed by upstream and URL, each entry a small CJSON object (`sha256`, `size`, then `etag` and `last_modified` when there are). A sync reads the entries it asks about, keeps those it changed, and writes them back after each phase and every 4,096 `.crate` files, skipping one equal to what the table has; a full cargo index of millions of URLs is never held. Before, it was one `fetch-index/1` document per upstream, read whole at the start of a sync and written whole after each phase (86 MB for the 1-in-10 sample, about 0.9 GB for the registry). Store format 3 added the table; the move of the old documents into it went with R84 (decision 64). `agm debug fetch-index <upstream>` prints it as CJSON lines (`url`, `sha256`, `size`, then the validators), and an `http` snapshot's upstream point is the hash of those lines. An entry and its blob go in separate transactions, as before, the entry after its blob: a crash between them leaves a blob no entry names, which the next sync finds by its hash or GC removes.
- **Selection and ages documents:** what a sync chose, for `agm plan`, in the online directory, as CJSON with each object's fields in the order given here (decision 43). They are serde types, written as they go and read from a buffered file, so neither their text nor a tree of it is ever whole (R71):
  - `cargo-selection/1`: `agm`, `repository`, `index` (the crates whose index files the closure read), `crates`, each version as `name`, `version`, `cksum`, `age` and `new_age` when that plan has it (decision 40), `locked` only when true; sorted by name and version. Another format is refused (decision 64).
  - `cargo-ages/1`: `agm`, `repository`, `root` (the live snapshot the ages are of), `crates`, each as `name`, `version`, `age`, `locked` only when true; sorted by name and version.
  - `apt-selection/1`: `agm`, `repository`, `upstream`, `mode`, `versions` with `newest`, `keyring` (`sha256`, `size`), `suites`, each as `archive`, `suite`, `release` when configured, `files` and `pool`, each file as `path`, `sha256`, `size`; suites sorted by archive and suite. Its hash is the snapshot's upstream point.
  - `rustup-selection/1` (F3, online-only and never a gap-crossing format): `agm`, `repository`, `upstream_point`, `leaves`, `online_inputs`; each leaf has actual `url`, `path`, `sha256`, `size`, and each online input actual `url`, `sha256`, `size`. Its point is `rustup <64hex>` over those canonical resolved records. It is bounded to 64 MiB, 1,000,000 leaves and 16 online inputs. The fetch index is only its revalidation cache: sync saves the index first and atomically renames the selection last, and planning reads only the selection (§9.2).

  - `pypi-selection/1` (H4, H16, online-only, never a gap-crossing format): `agm`, `repository`, `upstream_point`, `conflicts` (what an input or pin names that `drop` removes), `cut` and `new_cut` (the roots each plan cut, each `name` and `reason`, `does-not-fit` or `unresolved`), `projects`, each `name` and the `serial` its page had, every page read, those read only to plan among them, `versions`, each `name`, `version`, `bytes` (its files', by its page's sizes), `age` and `why` when the plan that makes no new snapshot has it, `new_age` and `new_why` when the one that makes one has it, `locked` only when true, sorted by name and version, `now_only` and `new_only` (the paths of the leaves only that plan serves, sorted), `leaves`, each `url`, `path`, `sha256`, `size` as rustup's, only what a plan serves (each chosen version's files, `.metadata` files and JSON API page, and its project's page, H17), and `online_inputs`, the root and, for popularity roots, the list.
  - `pypi-ages/1` (H16): `agm`, `repository`, `root` (the live snapshot the ages are of), `versions`, each `name`, `version`, `age`, `locked` only when true; sorted by name and version. A simple page's leaf records the URL it was asked at, with `?format=`, and the path without it. Its point is `pypi <64hex>` over the leaves and the root. It is bounded to 64 MiB and 1,000,000 leaves, written after the fetch index and renamed whole, and GC roots what it names.
  - `uv-selection/1` (H8, online-only, never a gap-crossing format): `agm`, `repository`, `upstream_point`, `versions`, the uv releases chosen with the `latest` one marked, `leaves`, each `url`, `path`, `sha256`, `size` as rustup's, `online_inputs`, the list of each release, and `cache`, the GitHub API answers kept with their ETags as a `github-release` selection keeps them. A leaf's path is its `github.com` path, the build's `%2B` decoded; the snapshot adds the `releases.astral.sh` and `astral.sh` names. Its point is `uv <64hex>` over the versions, leaves and online inputs. Bounded to 64 MiB and 1,000,000 leaves, written after the fetch index and renamed whole; GC roots what it names.

  An optional field present as `null` is refused, as is `locked: false`.
- **Snapshots and export:** tree nodes and roots are built as blobs in the same store. Export reads archive entries straight from the store, taking logical paths from the trees.
- **No eviction, only GC of history.** There are several offline sites. A new site needs every current blob, a site that falls behind needs older ones, and upstream may delete or change files. So a blob is never dropped just because it was delivered. GC removes only **payload** blobs unreachable from:

  ```
  ⋃ over repositories (kept roots of the snapshots in its history window)
  ∪ the latest snapshot of each repository
  ```

  - **No sites online:** the online side keeps no site state (§3.3), so nothing is pinned by a silent site. Once a snapshot leaves its repository's history window, a site still at it goes through recovery or a full resend.
  - **Sizing:** the online disk holds every configured repository, plus its history window.
  - **Pass-through (opt-in, per item):** one-off huge items, such as a large LFS dataset for one site, can stream from upstream straight to the transfer disk without being stored. Resending them then means re-fetching.
  - **Scrub:** blobs kept for years can rot. `agm verify --online` re-hashes the store periodically and re-fetches corrupted blobs while upstream still has them. For `http`, that is a blob a fetch index still names: a URL serves only its latest version. When the URL serves other bytes now, the fetch index follows it and the damage is reported; older bodies and tree nodes come back from a backup.
  - **Structural blobs are kept longer:** roots, tree nodes, raw indexes and the fetch index are small and global, not site state. They stay for `metadata_retention` (default 3 years), past the history window, because recovery (protocol §4.5) validates hashes against them. A snapshot leaving its history is listed in `retired.json` in the online directory until then.
  - **GC:** `agm gc --online <dir>` applies the retention, then removes every blob outside the set above. The latest snapshot of a repository, the snapshots the last `overlap` releases of a channel name (the next release's bases), and the bodies the fetch indexes name always stay. For rustup, GC instead roots every leaf and online input of the authoritative selection planning would use, including the old selection left by a crash before its replacement; a newer fetch index alone roots nothing. An unreadable rustup selection, root or node stops GC before anything is removed. Online verify likewise repairs rustup only from that selection's exact URL/hash/size, not from a newer index (§9.2).
- **Chains of states, not of sites:** a volume applies to any site in its base state. Sites kept in step can be given copies of the same disks; sites in different states get separate exports from the shared store.
- **Exception:** git mirrors are bare repos, with branches and tags only (decision 56). LFS objects are ordinary blobs.

## 4. Trust and integrity

- **Upstream content is served byte-identical.** Where upstream signs (apt's `InRelease`), clients check that signature end to end.
- **Hashes catch corruption.** Every blob is checked against its SHA-256, and every node against the hash its parent records.
- **Hashes don't catch forgery.** Someone with access to the disk in transit could build their own files, nodes and roots with consistent hashes. Most upstream content has no signature to fall back on: the crates.io index, PyPI pages, git refs, LFS, release assets, generic URLs, and in practice rustup (it only checks a `.sha256` file from the same server). And the mirror serves all of it under real domains, with a CA that every offline client trusts.
- **So the snapshot roots are authenticated:**
  - **By default:** a detached **OpenPGP v6 signature** (RFC 9580) over each volume's `volume.json`. It uses the post-quantum hybrid **ML-DSA-65+Ed25519** (algorithm 30, RFC 9980), which is valid only if both halves verify.
    - The online side holds the secret key. The offline side gets the certificate on the first disk and confirms its v6 fingerprint (a SHA-256) by hand.
    - **Anyone can verify a bundle without `agm`,** using any tool that supports RFC 9980, for example a current Sequoia `sqv`:
      `sqv --keyring agm-signer.pgp volume.json.sig volume.json`.
    - **Library:** `pgp` (rPGP) 0.23 (≥ 0.22 before R90) with only the `pqc` feature: pure Rust, built on RustCrypto `ml-dsa` / `slh-dsa`.
    - **Tested 2026-12-08:** rPGP 0.22.0 made a v6 ML-DSA-65+Ed25519 key and signature (3.4 KB signature, 8.9 KB certificate, ~4 ms to sign).
      - Sequoia 2.6.0 (pure-Rust backend) verified it and rejected a tampered file.
      - Debian 13's packaged `sqv` 1.3 (Sequoia 2.0, Nettle) is too old to know algorithm 30. GnuPG can't import v6 keys at all.
    - **Optional:** a second signature with SLH-DSA-SHAKE-128s (hash-based only) in the same `.sig` file, required by `agm` when the trust policy lists algorithm 32 (protocol §9.2). Third-party tools such as `sqv` count signers, not algorithms.
  - **Optional, no keys:** an operator confirms a short digest of `volume.json`, written on paper on the online side, before import.
- **Not covered by a single host:** a compromised online machine signs whatever it fetched; the signature authenticates the channel, not upstream. Hardening, specified in protocol §9.2–§9.5 and `docs/modes.md` §3:
  - **split hosts:** an internet-connected fetch host, and offline sign hosts that rebuild the selection and transitions from raw inputs, check upstream signatures, refuse extra blobs, and write the volumes themselves;
  - **independent fetches** over a second network path, for sources without upstream signatures;
  - **several signers:** a trust policy with groups and quorums (e.g. two distinct signers), applied to trust changes too.
- **The returned state is not signed.** The online side rejects unknown hashes (§3.3), so a tampered state can only make the next export larger or smaller.
- **Check C1 (2026-12-10): rPGP's security status is acceptable.**
  - `docs/SECURITY_STATUS.md` lists two independent audits (2019 for Delta Chat, 2024 by Radically Open Security) plus an ETH security analysis. The 2024 audit's two findings (panics on malformed input, CVE-2024-53856; resource exhaustion, CVE-2024-53857) are fixed in the versions we use.
  - The one open known issue is the `rsa` crate's exposure to the Marvin timing attack. It concerns RSA keys only; `agm` uses ML-DSA-65+Ed25519 exclusively, and the trust policy accepts no RSA or SHA-1 signatures (protocol §9.2).
  - `cargo deny check advisories` is clean on the workspace. The `ml-dsa` advisory is ignored once, as planned, and is unmatched until `pgp` becomes a dependency; re-run the check when `agm-sign` lands.
  - Consequence for the code: verification is bounded like every other read from transfer media (a maximum signature and key size, no unbounded parsing), since a signature file arrives from the same disks as the payload.
  - **2026-12-10, once `agm-sign` existed:** `cargo deny check advisories` reports four advisories in rPGP 0.22's crypto stack, and no fixed rPGP release exists. Each is ignored in `deny.toml` with its reason, and the reasoning is:
    - RUSTSEC-2023-0071 (`rsa`, Marvin) and RUSTSEC-2026-0387 (`crypto-bigint`, constant-time ops): both are timing leaks of **secret** RSA operands (private-key operations). `agm` holds no RSA private key: it makes algorithm-30 keys and signatures only, and its trust policy accepts nothing else for volumes (`PolicyNotMet`). RSA appears only to **verify** upstream signatures on the sign host (Debian `InRelease`, rustup `.asc`; check C4), where every operand is public, so neither leak applies.
    - RUSTSEC-2025-0144 (`ml-dsa`, timing in decomposition): decomposition runs only when **signing**, on the sign host, over `volume.json` that `agm` built itself. Verifying an untrusted volume does not exercise it, so an attacker watching the air gap gains nothing from it.
    - RUSTSEC-2026-0620 (`curve25519-dalek`, AVX-512 arithmetic): only builds with the non-default AVX-512 backend (`--cfg curve25519_dalek_backend=\"unstable_avx512\"`, nightly) are affected. `agm` builds on stable with the default backend.
    - Revisit all four when rPGP 0.23 lands; that is the trigger to re-run C1. Recorded as an open question in §13.
  - **C1 again (2026-12-24, R90), on rPGP 0.23.1:** its `docs/SECURITY_STATUS.md` is unchanged in substance (the same three reviews; the `rsa` crate's Marvin exposure listed as tracked). Its crypto stack moved to `rsa` 0.10, `crypto-bigint` 0.7, `ml-dsa` 0.1.3 and `curve25519-dalek` 5, and `cargo deny check advisories` no longer meets any of the four advisories: `deny.toml` ignores none. The upgrade changed one thing in `agm`: the random generator is passed by reference, from `rand` 0.10 (`rand::rng()`), the `rand_core` rPGP 0.23 takes. The signature tests and golden vectors pass, and `sqv` 1.6 verifies `agm`'s signatures.
- **Key rotation, bootstrap and verification time** are specified in [`docs/protocol.md`](docs/protocol.md) §9.
- **Derived files are generated offline.** The filtered indexes (§7) are computed by the offline side from the raw upstream indexes in its own store.

## 5. Serving on the air-gapped side

### 5.1 PKI

- Built in, using `rcgen`.
- The root CA is **generated on the offline side and its key never leaves it**.
- The server picks a leaf certificate per hostname from the TLS SNI field, using rustls `ResolvesServerCert`. Leaf certificates are issued on demand and cached.
- Optional: put **name constraints** on the CA, limiting it to the mirrored domains, so a leaked key can't impersonate anything else. The cost is that adding a new domain then needs an intermediate certificate.
- `agm` generates client trust setup: `update-ca-certificates`, `CARGO_HTTP_CAINFO`, `PIP_CERT` / `REQUESTS_CA_BUNDLE`, `NODE_EXTRA_CA_CERTS`, the Java keystore, and so on. The site's setup page (decision 34, R52) serves the CA, its fingerprint, `trust-setup.txt` and each repository's client files from `/.agm/` on every served name and at `/` on any name the site does not serve.

### 5.2 DNS

Both modes are supported, chosen per site:

- **Built in** (when a deployment asks for it, decision 26): `agm serve --dns` runs a small authoritative DNS responder. It answers mirrored domains with the mirror's address and refuses everything else.
- **External:** `agm serve --print-dns <hosts|dnsmasq|unbound|bind> --address <ip>` emits a hosts file and dnsmasq/unbound/BIND snippets for an existing DNS server. Only names that are DNS host names are written, so a tree entry can never inject resolver configuration.

The usual setup is one Linux mirror host serving a LAN, but nothing assumes a single host. The served tree is plain files plus one binary.

### 5.3 HTTP

- **Everything is served straight from the sha256-named blob store.** There is no tree of files laid out by path.
  - For each request, the server walks the live snapshot's tree nodes, `host → path segments → leaf hash`, and streams the blob from the database or `objects/<hh>/<hex>`.
  - The setup page (decision 34, R52) is the exception in memory: generated deterministically from the live snapshot trees, their roots and the site CA when the site is opened, and answered from memory under `/.agm/` on every served name and at `/` on an unserved name; `agm static` writes the same bytes into its generation.
  - Hot nodes are cached in memory (`agm_serve::NodeCache`, 256 MiB of encoded nodes by default, shared by all repositories; R36 sized it), and a walk is a few binary searches.
  - The hash is the `ETag`. Files are streamed from the store; zero-copy `sendfile` isn't possible through rustls (kTLS could add it later).
- **Derived files** (filtered cargo/PyPI indexes, re-signed apt indexes) are sha256-named blobs too, in the local store. Each repository has an **overlay tree** in the same node format, checked before the upstream snapshot.
  - Under the paths a source declares **filtered** (the cargo index, PyPI simple and JSON pages), only the overlay answers. The raw upstream index is never served there, even for a path the overlay lacks.
- **Consequences:**
  - activation and rollback are a pointer swap;
  - files in the missing set answer `410 Gone`;
  - the apt grace period is a lookup in a retained root;
  - the store and the served data never need to share a filesystem.
- **Exceptions:** git uses real bare repos, as `git http-backend` needs them. TLS material and configuration are plain local files.
- One HTTPS server, virtual-hosted by SNI and `Host`. Rust handlers cover what blob lookups can't:
  - git smart HTTP (§8);
  - the forges' raw file URLs (§8.1);
  - the Git LFS batch API (§8.3);
  - building overlay trees (filtered indexes) at activation, before the switch;
  - logging 404s into the wishlist.
- HTTP/2 is enabled; it helps cargo's sparse protocol, which makes many small requests.

## 6. Selection: the planner (`agm-plan`)

The planner is a **deterministic** pure function. A sign host must be able to rerun it and get the same snapshot, byte for byte (protocol §9.5):

```
plan(upstream metadata, popularity data, previous snapshot, this run's requests, config, whether this run makes a new snapshot)
    -> next snapshot of one repository + report
```

- It never sees site state. "This run's requests" are wishlists, scans and repairs from feedback mode, used once (protocol §4.5).
- `agm plan --dry-run`: a report per cargo or `pypi` repository with sizes, what was chosen, and what was cut and why.
- `agm plan --explain <pkg>`: why one package is in or out; lockfile entries say `locked`, a full cargo view's selected versions say `full`.
- Both plan again from what the last sync read (for cargo: the index files its selection names, the popularity list, the lockfiles and the live snapshot's ages), say whether the next `agm plan` makes a new snapshot, and report that plan; they record nothing (E6). A full cargo view's report is its selection document plus the dump's sizes, not a planner run (E7). A `pypi` view's report reads the two plans its last sync recorded (H16, §6.3), not planning again: when either is the live snapshot, which it is once `agm plan` recorded one, the next plan is unchanged and that plan is reported with the live ages; otherwise the second, a new snapshot.
- The planner reads no clock: `new_snapshot` says whether this run makes a new snapshot, and aging follows from it (§6.3, decision 40); the caller's reference time only stamps the snapshot it records.
- **A popularity view's roots** (E6): the top N of each ranking of the popularity list (by downloads, then by name), less the crates `exclude` matches, each worth its recent downloads plus one. Its policy's versions are followed from the root's own index file, and the sizes and recent downloads of every version come from the list, since the index gives neither.
- **PyPI's popularity view** (H10): a `pypi` repository with `roots` takes the top N of `top-pypi-packages.min.json` (§6.1: the 15,000 most downloaded projects over 30 days, monthly, `docs/refs/pypi.md` §2), less the projects `exclude` matches and those PyPI's root does not list, each worth its downloads plus one. The list is an online input of the selection, fetched with its validators at each sync. A root's versions are those with a file some target installs, not yanked, newest first, cut by its policy: `latest`, `latest-n`, or `latest-per-major` (the default, `max = 2`), whose line is Cargo's rule on the release segment (a CalVer project has a line a year). `cover-recent` is refused: the list has no per-version downloads. A root's closure is H5's closure (§7.3) of `<project>==<version>` for each of those versions, so a root and a pin follow the same rule; its cost is the bytes, by the page's sizes (PEP 700), of the files that closure selects (each version's files that fit a target, and its sdists) and nothing selected yet holds: a file is counted once, whatever versions, targets and roots share it. The files of the exact inputs and of the pins' closure are selected first, and count against the budget. The loop of §6.2 then takes roots by score per marginal cost, all or nothing, ties by the higher score then rank (`agm_plan::greedy`); a root that does not fit is cut, and the sync's notes say how many were taken, cut (by name) and without a version a target installs, and the bytes. The sync reads the pages of every root and the metadata of every version their closures reach, in H5's rounds, before the budget decides. Stickiness, `drop`, `--dry-run` and `--explain` as cargo's (H16, §6.3). What was read only to plan, the pages of a cut root and the metadata files of a version no plan chooses or of one gone from the snapshot, is no leaf, so it never travels beyond the budget; the fetch index and the store keep it, and the next sync reads it again without asking while its project's serial stays (H17).

### 6.1 Roots by popularity

| Ecosystem | Popularity source | Per-version downloads |
|---|---|---|
| crates.io | Daily `db-dump.tar.gz`: all-time, recent (90-day) and per-version downloads | yes |
| PyPI | top-pypi-packages monthly list (30 days); BigQuery public dataset if available | BigQuery only |
| Debian | popcon (`by_inst`, `by_vote`), `Priority`, tasks | n/a (one version per suite) |
| Ubuntu | `main` component and seeds; Debian popcon as a stand-in for `universe` (Ubuntu popcon is dead) | n/a |
| Git | source repos of mirrored packages (`repository`, `project_urls`), plus an explicit list | n/a |

**Version policy per root:** `latest`, `latest-per-major`, `latest-n`, or `cover-recent = <fraction>`. The last one keeps the newest versions until they account for the given share of recent downloads, the fewest needed.

- **A "major" is a compatibility line**, as the ecosystem defines it. For Cargo that is the major version, `0.<minor>` for 0.x, and `0.0.<patch>` for 0.0.x: `rand` 0.8 and 0.9 are two lines, as `syn` 1 and 2 are.
- **`max = M`** bounds `latest-per-major` to the M newest lines, and `cover-recent` to M versions. Unbounded, `latest-per-major` keeps every line ever published.
- **Defaults (decision 42):** a root someone named keeps `latest-per-major` with `max = 2` (`VersionPolicy::NAMED`); a popularity view takes the top 5,000 by recent downloads (`DEFAULT_TOP`), each with `cover-recent` at 80 % and `max = 4` (`VersionPolicy::POPULAR`). Measured beside the others in §11.3.
- Whatever the policy, the closure adds, for each requirement, the newest matching version, so older lines still needed by dependents come in anyway (`latest` already gives 1.7 versions per crate in the top 5,000).

### 6.2 Budget: greedy by marginal cost

```
selected   = pins ∪ lockfile entries ∪ this run's requests ∪ sticky(previous snapshot)
selected   = closure(selected)                                               # mandatory
candidates = ranked roots with score (for cargo, recent downloads plus one; §6.1)
loop:
    for each candidate: cost = size(closure(candidate) − selected)          # marginal
    take the best score / cost that still fits
    selected ∪= closure(candidate)                                          # all or nothing
```

Dependencies are shared, so marginal cost falls as the set grows. A root whose closure doesn't fit is skipped whole, never added partly.

**At the scale of the whole registry (E10).** A popularity view has tens of thousands of roots, and with optional dependencies followed a closure runs to thousands of versions. So `plan` works on a numbered graph, built once per run:

- every version of the registry gets a `u32`, in name then version order, so the numbering depends only on the input;
- a dependency is resolved once per distinct name and requirement, and a version's edges only when it is first reached;
- whether a version is **alive** (every required dependency resolves, transitively, §7.3) does not depend on where it is reached from, so it is settled once: an expansion reaches everything new from a seed, through optional edges too, marks the versions with a failing required edge dead, and spreads that back along required edges. What an earlier expansion reached is settled already and none of its edges lead into the new versions, so one backward pass suffices;
- a closure is then plain reachability through alive versions (an optional edge to a dead or missing one is left out, §7.3), kept as a sorted `Vec<u32>`, one per root;
- the budget loop keeps, per candidate, its closure, how much of it is unselected and what that costs; the selection is a bitset over numbers, and a list per number of the candidates that hold it says which ones a take touches. A candidate is pushed again once per take, however many of its versions the take covered.

The straightforward closure stays in the tests as the reference the graph is checked against, on random graphs with cycles, optional, missing, yanked and dropped dependencies.

- **One budget per repository:** the size of one snapshot. Mandatory entries may exceed it; the budget applies to roots.
- **No transfer budget:** a transition always carries everything its result needs, since cutting it per disk would leave sites with different contents and bring back site state. A transition bigger than one medium is split across volumes (carry transitions, protocol §5.3), filled in priority order: requests, pins and lockfiles, updates (security fixes), new roots.

### 6.3 Stability

Sites without feedback can't say what they use, so the selection must not churn: a package that falls out of the top 5000 shouldn't vanish from every site the next week.

- **Sticky selection, by snapshot count** (decision 40): a version in the previous snapshot stays selected, with its closure, until `stick` snapshots of the repository (default 26) have not chosen it. Each selected version carries the number of snapshots since it was last chosen, in the selection the plan records; a version chosen again starts over at 0.
  - **Only a new snapshot ages a version.** A plan first runs with the counters as recorded; if its served files equal the live snapshot's, it prints `unchanged` and records nothing. Otherwise the counters of the versions not chosen go up by one, those that reach `stick` leave, and the result is the new snapshot. So aging alone never makes a snapshot, and a pause of the online side expires nothing: sites get `stick` chances to use a version, whatever the cadence.
  - **No clock:** the rule reads the history only, the same for every kind and every site.
  - **In the planner** (R62): each previous version carries its `age`, and `stick` is a count. The caller plans once with `new_snapshot` off, compares the served files with the live snapshot's, and, only if they differ, plans again with it on: then the versions not chosen age by one, those that reach `stick` leave, a yanked one is sticky no more, and the closure settles again without them. A chosen version is at age 0. The planner reads no time.
  - **For cargo** (E6): `agm sync` makes both plans, since it fetches what either selects, and writes them in one selection document (`cargo-selection/1`: each version with its `age` in the plan that makes no new snapshot and its `new_age` in the one that does, either absent when that plan leaves it out, `locked` for a lockfile entry, and the crates whose index files the closure read). `agm plan` builds the first; when its tree is the live snapshot's it prints `unchanged` and records nothing, otherwise it records the second and writes its ages beside the history (`ages/<id>.json`, `cargo-ages/1`, naming the snapshot's root). The next sync plans from those ages, and from none when they name another root than the live one. Lockfile entries stay outside the planner (decision 30): one no lockfile names any more keeps its age and stays exactly, without a closure, by the same rule. Stickiness applies to every cargo view, popularity or not.
  - **For PyPI** (H16, `agm-online/src/pypi_plan.rs`): a version is a project and its PEP 440 version. A plan chooses at age 0 the versions an exact input names (`locked`), those of the pins' closure (`pinned`) and those of the roots the budget takes (`root <name>`, the first by name whose closure holds it). The live snapshot's versions, from `ages/<id>.json` (`pypi-ages/1`), stay at their age when not chosen, unless `drop` names their project or their page lists no file of them that fits a target any more; in the plan that makes a new snapshot they age by one and leave at `stick`, and one whose fitting files are all yanked leaves (PEP 592 yanks files, `docs/refs/pypi.md` §5). A sticky version is closed as a pin of itself (`<project>==<version>`, §7.3), and what its closure brings keeps its previous age, 0 if new; one an exact input named stays exactly, without a closure, by the same rule (decision 30). The sticky versions and their closures are selected before the roots and count against the budget, so the budget's loop runs once per plan. `agm sync` reads what either plan needs (the pages of the live versions, their closures) and fetches the files of both; the selection (`pypi-selection/1`) holds every version with its age and why in each plan, and the leaves only one plan serves. `agm plan` builds the first; when its tree is the live snapshot's it prints `unchanged`, otherwise it records the second and writes its ages. Stickiness applies to every `pypi` view.
- **Explicit removal:** `drop` in the configuration removes a version at once, overriding `stick`. For `pypi`, `drop` names projects (H16): never a root, a pin, a dependency (the closure notes a requirement of one, as of a project PyPI lacks) or sticky; an input or pin that names one is skipped and reported as a conflict. So does upstream deletion. A yank, or a deprecation where the kind marks one (its `docs/refs/` page says which), ends only the stickiness: the version leaves at the next new snapshot unless a pin, a lockfile entry or a request still chooses it, since clients accept a yanked version a lockfile names. A pin or lockfile entry that names a dropped version is skipped too, and the report lists it as a conflict.
- **Requests are sticky too:** a wish or scanned lockfile entry, once added, stays like any other selection.
- **Offline**, nothing else is ever removed by `agm`: the store follows the `keep` lists of the transitions (protocol §7.4), and every snapshot satisfies the closure rule (§7), so retention never breaks a dependency chain.

## 7. Dependency closure

### 7.1 The rule

> For every package version that is offline, every dependency it declares (for the configured targets) is met by at least one version that is also offline.

For cargo, the dependencies that count are the required ones: normal and build, not optional, on every target. An optional dependency is needed only when a feature turns it on, which the mirror cannot know, so its absence does not break the rule (decision 30).

`agm verify` checks this rule mechanically on the offline side.

### 7.2 Why served indexes must be filtered

- Cargo and pip pick the **newest** version that fits a requirement.
- If the served index lists versions we don't have, they choose a missing one and fail.
- So the served index lists only what is present:

| Ecosystem | Upstream index signed? | Served index |
|---|---|---|
| crates.io sparse index | no (checksums per file, inside the index) | filtered to versions we have; `.crate` files byte-identical |
| PyPI simple (PEP 503/691) and JSON API | no | filtered to files we have; files byte-identical |
| apt | yes (InRelease, GPG) | upstream unchanged by default. Safe because apt has one candidate version per package, so following dependencies through the upstream index is deterministic. Optional: filtered index re-signed with an offline key, so `apt search` only shows what's installable. |

The filtered indexes are computed **offline**, from the raw upstream index and the full store. Content from earlier bundles therefore counts automatically.

**PyPI's served pages** (H7, decision 60, protocol §3.3 and §12): the site's overlay holds each project's simple page cut to the files it holds, in HTML and in PEP 691 JSON, the root listing the projects served, and each served version's JSON API page with its `urls` cut the same way. `agm serve` answers a simple page in the form `Accept` prefers, with `Vary: Accept`; a static tree holds the HTML. After a hole, a file whose required dependency no file left meets is not listed either, as the cargo index drops such a version (I17, protocol §7.1.1). A project whose files are all holes is not served, and its page, like any project not mirrored, is a `404` on the wishlist. On the H4 fixture (2026-12-22), pip 26.3.1 and 22.0.2, `uv pip install` 0.13.9 and `poetry install` 2.5.3 install from a site with no index setting, only its CA and a proxy, and pip reports a project not mirrored as it would a project PyPI lacks (`tests/e2e/pypi_clients.rs`). Python 3.13 verifies certificates with `VERIFY_X509_STRICT`, which refuses a server certificate without an authority key identifier: `requests`, and so Poetry, refused the site's until the leaves carried one (H7); pip, which builds its own context, did not.

Limit: if two pinned roots genuinely conflict (pip allows one version per package per environment), install fails online too. The planner reports such conflicts.

### 7.3 Per-ecosystem rules (conservative)

**Cargo**

- **Lockfile entries are taken exactly**, with no closure of their own (decision 30): a `Cargo.lock` is already Cargo's resolution of its project, on every target and with the features it enables, so mirroring what it names is what `cargo fetch` and `cargo build` need. A client that later turns on a feature whose optional dependency is not mirrored gets Cargo's "no matching package" error, as for any crate that is not mirrored.
- **Pins** are closed over their dependencies, conservatively:
  - Dependencies followed: normal and build dependencies, plus **all optional dependencies** (enabled features are unknown).
  - Dev dependencies only if `dev_deps = true`.
  - For each requirement: the newest matching version that isn't yanked, plus any version that a pin requires.
  - **An optional dependency is never what cuts a selection** (E3): one that does not resolve (all versions yanked, as `core2`; only pre-releases), or that resolves to a version whose own closure is incomplete, is left out with what only it brings in, and the plan reports it (`optional dependency <name> of <req>, left out`). A client that enables the feature gets Cargo's "no matching package" error, as for any crate not mirrored. A required dependency that does not resolve still removes its dependent, or cuts a root whose closure needs it.
  - **Closures are large:** every optional dependency is followed, because the enabled features are unknown, and every target is followed, so the Windows and wasm subtrees come in. A pin on `tokio` 1.54 alone closes to about a hundred crates and 11 MB of index files against the real index (A4); `syn` closes to four. That is the price of the conservative rule, and why lockfiles no longer pay it: a real lockfile of 5 crates (anyhow, itoa, cfg-if, memchr) closed to 2,262 crate versions and 428 MB that way, through `memchr`'s optional `log` (R43). Measured at the scale of a popularity view, the rule stays (decision 42, §11.3).
- **Lockfiles:** formats 3 and 4 are read. A package whose `source` is crates.io (`registry+https://github.com/rust-lang/crates.io-index`, or `sparse+https://index.crates.io/`) is an exact `(name, version)` entry; a package from git (phase 5), from another registry or from the workspace itself is reported, not followed, and the lockfile is still accepted (A3). A lockfile entry is selected exactly as it is named, a yanked version included, and its dependencies are not followed: the lockfile names them. A pin's closure still takes the newest version for each of its requirements, so two versions of one crate can be selected side by side — the same thing a real build can do.
- Cargo allows several semver-incompatible versions side by side, so the rule is close to a full guarantee. The exceptions are `links` conflicts and exact `=` pins.

**PyPI**

- Environment markers are evaluated against a configured **target matrix** (Python versions × platforms), taking the union over targets. A field a target leaves open holds when some value would make it hold, so the union never misses a requirement: `python_full_version` and `implementation_version` when some patch release of the target's version, 0 to 40, does (H15: `python_full_version < '3.11'` does not hold on 3.13), any other open field (the kernel's release) whichever way it is compared; where the specifications let tools choose, `agm` chooses as `packaging` 26.4 does, which pip vendors (H3, `docs/refs/pypi.md` §5).
- Extras: all, except those on a deny-list (`extras.deny`, by default `all`, `dev`, `doc`, `docs`, `test`, `tests`, `testing`), or none (`extras.default = "none"`); an extra a requirement names is followed even when denied.
- **Pins are closed** (H5): `pins`, and the requirements of a requirement file without hashes. For each target, each requirement whose marker holds takes the newest version that matches it and has a file the target installs (an sdist, or a wheel of its tags; `requires-python` met by some patch release; yanked files only for one exact version, PEP 592; pre-releases as `packaging` allows them), then the `Requires-Dist` of the `.metadata` of its first such wheel on the page, or else of any wheel of that version. The union over the targets is selected; of each version, the files that fit a target and its sdists. Each requirement takes its own newest version, so two requirements of one project may take two, where a resolver takes one meeting both, not always among them. A version with no wheel metadata takes its dependencies from its sdist, and a target that no wheel of the version fits builds it, so the sdist's build requirements are closed for that target too (H15, below). On recorded pages this selects exactly what a closure written apart with `packaging` 26.4 selects, and with no extras exactly what `uv pip compile` resolves (`crates/agm-src-pypi/tests/closure.rs`).
- Wheels: only those whose tags match a target; the sdist is always included as a fallback.
- **Sdists are read, never run** (H15, H19, decisions 62 and 63, `agm-src-pypi/src/sdist.rs`, `src/pyread/`): the closure asks for the sdist of a version it needs one for, and the sync fetches it into the store, where the data phase finds it, as it travels anyway. A `.tar.gz`, `.tgz` or `.tar` is streamed, bounded (4 GiB unpacked, the unpacked stream itself capped, 500,000 entries, 64 KiB for each long name or PAX header, 1 GiB fetched; R93), its hash checked as it is read, and four files of its top directory kept (`PKG-INFO`, `pyproject.toml`, `setup.cfg`, `setup.py`), then the files reading them asks for, in up to four passes over the archive (each file at most 4 MiB, 64 MiB in all); a `.zip`, `.tar.bz2` or `.tar.xz` sdist is a note. Its **dependencies**, from the first source that states them: `PKG-INFO` of metadata 2.2 or later whose `Requires-Dist` and `Provides-Extra` are not `Dynamic` (PEP 643); `[project]`'s `dependencies` and `optional-dependencies` when not dynamic (PEP 621); for setuptools, `[tool.setuptools.dynamic]`'s `file =`, else `setup.py`'s `install_requires` and `extras_require` when it gives them, else `setup.cfg`'s `install_requires` and `[options.extras_require]`, read as `configparser` and setuptools' `list-semi` read them; else a note. A `setup.py` that names them where no `setup()` call or no value is read leaves the dependencies unknown, with a note. Metadata 2.1 and earlier says nothing: `PGPy` 0.6.0's `PKG-INFO` lists no `Requires-Dist`, its `setup.cfg` two. Its **build requirements**: `[build-system].requires`, or `setuptools>=40.8.0` without it, as pip and uv default; then what the backend adds (`docs/refs/pypi.md` §2): setuptools and pbr `setup_requires`, `setup.py`'s when it gives one, else `setup.cfg`'s; hatchling the `dependencies` of its build, wheel target and hooks, the project's dependencies and features they require, and `cmake` and `ninja` for scikit-build's hook; flit the project's dependencies when its version or description is dynamic; maturin `puccinialin`, and `cffi` for cffi bindings; meson-python `ninja`, and `patchelf` on Linux; scikit-build-core and py-build-cmake `cmake` and `ninja`; pdm-backend setuptools with `run-setuptools`; poetry-core, uv_build and flot nothing. Those added only when missing on the build machine are always taken. An in-tree backend (`backend-path`) adds what its `get_requires_for_build_wheel` returns, read as `setup.py` is, and what the backend it delegates to adds; one the table knows (setuptools' and flit-core's own sdists) is the table's. Another backend is a note.
- **`setup.py` and in-tree backends are read, never run** (H19, decision 63, `agm-src-pypi/src/pyread/`): parsed by Ruff's parser, then read by the rules of `docs/refs/pypi.md` §5. A reading that panics, a bug of either parser on one file, is a note on that sdist and reads nothing; it never ends the sync (R89). Only `install_requires`, `extras_require` (with `name:marker` and `:marker` keys) and `setup_requires` of each `setup()` call are read, and a `**` dict passed to it. A name used is the latest of its bindings that come before the use, with those before it while it stands in a block that does not hold the use (a branch, a `try`, a loop): both branches of a condition, never its test; a name bound only after its use is any of its bindings. Every growth of it (`append`, `extend`, `insert`, `+=`, `update`, `setdefault`, an item set) applies, wherever it stands. Functions of the sdist are read with their arguments bound, a module of the sdist imported is read too, and a file read (`open`, `Path.read_text`, `codecs.open`) is a requirement file when it is one, `-r` followed. What is not read, a class, a call outside the table, a path outside the sdist, makes the keyword unknown, with a note naming it. Bounds, since a stack overflow cannot be caught: before parsing, at most 200 nested brackets or f-strings, 100 indentation levels and 2,000 operators on a logical line, counted by Ruff's lexer, which does not recurse; then parsing and reading on a thread of 256 MiB of stack (about 7.3 KB a nesting level in a debug build, 3.1 KB in release, measured 2026-12-23); 400,000 steps, 12 nested calls, 64 modules, lists of 4,096 items, strings of 1 MiB.
- Metadata comes from PEP 658 `.metadata` files, and from the sdist where a version has none (above). A wheel whose page names no `.metadata` (rare: `torch` lacks 3 of 1,015, `docs/refs/pypi.md` §3) is passed over for one of the same version that has it, whatever its tags; a version with no wheel metadata is read from its sdist, and one with neither is selected with a note that its dependencies are unknown (H20, `tests/closure.rs`).
- **Exact inputs** (H4, decision 30): `uv.lock`, `pylock.toml` and requirement files whose every requirement is `==` with its hashes are taken as they are, with no closure. Each is read for the targets: `uv.lock` from the workspace's own packages through every dependency, extra and group whose marker holds for a target; `pylock.toml` by each package's `marker`; a requirement file by each line's. A marker naming `extra` or `dependency_groups`, which no target decides, holds. Of each version: the wheels a target installs, its sdists, and each wheel's `.metadata`; a lockfile's file must be on its page with the same SHA-256. Keys these readers do not know are refused, as for `Cargo.lock`; PEP 751 says nothing of unknown keys (`docs/refs/pypi.md` §5).
- **Incremental sync:** the root gives each project's serial; a project whose serial is the one its page had at the last sync is not asked again, nor are its JSON API pages.

**apt**

- **Recommended mode: `full`.** Mirror an entire suite × component × arch. The served index is upstream's signed index unchanged, so a full mirror means every package apt lists is actually installable. Debian 13 main amd64 is 120 GB, Ubuntu 26.04 main and universe amd64 150 GB ([`docs/refs/apt.md`](docs/refs/apt.md) §1.2).
- **Every index kind clients ask for is carried**, because the upstream `InRelease` is kept and apt fails a source when a listed index it wants is missing (study B1, [`docs/refs/apt.md`](docs/refs/apt.md) §2.2): `Packages`, translations, DEP-11 and `cnf` by default; `Sources`, `Contents`, DEP-11 icons and installer indexes on request (`indexes`); never pdiffs. One compressed variant of each, and its `by-hash` names.
- **`subset` mode** (for tight budgets) closes the `pins` over their dependencies (B5; popcon roots are not built yet). apt then lists packages that aren't present, and only those fail.
- **`newest` mode** (B16, for vendor repositories that keep every version they published, `docs/refs/apt.md` §6): `versions = N` carries the newest N versions of each package name in each `Packages`, by Debian version order (a `~rc` sorts before its release), and of each source package in `Sources`. The index is upstream's, unchanged: apt installs the newest unless pinned, and asking for an older version gets `404`.
- **The keyring travels** (B16): each apt snapshot holds the keyring its suites were verified against at `<archive>/.agm-keyring` for every name of every archive, structural and never served; the setup page (R52) hands it to clients as `/.agm/<repository>.keyring`. `agm plan` reads it from `keyring` and refuses one changed since the sync verified the suites.
- Relationships followed in `subset` mode: `Pre-Depends`, `Depends` and `Recommends` (apt installs Recommends by default).
- For `a | b`: every alternative. For any name: the package of that name and every provider of it, whatever version the relationship asks for. Multi-arch qualifiers (`:any`, `:native`) are dropped and the name is taken in every architecture of the repository, `all` included.
- Always included: `Essential: yes` and `Priority: required`.
- A **dist set** (for example `trixie + trixie-updates + trixie-security`) is resolved as one universe: the suites one release's templates expand to (`{release}`, decision 38), so a view may span several releases and each is closed apart; a suite without `{release}` (VS Code's `stable`) is a dist set of its own. For each name taken, the newest version of each architecture **in each suite** is carried, so the release's version stays beside its update, and a `-backports` version, which apt does not prefer, never replaces the release's.
- A relationship nothing in the dist set satisfies is reported by `agm sync`, and the rest of the closure is kept; a pin the dist set lacks fails the sync. A vendor repository's dependencies on the distribution (Docker's on `iptables`) are unsatisfied in its own dist set: carry them as pins of the distribution's repository.
- **Measured (B5):** the closure of `curl` holds everything `apt-get install --simulate curl` installs on an empty system: on Debian `trixie` + `trixie-security` main amd64, 166 packages and 64 MB for apt's 66; on Ubuntu `resolute` + `resolute-security` main, 201 packages and 72 MB for apt's 68. Most of the difference is the `Essential` and `required` set and every alternative and provider; nothing was unsatisfied.
- **Offline validity:** Debian's `-updates`, `-backports` and `-security` expire 7 days after signing. Sites keep the check and widen it with `Valid-Until-Min` in their sources, by the cadence and overlap ([`docs/refs/apt.md`](docs/refs/apt.md) §4.6). The setup page writes 31 days (2,678,400 s), the weekly channel with `overlap = 4` and three days in transit, because a site holds no channel configuration; an operator with a longer cadence, overlap or transit raises it in the `.sources` file.
- **Source packages** (B26, B22), with `sources` kept: a full view carries every file its `Sources` list; a subset carries the source package of each binary it selects (its `Source` field, or the binary's own name and version) and of its `Built-Using`, looked up by exact version in the `Sources` of the dist set's suites, in the components the view carries: a client's `apt-get source` only reads the `Sources` it is served. What no `Sources` lists is reported by `agm sync`, never fetched. Measured (B22, the metadata pinned 2026-12-14): the subset of `curl` carries 345 source files, 565 MB (Debian) and 357, 438 MB (Ubuntu), nothing missing, about eight times its `.deb` files; on the whole of `main`, Debian lists every binary's source and every `Built-Using` version (1,717 references only as `Extra-Source-Only` stanzas, whose 412 `.dsc` files `deb.debian.org` served on 2026-12-16), while Ubuntu leaves 1,958 binaries without their source version (older kernels beside a newer source, mostly) and 300 `Built-Using` versions.
- **Build dependencies** (B29), with `sources` and `build_deps = true` in a subset: the closure also takes, as roots, `build-essential` (apt's `APT::Build-Essential`) and the `Build-Depends`, `Build-Depends-Arch` and `Build-Depends-Indep` of the source packages of the pins' closure, each alternative kept when its restrictions hold for a native build on the view's architectures with no build profile active (`[!i386]` and `<!nocheck>` hold, `<stage1>` does not; `agm_src_apt::build_roots`); every alternative and provider is taken, as for `Depends`, and a group nothing satisfies is reported. One level: the build dependencies' own sources are carried by the rule above, what building them needs is not. Measured (B29, 2026-12-16, the shrunk `trixie` main with its sources, release build): `apt-get build-dep --download-only curl` on a client with nothing installed downloads 261 packages, every one from the site.

## 8. Git

Repositories are mirrored with **full history** (all branches and tags). Upstream protocols and their references: [`docs/refs/git.md`](docs/refs/git.md).

### 8.1 Repositories

- **What is mirrored (decision 56):** every branch and tag, and nothing else. `git clone --mirror` would also copy pull-request refs (`docs/refs/git.md` §2).
- **Fetching online (G2):** the system `git` (2.29 or later) fetches each repo into one bare repository, `git/<host>/<path>.git` in the online directory, which every group naming it shares. One `ls-remote` says whether anything moved; only then does a `fetch --prune` run. It accepts rewritten and deleted refs. Objects no ref names stay, since older snapshots name them: git's own collection is off.
  - **Isolation:** no system or user configuration, no `GIT_*` variable but `GIT_SSL_CAINFO` and `GIT_SSL_CAPATH`, no hook, no `.netrc`, no credential, no prompt, and no transport but https, after a redirect too. A transfer under 1 kB/s for a minute is given up.
  - **The group's selection** is `selection/<repository>.json`, `git-selection/1`: `agm`, `repository`, `repos`, each with `repo`, `refs` (the blob of its `.agm-refs`, protocol §3.4), `size` and, unless its policy is `none`, `lfs` (§8.3: `policy`, `server` when another, and `objects`, each `oid`, `size`, `absent`); at most 64 MiB, online only. A `git-selection/1` from before G8 counts as no sync yet. It is replaced once every repo of the group is in; a repo that fails keeps the previous one. The refs of the bare repositories may be newer than it. `agm gc --online` keeps the blobs it names.
  - **Errors:** a repo without any branch or tag fails, as an upstream that lost its content would look like one. Git's exit status does not tell the disk from the network, so the C library's own words for a local failure (`No space left on device`) stop the sync (R82).
- **Transfer (decision 57, G3):** one bundle per git repo whose refs name an object some allowed base lacks (protocol §5.3), with the commits every base reaches as its prerequisites. Finding them takes one `rev-list` per base.
  - **Reproducible bytes:** `agm` writes the header, and `git pack-objects` the pack, with the options of `docs/refs/git.md` §5. The bytes depend on the ref lists and on git's version, not on how the mirror is packed.
  - **Kept:** a bundle is a blob of the online store, so it is written, split, read back and cut into parts like any payload file, and a resend does not pack again. `git-bundles/<key>.json` (`git-bundle/1`: `agm`, `sha256`, `size`) finds it by its repo, header and excluded objects. `agm gc --online` keeps the bundles that recorded transitions list: the online host holds a repo's history in its mirror and again in each seed's bundle.
  - **Too big for a volume:** a bundle is never split between volumes, so `--volume-size` must hold the largest.
- **Online collection (G3):** `agm gc --online` points `refs/agm/keep/<id>` at every id the histories and selections name, then runs `git gc --prune=now` in each bare repository whose refs changed since the last time, and removes the repositories nothing names. `agm verify --online` checks every pack and every object those ids reach, and reports damage.
- **Serving (G5):** smart HTTP through `git http-backend`, at `https://github.com/<owner>/<repo>(.git)` and the GitLab equivalents, read-only (protocol §12). `agm serve` runs one process per request, with its settings on the command line, so nothing in a bare repository decides what is served. An import never changes refs under a running server, since only one process opens the store.
  - **Bounds:** 16 requests at a time, single files (G9) included, others wait 30 s and then get `503`; a request body of 64 MiB; 120 s for a client that sends or takes nothing. git dies with its pipes when the client leaves.
  - **The static tree (G7)** holds "dumb" HTTP files (protocol §12), copied from the bare repository when `agm static` runs, so an import changes nothing a client is reading. git clones, fetches, follows tags and takes commits by id from them. It cannot clone shallowly, and cargo needs `net.git-fetch-with-cli`, as its own libgit2 speaks smart HTTP only. A collection packs a repository into one pack, so a fetch after a release downloads the whole pack again: CI and large repositories want `agm serve`.
  - **No `bundle-uri`:** a server offers one through the smart protocol only, so it cannot help plain files.
- **Importing (G4):** a site runs the same isolated `git`, without any transport. It streams the pack of each bundle from staging into `git index-pack`, after comparing the bundle's header with the signed manifest, then checks every object that the kept roots reach and its previous ones do not.
  - **A lost bundle stops its transition** (protocol §6.3 step 1): the site stays at its previous state, not only on its previous live root. Had the state moved on, the next bundle would start from commits the site lacks, and look like a damaged store. A group therefore waits as a whole for its one lost bundle.
  - **Refs follow from the state documents.** Imports, `agm activate` and `agm gc` set them from the states, so a run cut short is settled by the next one.
  - **`agm verify`** checks every pack and the objects of every kept root; **`agm backup`** copies `git/` too. A bare repository that is damaged is removed and filled again by a newer seed.
- **Offline refs:** the refs of every kept root (fallback, rollback target) stay under `refs/agm/kept/`, so `git gc` never prunes them, even after an upstream force-push. `refs/agm/` is hidden from clients with `transfer.hideRefs` (protocol §3.4).
- **Browsing:** cgit or gitweb on the same bare repositories (decision 26), behind a web server and under a host name of the site's own, such as `git.example.org`: `agm` builds no viewer, runs none and routes nothing to one. The first plan put it on the forges' own URLs; but their pages (`/<owner>/<repo>/blob/…`) are not the viewer's, so only a repo's front page could have matched (changed with G9). `docs/operator.md` §6.3 sets up cgit.
- **Single files (G9):** `agm serve` answers the forges' raw URLs from the git objects: `raw.githubusercontent.com`, where an LFS pointer stays a pointer, `media.githubusercontent.com`, which gives the object it names, `github.com/<o>/<r>/raw/…`, which redirects to one of them, and GitLab's `/-/raw/`, which gives the object. A site with a repo of GitHub therefore serves the two other names too. The static tree has none of them: every ref of every release would be another copy of every file.

### 8.2 Release assets and archives

- **Release assets:** the `github-release` source (§9.4) mirrors `github.com/<o>/<r>/releases/download/<tag>/<file>`. Upstream answers that URL with a `302` to a short-lived signed URL on `release-assets.githubusercontent.com` (about one hour; measured 2026-12-18, `docs/refs/github-release.md` §2.3); the storage host has a strong `ETag`, `Last-Modified` and `Range` (`206`), and the redirect forwards conditional/range headers. `agm` follows the redirect online through `agm-fetch`, never stores, logs or serves the signed target (transport errors omit URL queries), and stores the asset by SHA-256 under the original `github.com` URL. Offline, the file is served directly at the original URL with `200` and no redirect; a path with no snapshot leaf is `404`, and a leaf in the missing/hole set is `410` (protocol §12). Decision 46: a listed asset that answers `404` fails the view as **upstream moved** and preserves its previous selection; a checksum or published-size mismatch also fails before the blob is stored. The API's `digest` is `sha256:<hex>` for newer assets and absent/`null` for older ones; it is checked when present, and otherwise the body is hashed on arrival and its size checked. Asset names, sizes, digests and bytes are not assumed stable. A current digest already naming a blob in the store needs no download; a null digest uses the original URL's validators on every sync so replacement is visible. `updated_at` is parsed neither as a validator nor as a freshness signal. F2 explicitly refuses owner/repository segments, tags and asset names outside `[A-Za-z0-9._+-]` (owner/repository and tags at most 100 bytes, assets at most 255), including `/`, non-ASCII, `%`, spaces and hidden `.agm-` segments, rather than ambiguously percent-decoding them or creating structural, unservable assets. Every selected asset's exact canonical GitHub URL is validated before download; a 304 is accepted only when the known index hash and size still match the newly published digest/size. Fetch-index changes remain staged until the whole selection succeeds, so a listed-asset 404 cannot mix old selection with new index entries.
- **`/archive/` tarballs:** GitHub redirects them to `codeload.github.com`; measured 2026-12-18: opaque ETag (not the body hash), no `Last-Modified`, no `Accept-Ranges` (`Range` ignored, `200` full), not guaranteed byte-stable. Mirroring them as plain files only on demand (wishlist or explicit list), by SHA-256, remains an **open proposal** (not in F2; DESIGN §10, §13, `docs/refs/github-release.md` §8).

### 8.3 Git LFS

- **Finding LFS objects:** scan the repo for LFS pointer blobs (small blobs starting with `version https://git-lfs.github.com/spec/v1`). Each pointer gives an `oid sha256:<hex>` and a size.
- **Which objects:** set by a per-repo policy (§10):
  - `tips`: pointers in the files at the tip of each branch (default);
  - `tags`: as `tips`, plus the files of each tag;
  - `all`: every pointer in the history of branches and tags;
  - `none`: no objects, so clients get the pointers alone.
  The sync finds the pointers in its metadata phase, so their sizes count in the space check before any object is downloaded. `tips` first meant branch and tag tips, which left `tags` nothing to add (changed with G8).
- **Fetching online:** our own Rust client for the LFS batch API, so no `git-lfs` binary is needed online.
  - It POSTs `<repo>.git/info/lfs/objects/batch` with `operation: download`, then downloads each returned `href`.
  - The LFS server is the default one, `<repo>.git/info/lfs`, or the one that the repo's `.lfsconfig` names at its HEAD (`lfs.url`, else `remote.origin.lfsurl`) (G11). Its objects are then mirrored at that server's own URL, so clients need no setting. Whoever can push to a repo chooses that URL, and following it makes the online host send requests there and every site serve a name of its choice: a server on another host than the repo's counts only when the operator lists its host in `lfs_servers`. Otherwise, and for a URL that a site cannot stand for (not `https://`, a port, a user, a query), the repo has no LFS objects and `agm sync` says why.
  - A returned `href` may be signed, and its `header` may hold a credential: they are used once, sent to that host only, and neither logged nor stored. Messages and partial files name an object by its repo and oid.
  - An object that upstream answers `404`, `410` or `422` for is left out with a note and asked for again at each sync; pointers without an object are common. Any other refusal (a quota, for example) fails the repo, so its group keeps its previous selection.
- **Storage:** an LFS oid *is* the SHA-256 of the content, so objects go straight into the blob store and are checked on arrival.
- **Serving offline:**
  - `agm-serve` implements the batch API at the same URL. For download requests it answers with `href`s pointing back to itself (`…/info/lfs/objects/<oid>`).
  - An object that is not there is a `404` of its own in the answer, and the others still download: "blocked in transfer" for a hole (on the blocked log), "this object is not mirrored" otherwise (on the wishlist).
  - A static tree holds the objects as files, but plain files cannot answer the batch API's `POST`: `git lfs` needs `agm serve`.
  - `media.githubusercontent.com/media/<o>/<r>/<ref>/<path>` serves the resolved LFS content (G9).
  - Upload and locking endpoints answer "not supported": the mirror is read-only.
- **Clients:** they need the `git-lfs` client installed. Its binaries are mirrored through `github-release` (`git-lfs/git-lfs`) and apt.

## 9. Sources

What each upstream publishes and what its clients fetch, with the official references and how to check them against the real thing, is in [`docs/refs/`](docs/refs/README.md), one page per kind. This section holds the choices.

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

Study B1, [`docs/refs/apt.md`](docs/refs/apt.md), is the reference for what the archives publish and what clients fetch, with its sources and checks; its §4 is what `agm` does about it.

Pinning an old apt version uses `snapshot.debian.org`. The `.deb` is fetched online and shipped as a payload file. The offline side generates a small extra apt repository for it (`Packages`, `Release`) as an overlay, signed with an offline key that clients trust.

### 9.2 Rust toolchains (`rustup`)

Study F1 (2026-12-18) is [`docs/refs/rustup.md`](docs/refs/rustup.md). F3 implements owner decisions 48–55 (approved 2026-12-19) and passes its technical criteria and the full-workspace gate. The reference page records the measurements and verification evidence.

- **One repository and strict configuration (decisions 52–53):** the online configuration allows exactly one independent `rustup` repository, with no `from` upstream. Every two distinct rustup roots overlap on the fixed `static.rust-lang.org`/`sh.rustup.rs` hosts, even when their upstream names or selected leaves are disjoint, so a site cannot subscribe to two (protocol §3.1). Unknown fields and duplicate selectors/names are refused. `toolchains` and `hosts` each require 1–1,024 distinct entries; `targets` and `components` default to empty and take at most 1,024 distinct entries; inline `latest-n` takes 1–1,024. There is no native-host default. `profile` defaults to `default`, and `formats` defaults to `["xz"]` and takes distinct `xz`/`gz` values only.
- **Toolchains and aliases (decisions 48, 55):** explicit versions (`1.100.1`), dated channels (`nightly-2026-12-17`, `beta-…`, `stable-…`), tracking channels (`stable`, `beta`, `nightly`), and `latest-n` are resolved deterministically. Only the exact online input `https://static.rust-lang.org/manifests.txt` enumerates dated releases for `latest-n`; it is never a snapshot leaf. Point releases count separately. Every selected tracking/latest-N release serves its dated and versioned manifest, and only the newest selected release of each channel also serves its canonical tracking alias; explicit and dated-only selections serve only their own path. Every decision-48-required manifest alias and its own `.sha256` and `.asc` sidecar is mandatory or the view fails. For each alias the sidecar is fetched **first**, its exact two-space filename is checked, then the manifest is fetched and checked against that hash, then the `.asc` is fetched and carried unchecked (decision 37). Aliases of one release must have identical manifest bytes/hash; different releases may differ, and a path/URL/hash/size conflict across selectors fails closed.
- **Version and component compatibility (decisions 51, 53–54):** an explicit alias is accepted only when its manifest's `pkg.rust.version` is compatible: major and minor match exactly, a requested patch or numeric beta suffix must match, and rustup's partial-version and unspecified-beta aliases are allowed; stable, beta and nightly never match one another. Dated channel/date and channel suffixes are checked too. The selected profile is resolved independently for each required host, with manifest renames, wildcard components and `rust-std` for each cross target. Global profile entries that do not apply to a host (for example `rust-mingw` on Linux) are skipped; every unavailable explicit or applicable component/target fails before payload download, with all names aggregated. `complete` is accepted but has no force-like override and commonly fails; rustup deprecates it. A selected target advertising `zst_url`/`zst_hash` fails closed because rustup prefers zst and F3 does not carry it.
- **Compression (decision 49):** `["xz"]` carries xz, `["xz", "gz"]` carries xz and also gzip when that pair is advertised (both when both exist), and `["gz"]` is refused when xz exists because rustup requests `xz_url` first. When xz is absent, the implemented reference `else url` fallback carries gzip even under the default `["xz"]`, so the byte-identical manifest remains installable; gz-only is allowed only in that fallback case. Component archives are checked against the hash paired with the chosen URL. Manifests give no component byte sizes, so preflight counts files of unknown size rather than promising a byte-total check.
- **Installers (decisions 50, 55):** every configured host always carries both current `rustup/dist/<host>/rustup-init[.exe]` and the `release-stable.toml`-named `rustup/archive/<version>/<host>/rustup-init[.exe]`, each with its mandatory sidecar, plus `rustup/release-stable.toml` and the script at `sh.rustup.rs/`. Sidecars are fetched and parsed before their binaries. The real Linux sidecar is the named `<hash> *./rustup-init` form; the real current and archive Windows `.exe.sha256` responses read on 2026-12-19 are identical 65-byte bare `<64hex>\n` values, which the Windows parser accepts while still requiring the exact sidecar URL. No older archives or extra installer-version switch were added. The script's trailing slash is significant (the host's `.` entry); its export-only readable name is `rustup-init.sh` (protocol §5.2).
- **Authoritative online state:** `selection/<repository>.json` is online-only `rustup-selection/1`, never a gap-crossing snapshot format. Its fields, in order, are `agm`, `repository`, `upstream_point`, `leaves`, `online_inputs`. A leaf records its actual fetched `url`, exact served `path`, `sha256` and `size`; an online input records actual `url`, `sha256` and `size`. The point is exactly `rustup <64 lowercase hex>`, computed from the canonical resolved records rather than cache validators. Reads/writes are strict and bounded to 64 MiB, 1–1,000,000 leaves and at most 16 online inputs (currently only `manifests.txt`); URLs are limited to 4,096 bytes, manifests/list/script to 16 MiB each, `release-stable.toml` to 64 KiB, ordinary sidecars to 4 KiB and `.asc` to 1 MiB. Served paths are restricted to the protocol's manifest/component/installer/script forms; hidden files, artifacts, `manifests.txt` and unrelated hosts are refused.
- **Commit, planning, GC and repair:** a sync stages fetch-index changes, saves that revalidation cache first, and atomically renames the complete selection last. An index-save failure prevents the selection write; a crash between the steps leaves the old whole selection plannable beside a newer cache. Planning reads only the authoritative selection and checks every recorded blob's presence and actual size, never the fetch index. Online GC roots the selection planning would use—including the old selection left in that crash window—and every leaf and online input it names; a newer rustup fetch index alone roots nothing, and an unreadable selection stops GC before removal. `verify --online` repairs only from the selection's exact URL/hash/size without newer index validators or index rewrites. A size-only metadata mismatch is reported without deleting intact content.
- **Errors:** upstream/fetch/selection failures are contained as view failures and preserve the previous selection; local configuration, I/O, store and authoritative-state failures propagate to the operator. The shared fetch path keeps these types too (R82): its result is an `Error`, `Error::Fetch` for the upstream or a refused body, and `Io`, `Store` or `State` for the partial file, the store, its writer or the fetch index. Every kind stops the sync on one of those (`Error::is_local`), and `verify --online` returns it; `http`, `apt` and `cargo` first index what did arrive. A lockfile that cannot be read is its own view's configuration and fails that view only.
- **Clients and later work:** rustup needs no `RUSTUP_DIST_SERVER`/`RUSTUP_UPDATE_ROOT` when the site owns the original domains. Normal tests use `--no-self-update`; the setup page lists what the site installs (F5), payload-hole analysis is `agm holes --affected` (F4, protocol §7.1.1), real-client tests over a full pipeline F6 (done) and live checks F7 (done). `rust-toolchain.toml` pins remain feedback-mode work, not an F3 input.

### 9.3 Python toolchains and uv (`uv`)

- **What upstream serves** ([`docs/refs/uv.md`](docs/refs/uv.md), H1): the uv binary (a release asset of `astral-sh/uv`, and on PyPI), its installer script (`astral.sh/uv/install.sh`, a redirect to `releases.astral.sh`), and the python-build-standalone archives. Each uv carries the list of builds it knows, URL and SHA-256, compiled in from `download-metadata.json` at its tag, and fetches none at run time (check C3). It downloads a build from Astral's mirror `releases.astral.sh` first, the same path below `/github/`, then from `github.com`.
- **Selection:** uv versions × Python versions (CPython, free-threaded builds too) × triples.
  - The list of every mirrored uv version is read online, from its tag, so each uv offline finds the exact builds it expects.
  - `[pypi] targets` and the Python toolchains chosen here should match.
- **The `uv` repository** (H8, decision 61). Its configuration:
  - `versions`: uv's releases, chosen as a `github-release` repository chooses tags (§9.4): `"latest"` (the default), `"latest-n:N"`, an exact tag, a glob, or a list of them, resolved through the same GitHub API calls, budget and token.
  - `pythons`: `3.N` (the newest patch release of that minor version the uv knows), `3.N.P` (that release), each with a `t` suffix for the free-threaded build (`3.13t`).
  - `triples`: the platforms, of those both uv and python-build-standalone publish: `x86_64`, `aarch64` and `i686` on Linux with glibc, `x86_64` and `aarch64` with musl, `x86_64` and `aarch64` on macOS and on Windows, `i686` on Windows.
  - No flavor: uv downloads the one URL its list gives for a build (`install_only_stripped` where there is one), so that is what is mirrored. CPython alone: PyPy and GraalPy come from other hosts, and wait for a deployment that asks.
- **What a sync fetches:** for each uv release, its assets for the triples (`uv-<triple>.tar.gz`, or `.zip` on Windows, each with its `.sha256`), both installers, `sha256.sum` and `dist-manifest.json`, checked by the release's digests; its list, `download-metadata.json` at the tag on `raw.githubusercontent.com` (`crates/uv-python-managed/`, else the older `crates/uv-python/`), an online input never served; and the builds the list names for each Python and triple, fetched from the list's URL and checked by its SHA-256. A build the list does not have for a triple is a note: an older uv may not know a newer Python. The selection, `uv-selection/1` (§3.5), is written whole and last, as rustup's.
- **What a snapshot holds** (protocol §3.3), every leaf payload: the release assets at `github.com/astral-sh/uv/releases/download/<v>/…` and the builds at `github.com/astral-sh/python-build-standalone/releases/download/<build>/…`, each also below `releases.astral.sh/github/`, the same blob; each version's installer also at `astral.sh/uv/<v>/install.sh` and `releases.astral.sh/installers/uv/<v>/uv-installer.sh`, and the newest selected version's at `astral.sh/uv/install.sh` and `releases.astral.sh/installers/uv/latest/uv-installer.sh`, where upstream redirects to it. The `+` of a build's name is a `+` in the tree: the list writes it `%2B` in its URLs, and a request is decoded before lookup.
- **Pins:** `agm status --scan` collects each version a `.python-version` names (I7). `uv.lock`'s `requires-python` is a range, not a version, so it is not collected.

### 9.4 GitHub release assets (`github-release`)

F2 implemented the study [`docs/refs/github-release.md`](docs/refs/github-release.md) on 2026-12-19; decisions 44–47 are recorded in §12.

- **Configuration and selection:** a repository takes a non-empty `assets` map of `owner/repository` to `{ tags, files, n }`, with no `repositoryGroups`. Defaults are `tags = "latest"` and `files = ["*"]`. `tags` is one string or a list: `latest` uses `/releases/latest` (one call); `latest-n:N`, or `latest-n` with sibling `n`, lists `/releases?per_page=100&page=1` and follows only the `Link` pages needed to find N eligible releases; an explicit tag uses `/releases/tags/<tag>`; any other safe glob lists all pages needed for its complete match set. Asset `files` are `*`, `?` and `[...]` globs. Unknown fields and normalized duplicate asset keys (for example `o/r` beside `https://github.com/o/r`) are refused. Decision 45: `latest`, `latest-n` and tag globs skip drafts and prereleases; explicit tags may select a prerelease and draft visibility is exactly GitHub's get-by-tag response. Point releases count separately. Decision 46: every tag/asset glob must match something, and a listed asset `404` fails as upstream moved; empty matches and `404` preserve the previous selection.
- **API calls, cache and credentials:** metadata responses are typed (`tag_name`, `draft`, `prerelease`, asset name/URL/size/digest); unknown upstream fields remain additive and ignored (R76). The online selection caches typed releases, ETags and pagination Links, so `304` reuses metadata without parsing or downloading it again. There are no per-asset API calls and no retry loop. API metadata redirects are refused before rate-limit recording or JSON parsing, so only the initial allowance/auth class is used and no redirect target is requested; asset redirects remain supported. Requests send `Accept: application/vnd.github+json` and `X-GitHub-Api-Version: 2022-11-28`. Decision 44's file `github-api-budget.json` is shared by all GitHub views on the fetch host: 20 unauthenticated calls in a jiff-one-hour window anchored at the first call, checked and atomically recorded **before** each call, reserving 40 of GitHub's 60. Its `authenticated` field names the class owning `remaining`/`reset`; every auth-class transition clears those remote headers and is persisted before preflight, while the single unauthenticated `calls`/`window_start` counter is preserved. A legacy classless document is read strictly but its ambiguous remote headers are cleared on the first transition. Decision 47: `GITHUB_TOKEN` is read once at sync time and exists only in that sync's memory. It is sent as a Bearer token only on the initial request to `api.github.com`, never to `github.com` assets, any redirect hop or storage host, and never appears in selections, snapshots, fetch indexes, budget files, reports or logs (request debug output redacts it). A token bypasses the local 20-call cap but follows only the authenticated class's recorded `x-ratelimit-remaining`/`reset` (never the unauthenticated class's headers, or vice versa); `403`/`429` always fails once with reset or `Retry-After`, and an exhausted recorded limit blocks the next call before network I/O.
- **Assets and offline paths:** selected assets stream through `browser_download_url` and `agm-fetch`'s HTTPS redirects. The fetch index belongs to the original `github.com` URL; signed storage URLs are not stored, logged or served. Published SHA-256 and size are checked before the store write and again against the known index entry on a 304; a null digest is hashed on arrival. Canonical URLs are checked during resolution, and index changes are saved only after the complete selection write succeeds (with selection rollback if the transactional index save fails). Names, sizes and digests are mutable inputs, not stability assumptions; `updated_at` and API `content_type` are not relied on, and serving uses protocol §12's extension default. Snapshots contain only `github.com/<o>/<r>/releases/download/<tag>/<asset>` payload leaves, served directly `200`, with no leaf `404` and payload hole `410`; neither API nor storage hosts appear. `/archive/` remains excluded. Protocol §3.1 roots name their sorted `owner/repository` set in `repositories`: two `github-release` views overlap exactly when that set intersects, not merely because both serve `github.com`. A GitHub root that names no upstream is rejected on both reading and writing; hidden `.agm-` owner/repository segments are refused in configuration and root validation.
- **Recorded verification:** `crates/agm-src-ghrel/tests/fixtures/` holds the real ripgrep 16.0.0 and 11.0.0 API responses and 109-byte `.sha256` asset reused from F1 (104,840 bytes including README; zero additional API calls). Mock fetchers cover selectors, empty matches, pagination, `403`/`429`, API/asset `404`/`304`, digest/size failures, the 20/21 boundary and reset, token headers/state, and sync/plan/export/import/serve. Automated tests use no live network; F7's L3 is run by hand.

### 9.5 crates.io (`cargo`)

- The index is the sparse index (`index.crates.io`), fetched per crate; the `.crate` files come from `static.crates.io` by default (or the upstream's `base_url` host). Published crates never change, so the index is the only moving part (A5). Upstream facts, references and checks: [`docs/refs/cargo.md`](docs/refs/cargo.md).
- **The name list:** `.agm-names` holds every crate name from the dump, structural and never served (protocol §3.3); the filtered index answers a crate the mirror does not carry with `404`, so Cargo sees no such crate rather than a broken index, and the list tells the offline name filter which public names exist (protocol §10, §11.2). It comes from the database dump, `static.crates.io/db-dump.tar.gz`, read at most once per `names_refresh` (default `7d`). The dump is *streamed*: it is decompressed and scanned as it arrives and only the sorted name list is kept, as one blob (A7). It is large: 2.5 GB to download on 2026-12-14, with a 1.6 GB `crates.csv` whose rows hold whole readmes, quoted over many lines (R41); 409,000 names came out of it. Without a dump, the snapshot's name list is the crates its index files know, and `agm plan` says so.
- **The popularity list** (phase 2c, E1): the same pass, read on to its last table, gives each crate's all-time downloads, and each version's `.crate` size and downloads in the 90 days ending on the dump's own day (from `version_downloads.csv`, counted against `metadata.json`'s time, never the clock). It is kept as one blob, `cargo-popularity/1`, a planning input a sign host rebuilds a selection from: UTF-8 lines `agm cargo-popularity/1`, `dump <RFC 3339>`, `window <first day> <last day>`, then `crate <name> <all-time> <recent>` sorted by name, each followed by its `version <num> <size> <recent>` lines sorted by version text; a crate's `recent` is its versions' sum, and the parse is strict (`agm_src_cargo::popularity`, its golden test, and the dump fixture's). A version whose text no `.crate` URL can carry is left out and counted. The dump of 2026-12-17 gave 110 MB (`docs/refs/cargo.md` §2).
  - **Measured 2026-12-13:** 2.3 GiB gzipped, downloaded in 54 s and read in about a minute of CPU ([`docs/refs/cargo.md`](docs/refs/cargo.md) §2), so a names refresh costs a few minutes every seven days by default.
  - Phase 2c reads the same dump for popularity (all-time, 90-day and per-version downloads): the reader streams the rows to a visitor, and the names are just one visitor of it.

## 10. Configuration (sketch)

```toml
# A repository is the unit of history, closure and budget (protocol §1): a view of an
# upstream. A repository without `from` is its own upstream, under its own name.

[repository.crates-top5000]
kind      = "cargo"
budget    = "150GiB"
roots     = [{ rank = "recent", top = 5000 }, { rank = "all-time", top = 3000 }]
versions  = { policy = "cover-recent", threshold = 0.9, max = 4 }
stick     = 26                                                # snapshots a version stays after it is last chosen
dev_deps  = false
pins      = ["serde@=1.0.210", "tokio@1.40", "rustls@0.23"]   # forced in, with closure
hold      = ["openssl-sys@=0.9.103"]                          # exactly this version only
exclude   = ["windows-*"]                                     # never a root
drop      = []                                                # removed at once, overriding stick
lockfiles = ["inputs/**/Cargo.lock"]                          # operator-provided, online

[repository.pypi-main]
kind         = "pypi"
budget       = "200GiB"                                                     # H10
roots        = [{ rank = "recent", top = 5000 }]                            # H10: the 30-day list
versions     = { policy = "latest-per-major", max = 2 }                     # H10: no cover-recent
exclude      = ["types-*"]                                                  # H10
targets      = [{ python = ["3.11", "3.12"], platform = ["manylinux_2_28_x86_64"] }]
extras       = { default = "all", deny = ["all", "dev", "test", "docs"] }   # H5
pins         = ["numpy==1.26.4", "django>=4.2,<5"]                           # H5
requirements = ["inputs/**/requirements*.txt", "inputs/**/uv.lock"]         # H4, H5

# Upstreams are what is downloaded, once (decision 38). Suites are templates:
# `{release}` expands to each release; a suite without it is one suite.
[upstream.debian]
kind       = "apt"
releases   = ["bookworm", "trixie"]
archives   = [
  { url = "https://deb.debian.org/debian",
    suites = ["{release}", "{release}-updates", "{release}-backports"] },
  { url = "https://deb.debian.org/debian-security", suites = ["{release}-security"],
    also = ["https://security.debian.org/debian-security"] },
]
components = ["main", "contrib", "non-free-firmware"]
arch       = ["amd64", "arm64"]      # never `all`, which is always added
languages  = "all"                   # or a list; then clients set Acquire::Languages (setup page)
indexes    = ["sources"]             # beyond the defaults: "sources", "contents", "icons", "installer"
keyring    = "/usr/share/keyrings/debian-archive-keyring.pgp"   # verifies every suite on the fetch host
# Archives are fetched over https://; clients keep their http:// sources (decision 33).

[upstream.debian.release.trixie]      # narrows one release, never widens
suites = ["{release}", "{release}-updates", "{release}-security"]
arch   = ["amd64"]

[upstream.ubuntu]
kind       = "apt"
releases   = ["noble", "resolute"]
archives   = [
  { url = "https://archive.ubuntu.com/ubuntu",
    suites = ["{release}", "{release}-updates", "{release}-backports"],
    also = ["https://fr.archive.ubuntu.com/ubuntu"] },      # the country mirror installers write
  { url = "https://security.ubuntu.com/ubuntu", suites = ["{release}-security"] },
  { url = "https://ports.ubuntu.com/ubuntu-ports",          # each archive gives the configured
    suites = ["{release}", "{release}-updates", "{release}-security"] },   # architectures its Release lists
]
components = ["main", "restricted", "universe"]
arch       = ["amd64", "arm64"]
keyring    = "/usr/share/keyrings/ubuntu-archive-keyring.gpg"

[upstream.vscode]                     # no {release}: one suite for every release
kind       = "apt"
archives   = [{ url = "https://packages.microsoft.com/repos/code", suites = ["stable"] }]
components = ["main"]
arch       = ["amd64"]
keyring    = "keys/microsoft.asc"

# Repositories are views: what sites receive, each from one upstream, only narrowing it.
[repository.debian-13]
from     = "debian"
releases = ["trixie"]                 # full by default

[repository.debian-13-dev]
from     = "debian"
releases = ["trixie"]
mode     = "subset"
pins     = ["build-essential", "git", "curl"]
# indexes    = ["sources"]
# build_deps = true                   # and what `apt-get build-dep` needs for their sources (B29)

[repository.ubuntu-lts]
from     = "ubuntu"                   # every release and architecture of the upstream
roots    = [{ component = "main" }, { rank = "popcon-inst", top = 8000 }]   # not built yet

[repository.vscode]
from     = "vscode"
mode     = "newest"                   # the newest 3 of each package; the index unchanged
versions = 3

[repository.rust-toolchains]           # the one online rustup repository (decision 52)
kind       = "rustup"
toolchains = [{ stable = "latest-n", n = 4 }, "1.75.0", "nightly-2026-11-01", "beta"]  # explicit/dated/latest-N/tracking; point releases count separately (decision 48)
hosts      = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]  # required, distinct; no native default; Windows triples use .exe
targets    = ["wasm32-unknown-unknown", "x86_64-unknown-linux-musl"]     # default []
profile    = "default"                # minimal | default (default) | complete; unavailable applicable names fail together (decisions 51, 53)
components = ["rust-src", "rust-analyzer", "llvm-tools"]                  # default []; renames and wildcards applied
formats    = ["xz"]                   # default; xz+gz allowed, gz-only refused with xz, gzip `else url` fallback without xz, zst refused (decisions 49, 54)

[repository.uv-python]
kind     = "uv"                                                          # H8
versions = "latest-n:3"
pythons  = ["3.10", "3.11", "3.12", "3.13", "3.13t"]
triples  = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]

[repository.git-rust]
kind          = "git"
repos         = ["github.com/rust-lang/rust", "github.com/tokio-rs/tokio"]
from_packages = "crates-top5000"        # later: also the source repos of crates in that repository
lfs           = "tips"                  # tips | tags | all | none (§8.3)

[repository.git-data]
kind  = "git"
repos = ["github.com/example/datasets", "gitlab.com/gitlab-org/gitlab-runner"]
lfs   = { default = "tips", "github.com/example/datasets" = "all" }
lfs_servers = ["lfs.example.org"]       # hosts of other LFS servers that a .lfsconfig may name (§8.3)

[repository.release-assets]
kind   = "github-release"
# Defaults: tags = "latest", files = ["*"]. latest/latest-n/globs skip drafts and prereleases;
# explicit tags may select prereleases. Empty glob matches and listed-asset 404 preserve the old selection.
# Optional GITHUB_TOKEN is API-only; without it the shared fetch-host budget is 20 calls/hour (decisions 44-47).
assets = { "git-lfs/git-lfs"    = { tags = "latest-n:2", files = ["*linux-amd64*", "*linux-arm64*"] },
           "BurntSushi/ripgrep" = { tags = "latest", files = ["*x86_64-unknown-linux-musl*"] },
           "example/project"    = { tags = ["v2-*", "v1.0.0-rc1"], files = ["*linux*"] },
           "example/other"      = { tags = "latest-n", n = 2, files = ["*"] } }

[repository.misc]
kind = "http"
urls = ["https://example.org/some/file.tar.gz"]

# Feedback-free update streams (protocol §5.6).
[channel.weekly]
cadence = "weekly"
overlap = 4
seed    = "quarterly"

[channel.monthly]
cadence = "monthly"
overlap = 3
seed    = "yearly"

[sync]
fetch_concurrency = 8         # requests at once per host (B25, R61), 1 to 64; 64 over all hosts

[history]
retention          = "180d"   # transitions and roots per repository
metadata_retention = "3y"     # structural blobs, for recovery
keep_catchups      = false    # protocol §4.0

[feedback]
max_repair         = 500      # files repair lines may ask for in one run, 1 to 10,000 (protocol §4.5)
```

**Upstreams and views, as parsed** (B18). A view (`from`) takes `mode` (`full`, the default, `subset`, or `newest` with `versions`, B16), `pins`, `build_deps` (B29, a subset with `sources`), and the narrowing fields `releases`, `suites` (templates, as the upstream writes them), `components`, `arch`, `languages` and `indexes`; `kind` may be left out, and if given must be the upstream's. A cargo upstream takes `base_url` and `names_refresh`; a cargo view takes the selection fields below. A repository without `from` takes both sets, as before. `agm config show` prints each upstream's releases with their archives and suites as the templates expand, and what each repository keeps.

**Upstreams, as synced** (B19). `agm sync` syncs each upstream once, with all its views: each apt suite is verified once and each URL asked once, however many views carry them, and each view's selection is then written from that one state, so two views of one suite list the same `dists/` files. An apt index or a `.crate` file already in the store under the SHA-256 that `Release` or the index `cksum` gives is not asked at all (§3.5): the same suite served by two archives, as Ubuntu's `-security` pocket is, downloads each index once, and a second sync asks only for `InRelease`, `Release`, `Release.gpg` and the cargo index files. A view that fails (a suite that does not verify, a pin that cannot be selected) keeps its previous selection; the other views of its upstream are written.

**The `cargo` fields.** A `cargo` repository takes `pins`, `hold`, `lockfiles`, `dev_deps` and `drop`, plus `base_url` and `names_refresh` (the db-dump interval, default `7d`; A7) on its upstream or on a repository without `from`, and since E5 the popularity fields: `roots` (a list of `{ rank = "recent" | "all-time", top = N }`, each ranking once, `top` 1 to 1,000,000 and 5,000 by default), `versions` (`{ policy, max, n, threshold }`, each field only with the policy that takes it; `threshold` a share up to 1 in thousandths, 0.8 when left out for `cover-recent`; `VersionPolicy::POPULAR` by default, decision 42), `exclude` (crate name patterns with `*`, `?`, `[...]`), which need `roots`, and `budget` (a size) and `stick` (0 to 10,000 new snapshots, 26 by default), which any selecting view takes (a full view refuses them). A view with `roots` or `mode = "full"` makes the sync keep the popularity list (E1) beside the names. An apt repository still refuses the popularity fields by name. `mode = "full"` (E7) mirrors every version of every crate the dump lists, yanked ones included, less the crates `drop` names; it takes `drop` only, plus `base_url` and `names_refresh` on its upstream (or on the repository when it has no `from`), and refuses the fields that select. Its data phase comes after the subsets' (B23), and the space check counts its bytes from the popularity list's sizes; a crate whose index file is gone since the dump is a note. A pin or a hold is written `name@requirement` in Cargo's syntax: `tokio@1.40` is a caret requirement, `serde@=1.0.210` an exact pin. A `hold` takes any requirement and allows only versions that match it (resolution takes the newest), so `hold = ["tokio@1.40"]` allows 1.40 and later 1.x where `hold = ["tokio@=1.40.5"]` allows one version. The crates a lockfile names are forced in like pins (A3 reads them, A4 selects), and `drop` names crates, not globs.

**The `rustup` fields (F3 implemented; decisions 48–55 approved 2026-12-19).** Exactly one independent `rustup` repository is allowed, with no `from`; all distinct rustup roots overlap on a site (decision 52). It takes required non-empty distinct `toolchains` and `hosts` (1–1,024 each), optional distinct `targets` and `components` (default empty, at most 1,024 each), `profile` (`minimal`, `default` by default, or `complete`), and `formats` (default `["xz"]`, or distinct `xz`/`gz`). Inline `latest-n` takes 1–1,024; unknown fields, duplicates and native-host implicit defaults are refused. Hosts select both profile components and current/archive installers. Decision 48 takes the last N exact dated channel entries from the online-only `https://static.rust-lang.org/manifests.txt`, counts point releases separately, serves dated and versioned manifests for each selected release, gives only the newest selected release of each tracking channel its canonical alias, and gives explicit version/dated-only selections only their own paths. Decision 55 makes every required alias and its own `.sha256`/`.asc` mandatory. Decision 49 also implements gzip's `else url` fallback when xz is absent; gz-only with xz remains refused, and decision 54 fails closed on selected zst. Decision 50 always carries current and `release-stable.toml`-named archive installers for every host with verified sidecars, plus the release file and `sh.rustup.rs/`; no older archives or extra switch were added. Decision 51 allows `complete` but decision 53 fails before payload download naming every unavailable explicit/applicable component and target, without silent skipping or a force override. Explicit partial/beta aliases are checked for actual version compatibility. The authoritative online-only selection, its bounds and commit/GC/verify rules are in §3.5 and §9.2; the setup page is F5, below.

**The `github-release` fields (F2, implemented 2026-12-19).** A `github-release` repository takes a non-empty `assets` map of `owner/repository` to `{ tags, files, n }`. Defaults are `tags = "latest"`, `files = ["*"]`; `tags` also takes a list, `latest-n:N` or `latest-n` with `n`, explicit tags and safe globs, and `files` takes asset-name globs. Unknown fields and normalized duplicate asset keys are refused. Decision 45 skips drafts/prereleases for `latest`, `latest-n` and tag globs, while explicit tags may select prereleases and drafts have GitHub's API visibility. Decision 46 fails and preserves the previous selection on an empty tag/asset glob or listed-asset `404`. The API uses typed serde metadata, ETags/Link caching, `Accept: application/vnd.github+json` and version `2022-11-28`, with no per-asset calls or retry loop. Metadata redirects are rejected before auth/rate recording or parsing; asset redirects remain supported. Decision 44's shared fetch-host file permits 20 unauthenticated calls in a jiff hour, recorded before each call. Decision 47 reads optional `GITHUB_TOKEN` at sync time, keeps it only in memory and sends it only on the initial `api.github.com` request, never to assets/redirects/storage or any state/log; authenticated response limits replace the 20-call cap, and `403`/`429` fails once with reset/`Retry-After`. Assets use exact canonical `browser_download_url` values validated before I/O, through HTTPS redirects, with digest/size checked before storage and against the known index on 304. Index changes are staged until selection success; null digests are hashed on arrival. Signed storage URLs and URL queries are never stored or logged. Owner/repository segments and tags/assets are restricted to `[A-Za-z0-9._+-]` (100/100/255 bytes), explicitly refusing `/`, non-ASCII, `%`, spaces and `.agm-`; `updated_at` is unused and content type uses the extension default. Snapshots serve only the original `github.com` payload path directly, and roots record `repositories` so overlap is per owner/repository (protocol §3.1). `/archive/` remains excluded. Recorded L1 fixtures total 104,840 bytes and F2 spent zero additional API calls; all automated tests are offline.

Layered CI budgets (normal CI offline/loopback only with committed small fixtures and no `AGM_*_FIXTURES`; small artificial/recorded fixtures; large/live hand-run or separate manual L2/L3/scale workflow, the only place L2 is cached) are implemented by R81; numerical guardrails and measured-versus-proposed status are in `docs/refs/README.md`.

## 11. Implementation

### 11.1 Dependencies

| Need | Choice | Note |
|---|---|---|
| async runtime, HTTP client and server | `tokio`, `hyper`, `hyper-util` | one stack for both sides |
| HTTP client roots | `rustls-native-certs` | the online host's own trust store, so an operator's proxy CA works; `webpki-roots` would freeze the roots into the binary |
| configuration | `serde` (derive) and `toml` | `agm.toml` (§10), with unknown fields refused |
| TLS and certificates | `rustls` with the `ring` provider; `ring` also backs `rcgen` and `x509-parser` | **the one C exception:** `ring` compiles vendored C and assembly (BoringSSL-derived) with `cc`. It needs a C compiler at build time, but no system library and no cmake (unlike `aws-lc-rs`). Kept for maturity over the pure-Rust providers (`rustls-graviola`, `rustls-rustcrypto`), checked 2026-12-11. |
| certificates | `rcgen` | |
| hashing | `sha2` | |
| dates and times | `jiff` with `default-features = false, features = ["std"]` (2 crates) | every timestamp and duration: RFC 3339 parsing and printing, signature age, certificate validity. `time` stays only because `rcgen` takes `time` values; `agm-pki` converts at that call. No hand-rolled calendar code. |
| bundle and upstream signatures | `pgp` (rPGP) with `default-features = false, features = ["pqc"]`; upstream RSA and EdDSA need no other feature (check C4) | OpenPGP v6, ML-DSA-65+Ed25519 (§4). About 157 crates in total, no C. Chosen over `sequoia-openpgp` (about 172 crates), whose pure-Rust backend Sequoia itself still calls "not production ready" |
| formats | `serde` and `serde_json` for CJSON (§1 of the protocol, decision 43): documents are serde types, written through `agm_core::cjson::Formatter` and read with derived strict types | the formatter is `agm-core`'s own, so no document is ever written in a non-canonical form: it refuses floats, negative integers and integers from 2^53, writes no whitespace and escapes as JCS; the field order is the type's, which is the format's |
| version requirements | `semver` (no dependencies) | the Cargo rules of §6; other ecosystems plug in through the planner's `Ecosystem` trait |
| Python's rules | `agm`'s own code, with `regex` and `url` allowed (decision 59); H3 needed neither, and H4 reads the lockfiles with `toml` | PEP 440 versions and specifiers, PEP 508 requirements and markers, wheel tags; `toml` (already here) reads `uv.lock`, `pylock.toml` and `pyproject.toml` |
| decompression | `flate2` (miniz_oxide backend); `lzma-rust2` with `default-features = false, features = ["std", "xz"]`, decoding only (the owner's choice, 2026-12-14; its one dependency is `sha2` 0.11, beside the tree's 0.10, with `digest` 0.11 and its four small helpers, all pure Rust; `cargo deny` passes) | Debian ships `.gz` indexes; rustup `.tar.xz` and Python archives are stored as-is, never unpacked; xz because Debian's security suite lists `Packages` only as `.xz` (`docs/refs/apt.md` §1.2). bz2 is never decoded: only Debian's translations use it, and they are carried, not read |
| transport archives | `zip` with only pure-Rust deflate (about 20 crates); `tar` for reading and writing (about 5); `infer` for magic-byte detection | ZIP is the default; entries are stored or deflated at level 1, decided per entry; the list of already-compressed types stays ours |
| CLI | `clap` (derive) + `clap_complete` | `--help` everywhere, and shell completions (bash, zsh, fish, PowerShell) from `agm completions <shell>` |
| ISO images | external `xorriso`, optional | only for `agm iso`; volumes are laid out for ISO 9660 + Joliet anyway (protocol §5.8) |
| Git | system `git` binary | transfer (bundles) and serving (`http-backend`); cgit or gitweb for browsing |
| Git LFS | own batch-API client and server | no `git-lfs` binary needed on the mirror |
| store database | `redb` | pure Rust, 3 crates in total, transactional, single file; readers never block the writer, so serving continues during import. Small blobs and all metadata (§3.1). SQLite was ruled out: `rusqlite` bundles C code (15 crates). |

The only external runtime dependency is `git`, plus `xorriso` if ISO images are produced by `agm` itself.

**F3 adds no new workspace package or production backend.** `agm-src-rustup` uses the existing `serde`/`toml` stack and pure Rust planning. Its optional `testing` feature alone enables the already-present `tar`, `flate2` and `lzma-rust2` encoder features to generate deterministic artificial fixtures; those encoders and `agm_src_rustup::testing` are test-only and are not in the normal source-crate build. Existing `flate2` feature unification in test builds preserves R81's `client_fixture` byte-for-byte (6,084 bytes total, 3,913 studied bytes), now pinned by golden hashes. The separate strict-parser `pipeline_fixture` models the real Windows bare-hash sidecar and measures 24,689 bytes total/4,752 studied bytes; installer and script payloads in both artificial fixtures are stand-ins, not upstream or installer-execution evidence.

**Considered and not taken.** `salsa` (incremental queries, as in rust-analyzer), for the planner (2026-12-17, E10). It pays off in a long-lived process whose inputs change a little at a time; `agm` plans in a command that starts and ends, and salsa keeps nothing across runs. It memoizes every query result, which is the planner's memory problem, not its cure; closures over a dependency graph with cycles are its hardest case; and it brings a sizeable tree of crates for about a hundred lines of our own. Its two useful ideas, interning (versions as `u32`) and computing once per run, are in §6.2. If planning across runs ever needs to be incremental, a cache of settled closures keyed by the digest of the index state does it deterministically.

### 11.2 Workspace layout

```
crates/
  agm-core/       blob store, CJSON, snapshot roots and tree nodes, repository histories, transitions,
                  volume.json, bundle ids, readable names, state and repair lines, refs and have
                  lists, report.json; per-kind path rules (`served`), upstream URLs as paths
                  (`url`), bounded reads and atomic writes (`fsio`)
  agm-archive/    ZIP transport writer (per-entry compression), bounded ZIP/tar/directory reader,
                  resume check
  agm-export/     channel releases and seeds: volume layout, archives, volume.json, read-back
  agm-import/     staging, settling, holes, applying transitions, activation, GC, verify
  agm-sign/       OpenPGP signing and co-signing (rPGP), trust store, groups and quorum policy
  agm-pki/        offline CA, leaf issuing, client trust-setup generation
  agm-serve/      HTTPS server, SNI certificates, tree lookup, overlays, git http, logs
  agm-plan/       deterministic planner, closure, budget, reports
  agm-online/     the online side: configuration, online directory, the two-phase sync of each
                  upstream (apt, cargo, github-release, rustup, http), plan, export, trust
                  statements, authoritative online selections, online GC and verify
  agm-fetch/      the fetch engine: one runtime, limits per host and over all, results in job
                  order; the HTTPS client behind the `http` feature (decision 39)
  agm-site/       the site side: init and serve setup, trust store, groups, policy and trust
                  chain, import and the landing directory, subscriptions, status and holes,
                  validity, the static tree and web configuration, bootstrap and self-update,
                  copies, parts, ISO images and backups; the test signing key behind `testing`
  agm-src-http/   the async `Fetcher` trait, conditional and resumable downloads, fetch index
  agm-src-cargo/  index files, the overlay filter; lockfiles and the registry behind `online`
  agm-src-pypi/
  agm-src-apt/    Release, Packages, Sources; index choice, closure, newest-N, the plan
  agm-src-git/    (incl. LFS)
  agm-src-rustup/ strict TOML v2 manifests, channel/alias and component selection, sidecar
                  syntax and raw snapshot paths; deterministic fixture encoders behind `testing`
  agm-src-uv/
  agm-src-ghrel/  GitHub release assets
  agm-testutil/   test support (temporary directories), a dev-dependency only
  agm/            CLI binary: arguments and printing; its `tests/`: crash, determinism, golden
                  formats, and `e2e/`, the end-to-end flows, the scale checks (C5, B9, B11), the
                  shrunk suites and the `agm serve` benchmark, through `agm-online` and `agm-site`
```

**The online core is a library** (R58, the review of 2026-12-15, F1). `agm-online` holds what runs on the online host, so tests under its `tests/` drive sync, plan and export without the binary, and later binaries or harnesses can link it. Its errors are typed (`agm_online::Error`): the variant says what failed (the configuration, a file of the online directory, the store, a fetch with its URL and HTTP status, what an upstream serves, a view's selection, a plan that needs a sync, an export, the space for the data phase, a trust statement), with what a caller acts on beside the message; only `main.rs` turns them into text. Private parsers (the configuration, a selection, the db dump) build messages that the boundary wraps in their variant. **The site side is a library too** (R67, decision 41). `agm-site` holds what runs on a site and on the media between: setup and serving, the trust store with its groups, policy and chain, import and the landing directory, the repositories' states (subscribe, status, activate, holes), validity, the static tree, bootstrap, and copies, parts, images and backups. Its errors are typed (`agm_site::Error`) as `agm-online`'s are: a variant per area (the store, a repository with no state or one already subscribed, trust, a volume, an import, the static tree, bootstrap, setup, an access log, a landing directory, and a backup's or a copy's list of problems), each with its message; the modules still build their messages as text, and each public function wraps them in its variant. `main.rs` parses arguments, calls one function per site command and prints its lines. The signing key the tests share is `agm_site::testing`, behind the `testing` feature, which only dev-dependencies turn on, so the binary never holds it. The end-to-end tests, split by flow (R60), and the scale checks are one integration test of the root package, `tests/e2e/` (R69): they drive the online side through `agm-online` and the site through `agm-site`, so the binary holds only its argument tests, and the release-only checks run as `cargo test --release --test e2e <name> -- --ignored`. R81's tiny apt/rustup client fixtures add no dependency: they use the existing `tar`, `flate2` and `lzma-rust2` development dependencies, no `unsafe`, and fixed test timestamps rather than clock reads.

**One sync interface per kind** (R59, the review of 2026-12-15, F3). Each kind implements one trait in `agm-online`, `UpstreamSync`, for an upstream and its views: the metadata phase, what the data phase still needs (bytes, or files of unknown size), a view's data phase, its lines in the report, and a view's plan. The sync loop (`sync::run`) orders upstreams and views and calls it, and so does `agm plan` (`release::plan_upstreams`); neither names a kind. One function maps each kind of configuration to its adapter (`kind::adapter`); an `http` repository is an upstream of its own whose URLs are its data phase. The kinds reach the network through `sync::Fetch`, an object over the engine and the store writer, so their code names no fetcher type. A test adds a kind that no configuration has, with a fake upstream, by one adapter and the arm that makes it, and the same loop syncs and plans it.

**The rustup adapter has an authoritative generation boundary** (F3). `agm-online/src/rustup.rs` resolves and verifies every alias sidecar-first, aggregates applicable availability failures, downloads actual leaves and writes the bounded `rustup-selection/1` document described in §3.5/§9.2. The fetch index is saved first as a revalidation cache and the selection atomically renamed last; `plan`, GC and verify never substitute a newer index for that selection. GC retains its leaves and online inputs, including across the old-selection crash window, and verify repairs from its exact URL/hash/size. Upstream/view failures remain contained with the previous selection, while local configuration/I/O/store/state failures propagate. The shared fetch path tells the two apart for every kind (R82, above).

**One description per kind** (R57). What a kind declares about its paths is in `agm_core::served` alone: its fixed index host, the leaves that travel structural, the paths only an overlay answers, the overlay's input, and its files' readable names and extensions (protocol §3.3, §5.2). Serving, the static tree, export and the import overlay call it, and one test checks on a stored tree, for every kind, that the four agree. Rustup channel manifests/their sidecars and `release-stable.toml` are structural; components, installers/their sidecars and the script are payload. The script's `sh.rustup.rs/` dot path keeps its served URL while its export-only readable name is `rustup-init.sh`, including when the export walk supplies a leading slash. A site's import uses `agm-src-cargo` without its `online` feature: the overlay filter and the closure check, and the planner's version rules (`agm-plan`, which needs only `semver`), but not the lockfile parser, the registry or `toml`.

The crates are not published (`publish = false`). They are dual-licensed `MIT OR Apache-2.0`, like Rust itself (decision 31): `LICENSE-MIT` and `LICENSE-APACHE` at the root, the `license` field of every crate, and `cargo deny` checks them like third-party code.

### 11.3 Phases

[`docs/review-plan.md`](docs/review-plan.md) reviewed the phases after phase 1; its order was adopted as decision 23.

Each phase ends with its tests passing and the docs matching the code. Each phase closes with the L3 check of its kinds (`docs/refs/README.md`), and between phases each kind in use is checked at L3 every quarter. Checks are investigations whose result may change the plan. They run at the start of the phase that needs them, and their outcome is written into this document.

**Execution order under decision 32:** phase 3 without `uv` (`github-release`, `rustup`, F3–F8) → phase 5 (git) → D5 → phase 4 (PyPI and `uv`). The section order below follows phase numbers, not execution order; phase 4 is listed before phase 5 only for numbering.

**CI feasibility (2026-12-19, R81 implemented and acceptance fixes validated):** the review found about 360 MB of live apt fixtures and ignored B9/B11/B29 scale tests in push/PR CI, plus the roughly 2.5 GB cargo names dump in `scripts/refcheck-cargo.sh`. Normal CI has no `AGM_*_FIXTURES`, live fixture fetch or ignored scale step; tests use committed small real metadata/excerpts, generated artificial payloads and loopback servers. The tiny real apt **download** smoke measures 1,783 offered fixture bytes/3 requests with explicit 16 MiB/100-request ceilings. Real rustup 1.29.4 install + target-add measures a 6,084-byte generated fixture, 3,913 actual served response bytes/6 requests (xz components 352–432 bytes), proving the phase-3 approach without F3. Exact six paths/count are asserted only on 1.29.4; other versions must succeed within the ceilings and report version-dependent actual sequences/bytes from `open_range`. `.github/workflows/heavyweight-apt.yml` is `workflow_dispatch`-only: it fetches pinned apt L2, keys the cache on `fetch.sh`, `fetch-lib.sh` and both `subset-curl.txt` files, runs non-ignored real metadata/client tests and serial ignored B9/B11/B29. Proposed, not R81-measured thresholds are 500,000,000 reported bytes, 1,000 curl calls + redirects, 8 GiB scratch, 4 GiB RAM and 60 minutes. Byte/request thresholds are **AFTER-THE-FACT TRIPWIRES, not hard caps**; one response/redirect chain may cross one. Failure status/metadata is logged before failure, retries are disabled, and the count is not packet-level wire accounting. Local same-workspace reruns skip size/hash-correct files; fresh hosted reruns start empty unless a complete cache was saved/restored because `actions/cache` saves only successful jobs. Timeouts bound job/steps; scratch/RAM are printed rather than cgroup-limited. Offline loopback tests cover failure, redirects, tripwires and warm skips. The cargo L3 script requires `AGM_ALLOW_HEAVY_REFCHECK=1` and was not rerun. Existing recorded fixtures measure 738,383 bytes (apt), 2,731,987 bytes (cargo) and 1,283,623 bytes (rustup real L1 including README), so the current-kind 3 MiB ceiling remains a proposal, not a claim that the old 2 MiB proposal passed or a universal pass guarantee. Full measured/proposed details are in `docs/refs/README.md`; both workflows ran on GitHub on 2026-12-30 and passed (R35, R65); actionlint has not been run. At R81 the F2/F3 owner-open decisions were unchanged; F2 has since implemented decisions 44–47. F3 now implements decisions 48–55, with independent-review corrections applied; its full-workspace gate passes.

#### Phase 1a: the core loop, feedback-free, with the generic URL source

Goal: one machine with an online store and two offline stores, exchanging channel releases end to end.

*Status (2026-12-11): done.* The end-to-end loop runs for the `http` kind: `sync`, `plan`, `export`, `sign`, `import` and `serve`, tested with two sites, a skipped release and a seed (`src/e2e.rs`).

| Item | Status |
|---|---|
| workspace, clippy `pedantic`, `deny.toml`, CI (build, test, clippy, fmt, `cargo deny`) | done |
| `agm-core`: store, CJSON, roots, trees, histories, bundle ids, `volume.json`, `tid`, carry transitions, names, state and repair lines | done |
| `agm-archive`: writer with per-entry compression, bounded reader, resume | done |
| export: volume writer, carried set (protocol §5.1), read-back, `agm copy` | done |
| export: channel releases and seeds (overlap), `agm export` | done, streaming, split across volumes by `--volume-size` with carry transitions; `--media` sizes and checks them for exFAT, NTFS or ISO |
| `agm-import`: staging, holes, transitions, activation, GC, `verify`, `backup`, signature check | done, streaming; site histories may skip numbers (protocol §5.6); staged volumes are kept, so a transition waiting for its base or its carries applies in the run that brings them; every import prunes staging (applied copies, volumes past `--pending-retention`), `--drop-pending` empties it, and GC keeps what waiting volumes reach |
| `agm-sign`: signing and `agm cosign`, trust store, groups and quorum policy (`trust/groups.json`, `trust/policy.json`, `agm trust add --group`, `agm trust set-policy`), age bound per signer; `agm keygen [--hedge]`, the SLH-DSA-SHAKE-128s subkey signing beside the primary key, cross-checked with `sqv` 1.6; trust statements with epochs (`agm statement add|sign`, carried by every volume, applied before the volume's signatures, loosening held for `agm trust accept-policy`); manual digest (`agm sign` prints it, `agm import --expect-digest`) | done |
| online side: `agm-src-http` fetch index and download logic, snapshot building | done for `http`: HTTPS client, `sync` with resumed downloads, `plan`; `agm gc --online` applies `[history]` retention (release bases pinned) and keeps retired snapshots' structure for `metadata_retention`; `agm verify --online` re-hashes every blob, walks the kept snapshots and fetches damaged blobs again where a fetch index still names them; for `cargo` (phase 2a): `sync` of the closure of pins and lockfiles, `plan`, `.agm-names` |
| `agm-pki`: CA, leaves, client trust setup | done |
| `agm-serve`: lookups, overlays, filtered paths, `410`, TLS server | done, `agm serve` with the wishlist and blocked logs, bodies streamed; HTTP/2 negotiated by ALPN (`h2`, else HTTP/1.1); `agm serve --print-dns hosts|dnsmasq|unbound|bind --address <ip>` |
| site, cargo (phase 2a): the filtered index as an overlay, served for filtered paths only; `agm verify` checks its closure | done |
| static serving (phase 2a): `agm static`, `agm static web-config --nginx`, `agm wishlist --from-log` | done; equivalent to `agm serve` for every path, against nginx too |
| apt (phase 2b): `agm-src-apt`, the apt sync and plan, plain HTTP, the grace period, `agm holes --affected`, validity in `agm status` | done; full, subset (with sources and build dependencies) and newest-N views; real apt against `agm serve` and nginx (§11.3, phase 2b) |
| CLI | every phase 1a command is wired |

Written ahead of their phases: the parsers of `agm-src-pypi`, `-git`, `-rustup`, `-uv` and `-ghrel`. They fetch nothing yet. `agm-src-cargo` is in use since phase 2a, `agm-src-apt` since phase 2b.

**The phase 1a commands** (task R5). What each one does with only the `http` kind:

- **Online directory** (`--online <dir>`, default `./agm-online`):

  ```
  agm.toml                  configuration (§10)
  store/                    the blob store (§3.1): blobs, histories, and the fetch index of each upstream or http repository (§3.5)
  ages/<repo>.json          the ages of a cargo repository's live snapshot (decision 40)
  names/<upstream>.json     the crates.io name list a cargo upstream read (A7)
  git/<host>/<path>.git     the bare repositories of the git repos (G2)
  git-bundles/<key>.json    the git bundles packed before (G3)
  selection/<repo>.json     what the sync selected for a repository, but an `http` one
  releases/<channel>.json   the channel's release list (protocol §5.6)
  tmp/                      downloads in progress (§3.5)
  tmp/partial/<url-sha256>  an interrupted download, with `.json` beside it: URL and validator
  ```

  The signing key is not in it: `agm sign --key` names it, so it can live on another host (protocol §9.5).
- **Configuration:** strict, like every document. Phase 1a accepts `[repository.<id>]` with `kind = "http"` and `urls`, `[channel.<c>]` with `cadence`, `overlap` and `seed`, and `[history]` (parsed, enforced with online GC). Any other `kind` is refused as not supported yet, with the phase that brings it.
- **`agm sync`:** for each `http` repository, a conditional `GET` of every URL with the fetch index's validators. A `200` streams to `tmp/partial/`, hashed on the fly, then into the store; the index entry is replaced. A transfer that breaks off leaves its bytes there, and the next `sync` continues it (§3.5); a `200` to that resumed request, or a `206` from another offset, starts it over at once. A `304` keeps the entry. Only `https://` URLs are accepted, because the offline side serves HTTPS only. A failed URL is reported, the others continue, and the run fails at the end.
- **`agm plan [--reference-time T]`:** for each repository, builds the snapshot of its fetch index: one leaf per URL at `host/path` (a trailing `/` is the directory's `.`). `created` is `T` (default: now, to the second); `upstream_point` is the hash of the fetch index. A snapshot with the same tree as the latest one is not recorded; otherwise it is pushed onto the history with `seq + 1`. Selection for the other kinds comes with their phases.
- **`agm export --channel <c> | --seed --to <dir> [--volume-size SIZE] [--reference-time T]`:**
  - **release:** `R_n` is the latest snapshot of every repository. Each repository whose snapshot differs from `R_{n-1}` gets one transition: `bases` are its distinct snapshots in `R_{n-1} … R_{n-overlap}` (`null` if it is in none of them), and `keep` is the result and the newest base. `R_n` is appended to the release list only after the volume is written and read back.
  - **seed:** one transition per repository with `bases = [null]` and `keep = [result]`; the release list is not touched.
  - Payload files come from `carried_files` (protocol §5.1). The volume still needs `agm sign`.
  - Cadence is the operator's schedule (a timer runs `agm export`): the command does not check the calendar.
  - **Volumes** (`agm_export::plan_volumes`): without `--volume-size`, one volume. With it (`4.7GB`, `700MiB`: decimal or binary units), transitions are placed in order, each whole where it fits: in the last volume if there is room, else in a new one. A transition bigger than a volume has its payload files moved into carry transitions (`agm-core` `carry`), one volume each, and travels itself beside the last of them, listing them in `needs`; its structural blobs stay with it (protocol §5.3). Sizes are counted per transition, so a volume can come out smaller than the limit, never larger. One file bigger than a volume is refused; parts (R18) exist only within a volume, for ISO. The history records each transition whole; its carries are only how it travels.
  - Each volume is read back, and one with a file missing or altered fails the export.
  - `--media` (exFAT, NTFS, ISO capacities) sizes and checks the volumes for their medium (protocol §5.8).
- **`agm init --site <label> [--store <dir>]`:** creates the store, an empty trust store, and the local CA (§5.1) under `ca/` (`ca.pem`, `ca.key` mode 0600, `trust-setup.txt` from `agm-pki`: the certificate and one line per platform, to read, not to run), and prints the CA's SHA-256 fingerprint, which client administrators check that file against. The label names the CA and stays local. It refuses a store that already has a CA.
- **`agm serve [--store <dir>] [--listen <addr>]`:** serves the live root of every subscribed repository, with its holes, through one TLS listener (default `0.0.0.0:443`). Hosts are looked up repository by repository in name order, and the first answer other than `404` wins. Requests are logged to `logs/blocked.log` (`410`, with the hash) and, with `--wishlist`, to `logs/wishlist.log` (`404`, mirrored hosts only, protocol §10), one line each. The wishlist is off by default: in mode 0 only a person reads it, and it records which public packages the site's users looked for (R47).
- **HTTP client** (online): `hyper`'s HTTP/1.1 client connection over `tokio-rustls`, the same stack as the server, with the system's root certificates through `rustls-native-certs` (2 more crates, pure Rust: `openssl-probe` only looks for certificate files). Redirects are followed up to 10 times, to `https://` only. Connect and read timeouts are 30 s. One client serves the whole sync on the fetch engine's runtime (`agm-fetch`, decision 39, R61). A connection carries one request at a time and goes back to its host's idle ones when its body has been read to the end, or at once when it has none (a `304`); one dropped half-read is closed. A request takes an idle connection when one is ready, a new one otherwise (B25), so a host has as many as it has requests in flight. Proxies are not supported yet.

**Check C1, before `agm-sign`:** rPGP's security status. Read its `docs/SECURITY_STATUS.md` (it mentions an audit by Radically Open Security), and run `cargo deny check advisories` on the workspace, in particular for the `ml-dsa` advisory rPGP once ignored. Record the result in §4. If it is not acceptable, re-evaluate `sequoia-openpgp` (§11.1).

- **Workspace:** crates of §11.2, clippy `pedantic`, `unsafe_code` forbidden, `cargo deny` in CI.
- **`agm-core`:**
  - hybrid blob store (§3.1): `redb` for blobs under `inline_max` and all metadata, files for large blobs, verification on write, one transaction per applied transition;
  - CJSON; snapshot root and tree-node encoding, including bucket nodes;
  - repository histories, and transitions with several allowed bases (carried set against base roots);
  - deterministic outputs from a declared reference time (protocol §1), deterministic bundle ids;
  - `volume.json` with strict parsing, transition ids (`tid`);
  - carry transitions: a transition bigger than one volume is split (protocol §5.3);
  - readable logical names for exFAT, NTFS and ISO (protocol §5.2, §5.8);
  - state-line and repair-line codecs with check characters (used from phase 6).
- **`agm-archive`:**
  - ZIP writer with per-entry compression (magic-byte detection, sampling, deflate level 1, rewind to stored); `archive = "tar"` and `layout = "tree"` as options;
  - reader for intact, edited, extracted or repacked ZIP/tar and plain directories, with read limits and the path-safety rules.
- **Export:** channel releases (cadence, overlap) and seeds; `--to` a mounted medium or a directory, `*.tmp` then rename, resume, read-back check (protocol §5.8); `agm copy`.
- **`agm-import`:**
  - staging, holes and late copies filling them, staging retention and `--drop-pending`;
  - applying transitions: subscriptions, choosing among bases, falling back to the next candidate, rollback protection, fallback roots;
  - activation through live pointers, `agm activate` for rollback, GC once per run (`agm gc` by hand; since R63 each import run that applied a transition collects the main store, `--watch` passes included);
  - `agm verify` (store invariant), `agm backup` (consistent copy of `store.redb` and the files).
- **`agm-sign`:** single-signer signing with rPGP (ML-DSA-65+Ed25519), the default trust policy, verification at signature time with the age bound, the trust store (epoch 0).
- **Online side:** `agm-src-http` (generic URL source, fetch index, conditional and resumable hashed downloads), snapshot building, histories with retention, online GC with `metadata_retention`, `agm verify --online` (scrub).
- **`agm-pki`:** offline CA (optional name constraints), SNI leaf certificates, client trust-setup generation (DESIGN §5.1).
- **`agm-serve`:** tree lookups straight from blobs, multiple repositories per host, filtered paths served only from overlays, `.agm-` names hidden, `410` for holes with the blocked log, `404` to the wishlist log (recording only, with the name filter), HTTP/2, hosts file and DNS server snippets.
- **CLI** (`clap`, `clap_complete`):
  - online: `sync`, `plan`, `export --channel <c> | --seed`, `sign`;
  - offline: `init`, `trust add|list|revoke`, `subscribe`, `unsubscribe`, `import`, `status`, `holes`, `activate`, `gc`, `verify`, `backup`, `serve`;
  - both: `copy`, `completions <shell>`, and `--help` on every command.

**Tests:**
- golden tests for every binary and JSON format against the spec;
- determinism: with a fixed reference time, the same inputs give byte-identical roots, bundle ids and `volume.json`;
- archive robustness: entries deleted, extracted and repacked, compressed differently, oversized, path traversal;
- store: a crash injected mid-import leaves the previous state intact; `agm verify` catches a corrupted blob;
- signatures cross-checked with Sequoia `sqv`; a backdated signature beyond `max_age` is rejected;
- end to end:
  - weekly releases with overlap 2 into two offline stores;
  - one store skips a release and still applies the next;
  - a store that joined by a seed gets a blob that was dropped and re-added (the carried-set case);
  - a transition split across two volumes, imported in either order;
  - a removed payload file becomes a hole, served as `410`, then a late copy fills it;
  - a replayed old volume is ignored;
  - a seed brings a new store up to date;
  - export straight to a directory standing in for a medium, interrupted and resumed.

#### Phase 1b: trust and transport

*Status (2026-12-11): done.* Every item below is in the code with its tests (`docs/tasks.md`, P6–P14). The ISO round trip runs where `xorriso` is installed, as in CI (R24); elsewhere its test checks the image step's error and skips the rest.

**Check C2, first:** concatenated signatures from several signers. Make two v6 ML-DSA-65+Ed25519 keys with rPGP, concatenate their detached signatures over one file, and verify with Sequoia `sqv --signatures 2`. Also check that rPGP parses the concatenated file. If either fails, store one signature file per signer (`volume.json.<n>.sig`) and update protocol §9.1.

  *Outcome (2026-12-11): passed, concatenation stays.* `agm_sign::tests::check_c2_concatenated_signatures` signs one file with two rPGP v6 keys and concatenates the signatures. rPGP parses two packets and verifies each against its own signer. `sqv --signatures 2` with one `--keyring` per signer accepts the file, `--signatures 3` refuses it, and the same signer twice counts once. Tested with algorithm 30 on `sqv` 1.6.0 (sequoia-openpgp 2.6.0, RustCrypto backend), and with v6 Ed25519 keys on Debian's `sqv` 1.3.0 (sequoia-openpgp 2.0.0, Nettle), which has no ML-DSA: an algorithm 30 key looks unbound to it. The tests use `$AGM_SQV`, else `sqv` on the path, and skip algorithm 30 when that `sqv` lacks it; with `AGM_REQUIRE_INTEROP` set, as in CI, they fail instead. A capable `sqv` for testing: `cargo install sequoia-sqv --no-default-features --features crypto-rust,sequoia-openpgp/allow-experimental-crypto,sequoia-openpgp/allow-variable-time-crypto`. The last feature is acceptable for a verifier on test data, not for signing.

- signer groups and quorum policies, `agm cosign`, trust statements with epochs (`agm statement add|sign`), `agm trust accept-policy`;
- optional SLH-DSA-SHAKE-128s signatures (algorithm 32), `agm keygen --hedge`;
- manual digest check (modes.md §3.1): `agm sign` prints a short digest of `volume.json`, and `agm import --expect-digest` compares it;
- `agm import --watch` with settling (protocol §5.7);
- media profiles (`exfat`, `ntfs`, `iso:<capacity>`), `agm join`, and `agm iso` through `xorriso`; on ISO, payload files of 4 GiB or more cut into parts and joined before scanning, and a volume its medium cannot hold refused (task R18);
- bootstrap directory on the first medium (`agm bootstrap`), and `agm self-update` from the `agm` repository (protocol §9.4);
- **Tests:** concatenated signatures checked with `sqv --signatures 2`; a replayed trust statement is skipped; a site that missed a key rotation catches up from a later volume; a loosening policy waits for confirmation; files arriving shuffled and duplicated settle correctly; ISO round trip when `xorriso` is available; bootstrap of a fresh offline store.

#### Order after phase 1 (decision 23)

Phase 1 hardened trust and transport before any real ecosystem crossed the gap. From here on, each phase brings real content to a real client first ([`docs/review-plan.md`](docs/review-plan.md)). Every phase ends with:

- **a real-client test:** the ecosystem's own client (`cargo`, `apt-get`, `rustup`, `uv`, `pip`, `git`) resolves and downloads against the mirror;
- **determinism:** its sources rebuild byte-identically from their raw inputs in `tests/determinism.rs`, as the split sign host will (protocol §9.5);
- **a real upstream fixture:** the parser written ahead of its phase is run on a current upstream sample first, and the sample is kept as a test fixture;
- **a read of this document against the code**, so the docs match.

Each phase is broken into tasks in [`docs/tasks.md`](docs/tasks.md) before it starts: phase 2a as A1–A18, phase 2b as B1–B29.

#### Before phase 2

*Status (2026-12-20): done at the sizes this machine holds: the small half ran at a million files (R31a, R36), and the large half ran with one blob above ISO's 4 GiB file limit (R40). The combined 100 GB large half was not run; R40 records its payload-throughput extrapolation (decision 28).* Tasks R21–R24 gave the serve node cache and benchmark, a store format version, and the interop tools in CI.

**Check C5, scale:** a synthetic store with a million small blobs and 100 GB of large ones. Time import, export (the carried-set walk, R13), GC, `verify` and serving. Record the result here; anything that does not scale becomes a task before phase 2b.

  *Outcome (2026-12-11): the first runs did not scale; after R25–R30 they scaled linearly. R31a/R36 and R40 later measured the small and large halves separately; the combined full size remains an extrapolation.* `tests/e2e/scale.rs` runs the real pipeline as an ignored test: config, ingest, plan, release, import, a 1% release, lookups, site GC and verify, online GC (`cargo test --release --test e2e scale_check -- --ignored --nocapture`, sized by `AGM_SCALE_*`). This machine (4 cores, 7 GB of RAM, 9 GB of free disk) holds 300,000 small files at most.

  The first run did not scale. From 100,000 to 300,000 files, import grew 5×, site GC 40× and verify 47×, and the site store took 4 times its data. The causes, and what fixed them:

  - redb's page cliff: a value that does not fit in a 4 KiB page costs about 2.5 times its size, and makes small values stored beside it cost 10 to 17 times theirs. The inline limit went from 64 KiB to 3 KiB (R25, §3.1);
  - one transaction and fsync per structural blob (R25), and a file with two fsyncs per staged blob (R26);
  - GC read whole blobs to check them (R27); GC and verify opened a read transaction per blob (R28);
  - redb's cache of 1 GiB per open store (R29), and JSON trees of about 1 KB per listed file (R30).

  Now, with the tiny files of the first run (`AGM_SCALE_VERSIONS=2`):

  | Step | 100,000 files | 300,000 files | First run, 300,000 |
  |---|---|---|---|
  | export, full release | 6.5 s | 18.9 s | 20.8 s |
  | import, full release | 8.3 s | 22.4 s | 133 s |
  | site GC | 0.3 s | 1.5 s | 62 s |
  | site verify | 1.1 s | 2.9 s | 114 s |
  | site on disk (store and staging) | 186 MiB | 346 MiB | 1,600 MiB |
  | lookup, warm | 2.0 µs | 2.8 µs | 3.3 µs |

  With registry-like sizes (the default: 130 B to 40 KB, about 690 MB of index files for 100,000), the 100,000-file run takes 44 s to export, 61 s to import and 14 s to verify. Heap peaks were about 1.3–1.4 KB per file in export and import; R32 removed the copies that remained. R34 measured fjall against redb behind a backend trait (R33) and kept redb; R31a ran the full-count small half and R40 the reduced large half with an extrapolation.

  *R32 (2026-12-12), the file list held once,* measured with a counting `#[global_allocator]` in the scale binary, 100,000 registry-like files (`AGM_SCALE_VERSIONS=300`, `AGM_SCALE_LARGE=0`), before and after on this machine:

  | Step | Before R32 | After R32 |
  |---|---|---|
  | export, full release | 21.8 s, heap peak 215 MiB | 22.1 s, heap peak 148 MiB |
  | import, full release | 44.0 s, heap peak 274 MiB | 41.9 s, heap peak 266 MiB |
  | export, 1 % release | 2.6 s | 1.0 s |
  | plan | 1.6 s | 0.9 s |
  | site verify | 15.7 s | 5.7 s |
  | online GC | 3.7 s | 2.3 s |

  The export peak fell by 67 MiB: `plan_volumes` and `write_volume` now take their transitions by value, so the plan's copy becomes the volume's instead of a second one, and a volume builds its manifest first and derives every later step (the payload index, the structural walk, the archives) from it instead of holding a map beside the plan and the manifest. The import peak fell by 8 MiB: its expected files are keyed by hash now, not by logical path. A history no longer sits in one `redb` value either: an export appends one entry per transition record and `agm plan`, `agm verify --online` and online GC read only the snapshots, which is where `plan` (1.6 s to 0.9 s) and online GC (3.7 s to 2.3 s) stopped loading every file list of a repository (store format 2, §3.1). The other steps do the same work; their times varied between the two runs with the machine's load, and site verify's 15.7 s against 5.7 s is that variance, not a change. What remains at the peaks is redb's page cache (64 MiB per open store) and the volume's own data.

  *R31a (2026-12-12), C5's small half at a million files,* one run each, 4 cores, 7 GB of RAM, 9–21 GB of free disk; the registry-like run is **one-way** (the online store dropped after the export, the site importing from the volume alone, no second release):

  | Step | 1,000,000 tiny | 1,000,000 registry-like, one-way |
  |---|---|---|
  | ingest into the online store | 27.6 s | 247.9 s |
  | plan | 9.2 s | 8.9 s |
  | export, full release | 70.7 s, peak 1,583 MiB | 545.2 s, peak 1,586 MiB |
  | import, full release | 83.2 s, peak 1,455 MiB | 633.9 s, peak 1,387 MiB |
  | online store on disk | 749 MiB | 7,026 MiB |
  | volume | 444 MiB | 695 MiB |
  | site on disk (store + staging) | 598 MiB (326 + 272) | 13,695 MiB (6,875 + 6,820) |
  | export and import, 1 % release | 9.3 s and 8.7 s | — |
  | lookup, cold / warm | 181.4 / 175.9 µs | 193.8 / 184.7 µs |
  | site GC | 14.8 s | 42.8 s |
  | site verify | 10.4 s | 185.7 s |
  | online GC | 17.7 s | — |

  Everything but the lookups scales with the file count, though not all linearly: against the 300,000-file tiny run (export 18.0 s, import 19.6 s, GC 2.4 s, verify 2.8 s, warm lookup 2.7 µs) the million-file tiny run is 3.9× for export and 4.2× for import at 3.3× the files, 6.2× for GC and 3.7× for verify; against the 100,000-file registry-like run (export 23.6 s, import 59.4 s, GC 2.0 s, verify 18.4 s) the million-file run is 23× export, 10.7× import, 21× GC and 10.1× verify at ten times the files. **The lookups break:** 175.9 µs warm at a million tiny files against 2.7 µs at 300,000, and 184.7 µs at a million registry-like files against 2.3 µs at 100,000, with the cold pass no worse than the warm one. The tree's nodes and the store no longer fit the 64 MiB node cache (R21) and the 64 MiB `redb` cache (R29), so every lookup and every GC size check goes back to the store; R36 measures it and fixes it. The registry-like run took 35 minutes end to end and peaked at 14.1 GB of disk (site 13.4 GB plus the volume); the same pipeline holding all three copies would need about 21 GB. Both runs were written on a disk 88–95 % full, which flatters none of the times.

  *R34 (2026-12-12), fjall against redb behind the backend trait (R33),* on this machine, `scale_check` and `bench_serve` with each engine, no large files, one run each:

  | Step | redb, 100k registry-like | fjall, 100k registry-like | redb, 300k tiny | fjall, 300k tiny |
  |---|---|---|---|---|
  | online store on disk | 728 MiB | 657 MiB | 197 MiB | 125 MiB |
  | export, full release | 23.6 s, peak 228 MiB | 22.2 s, peak 192 MiB | 18.0 s, peak 521 MiB | 16.8 s, peak 476 MiB |
  | import, full release | 59.4 s, peak 336 MiB | 37.0 s, peak 368 MiB | 19.6 s, peak 502 MiB | 21.1 s, peak 699 MiB |
  | site on disk (store and staging) | 1,288 MiB | 1,248 MiB | 229 MiB | 117 MiB |
  | site verify | 18.4 s | 18.8 s | 2.8 s | 2.2 s |
  | plan | 0.7 s | 0.8 s | 2.5 s | 2.4 s |
  | online GC | 2.0 s | 1.8 s | 3.8 s | 4.5 s |
  | lookup, warm | 2.3 µs | 3.1 µs | 2.7 µs | 2.8 µs |

  `bench_serve` with 100,000 small files and 256 MiB of large ones, 4 cores, 15 s of load: redb served 28,738 small files a second with the node cache and 9,730 without, 1,765 MB/s of large blobs and 1,125 handshakes a second; fjall 34,220 and 10,380, 1,702 MB/s and 1,174. **redb stays** (decision 28, §12). The measurements were taken with the store 93 % full: both engines wrote the same data, and the difference matters less than the run-to-run variation seen earlier (the same redb import took 41.9 s in the R32 run and 59.4 s here). The fjall backend, its features and its dependency were removed after the decision; the trait stays.

  *R36 (2026-12-14), the caches at a million files,* on this machine, 1,000,000 tiny files (`AGM_SCALE_VERSIONS=2`), no large files, one run each, a 64 MiB database cache throughout. The served tree is **1,012 nodes, 54 MiB encoded**: 1,000 directories of 1,000 entries, nodes of up to 57 KB.

  | Node cache | lookup, cold | lookup, warm |
  |---|---|---|
  | 64 MiB (the old default) | 183.9 µs | 182.6 µs |
  | 128 MiB | 7.2 µs | 4.2 µs |
  | 256 MiB | 6.4 µs | 3.5 µs |
  | 1,024 MiB | 6.2 µs | 4.0 µs |

  The cache keeps half its budget hot, so a tree larger than half the budget is never hot: every warm lookup missed and decoded a 57 KB node again. The **default budget is now 256 MiB** (`agm_serve::cache::DEFAULT_BUDGET`), twice the tree of a million index-like files with room to spare; it is a ceiling, so a smaller site uses less. A second run with the new default gave 4.4 µs warm (the 300,000-file run: 2.7 µs). The database cache was not the cause, and stays at 64 MiB.

  **Site GC** marked each file by a probe of the database in tree order, a random read each once the database outgrows its cache. It now collects the files it reaches and checks them against the store's sorted key list, which the sweep reads anyway: **14.5 s before, 4.4 s after**, on the same build and data (4.4 µs a blob, against 8 µs at 300,000 files). `bench_serve` with the new default: 28,754 small files a second (28,738 in R34), 1,465 MB/s, 1,156 handshakes a second. The million registry-like files (R31a's 42.8 s GC, 184.7 µs lookups, the same tree shape) were not run again: the site alone takes 13.7 GB.

  *R38 (2026-12-14), nodes read in place.* A lookup used to decode a node whole: a `String` per name, a `Vec` per entry's attributes, and a clone of the entry found. `NodeView` (`agm-core::tree`) keeps the encoded bytes and one `u32` offset per entry, found by one validation pass shared with `Node::decode` (the same blobs accepted, the same errors); a name is found by a binary search over the bytes, and an entry is handed out borrowed. The encoded format is unchanged and no crate was added: `zerocopy` would only read the fixed fields, which plain `from_be_bytes` already reads without copying. The serve cache holds views, so a node costs its encoded size and 4 bytes an entry. On one node of 1,000 entries (57 KB): store read 18–23 µs, old decode 223–234 µs, view 114–121 µs, then 64 µs once the validation read each entry's fixed part in one bounds check and scanned a name once (`Node::decode` 161 µs). At a million tiny files, warm lookups:

  | Node cache | R36, owned nodes | R38, views |
  |---|---|---|
  | none | — | 118.8 µs |
  | 64 MiB | 182.6 µs | 68.4 µs |
  | 256 MiB | 4.0 µs | 3.1 µs |

  A miss now costs about a third of what it did; a tree larger than the cache's hot half still misses, so the 256 MiB default stays. Site GC 3.8 s, verify 9.6 s (they decode, which got cheaper).

  *R40 (2026-12-20), C5's large half above ISO's file limit,* one run on this machine (4 cores, 7.6 GiB of RAM, about 20 GiB free before the runs): one 4,097 MiB (4,296,015,872-byte) blob, no small files, one-way import and `iso:bd100`, with `AGM_SCALE_FILES=0 AGM_SCALE_LARGE=1 AGM_SCALE_LARGE_MIB=4097 AGM_SCALE_ONE_WAY=1 AGM_SCALE_MEDIA=iso:bd100 cargo test --release --test e2e scale_check -- --ignored --nocapture`. The measurement used offline Cargo in a disposable copy with a temporary counting global allocator, removed afterwards as in R30/R32; the real workspace keeps `forbid(unsafe_code)`. `scale_check` generates and hashes the input in 64 KiB chunks and inserts it through `WriteTxn::insert_reader`, removing the source after insertion; it never buffers the blob. Export uses the normal 2 GiB ISO parts and `check_written` checks every resulting file. Online GC runs before the online store is deleted; import then has only the volume, staging and main-store copies, asserts an empty payload-hole set, and finishes with a successful verify.

  | Step | Time | Throughput | Heap high-water | Peak RSS (`VmHWM`) |
  |---|---|---|---|---|
  | ingest into the online store | 93.6 s | 43.8 MiB/s | 215,816 B | 8 MiB |
  | export, full release | 66.9 s | 61.2 MiB/s | 330,986 B | 13 MiB |
  | online GC, before the one-way drop | 764 µs | 5,236 kept blobs/s | 295,992 B | 14 MiB |
  | import, full release | 105.7 s | 38.8 MiB/s | 429,248 B | 17 MiB |
  | site GC | 1.343 ms | 2,978 kept blobs/s | 347,379 B | 17 MiB |
  | site verify | 30.9 s | 132.4 MiB/s | 385,611 B | 17 MiB |

  Heap high-water is the requested live bytes through Rust's global allocator, reset to the current live bytes at each phase boundary; it excludes allocator overhead and C allocations, and is distinct from RSS. `Clock` now displays microseconds. GC throughput counts kept blobs, not payload: site `Mark::node` records a leaf hash without reading the leaf, online `reachable` does the same, and both sweeps use the store's key list. GC therefore scales with root/tree/blob count, not leaf bytes. A matching 2 × 4 MiB `iso:bd100` smoke measured 217,246 B ingest, 1,085,935 B export, 296,140 B online GC, 448,179 B import, 347,461 B site GC and 385,693 B verify, with the same RSS peaks; no heap or RSS figure grew at 4,097 MiB (the small export held two blobs rather than one). Its online/site GC took 682 µs/1.614 ms for five kept blobs, against 764 µs/1.343 ms for four above: metadata-scale time tracked the kept-blob count, not the 1,024× payload increase.

  At the measured payload rates, **100 GiB** extrapolates linearly to 39.0 minutes to ingest, 27.9 to export, 44.0 to import and 12.9 to verify, with payload memory bounded by the streaming buffers rather than the blob size. With the same one-large-blob/four-kept-blob shape, GC instead extrapolates to about 0.8 ms online and 1.3 ms on the site, not 25 times those figures; a many-blob 100 GiB case scales with its blob/tree count as in R31a/R36. These are extrapolations, not a claimed 100 GiB run: per-blob, small-file and other metadata costs remain separate from payload throughput.

#### Phase 2a: cargo, explicit

- the cargo source from explicit lists, pins and lockfiles (no popularity yet); closure (§7.3); `drop`;
- `.agm-names` for crates.io; filtered sparse index as an overlay; `agm verify` closure check;
- **static serving** (`agm static`, the equivalence test against `agm serve`, the nginx example, `wishlist --from-log`), with the cargo index as its first large consumer (proposal §5);
- **test:** `cargo fetch` of a lockfile against the mirror.

**Status (2026-12-14): done** (A1–A12, A15–A18; A14 closed it). The real `cargo` resolves and fetches through the mirror with no network, and fails at resolution for what is not mirrored (A11). The static tree answers as `agm serve` for every path, checked against nginx (A12, A17). On the way: the volume carries the whole index as structural (A15), and `.crate` files live at the URL Cargo asks, `…/<n>/<v>/download` (A16).
- **Moved out:** `agm site run`, `/.agm/health`, `/.agm/metrics` and `Cache-Control`, to "When a deployment asks" (A13).
- **Not yet:** the static pool linking the store's own large files instead of copying them (proposal §5.1); `agm ca export` beyond the own-mode certificates `web-config` issues (proposal §7); the blocked log from an access log's `410`s, and its `404`s for apt indexes not carried (B28).
- **Check (2026-12-14):** DESIGN, the protocol and `docs/modes.md` were read against the code; protocol §12 was corrected (a `.crate` file at its download path has no extension, so it is sent as `application/octet-stream`, which Cargo ignores). CI runs A1's fixtures, A6's determinism test and A11's client test in `cargo test --workspace`, with nginx and `AGM_REQUIRE_INTEROP=1`.

**`agm plan` of a cargo repository** (A6) reads the selection and hands `plan_snapshot` the selected versions: the files are `index.crates.io/config.json`, one raw index file per crate, the `.agm-names` leaf and the `.crate` file of every selected version under the base URL's host (by default `static.crates.io`; protocol §3.3). Their blobs are the ones the sync fetched, so hashes and sizes come from the fetch index (apart from the `.agm-names` leaf, whose hash and size come from the names document or are computed), and a file the sync did not fetch fails the plan instead of leaving a leaf out. The upstream point is the hash of the snapshot's file list (paths and hashes), so it names the exact upstream state mirrored — the selection's own hash would not move when an index file gains a version; the same selection, store and reference time give the same root, which `tests/determinism.rs` checks by planning the A1 fixtures twice. Until a sync has written a selection, `agm plan` says `nothing synced yet; run agm sync`.

**`agm sync` of a cargo repository** (A5). One run fetches `config.json`, then the index file of every crate the selection needs — the pins and the lockfile entries first, then the dependencies of the version each requirement resolves to, until no new crate appears — and then the `.crate` file of every selected version, checked against the index `cksum` as it streams. Index files and `.crate` files go through the same fetch path as an `http` repository (DESIGN §3.5), so the fetch index holds their validators and a second sync is all conditional requests. An index file that does not parse stops that repository, naming the file. Every distinct requirement is followed, not only the first one on each crate, since two requirements can resolve to different versions with different dependencies. A pin or lockfile entry the closure cannot serve fails the sync, names what is missing and saves nothing; a version deeper in the closure whose dependency cannot be resolved (often an old one, behind a yanked crate) is left out with a note, and its dependents move to an older complete version (R42). `lockfiles` are globs (`*`, `?`, `[...]`, and `**` as a whole segment), expanded from the online directory by a matcher of `agm`'s own — no glob crate. The selection is written to `selection/<repository>.json` in the online directory (CJSON: the repository and the selected `name`, `version`, `cksum`), which `agm plan` reads to plan the snapshot; `agm sync`'s report names the index files, crates and selection per repository.

#### Phase 2b: apt, full and explicit subset

**A study of the archives, first.** A Debian or Ubuntu suite is much more than `InRelease`, `Packages` and `pool/`: translations, Contents, AppStream (DEP-11) metadata and icons, Ubuntu's command-not-found indexes, `by-hash`, pdiffs, installer files, `Valid-Until`. What the mirror must carry is whatever clients ask for, and a mirror missing a file clients request breaks `apt update` (other mirror tools have shipped with exactly that gap). So the phase starts with a written study, `docs/refs/apt.md`: what each archive publishes, what apt and its companions (apt-file, AppStream, command-not-found, the installer) fetch, and what other mirror tools carry and miss. Its conclusions update protocol §3.3, §7.3 and §9.1 before any code.

*Study done (2026-12-14): [`docs/refs/apt.md`](docs/refs/apt.md), on Debian 13 and Ubuntu 26.04 with apt 3.0.4. The upstream `InRelease` is kept, so every index kind clients ask for is carried (translations, DEP-11 and `cnf` by default), one compressed variant each with its `by-hash` names, never pdiffs; archives are base URLs with the other names they are served under; offline validity is widened on clients with `Valid-Until-Min`; the apt hosts are answered on plain HTTP too (decision 33, B13).*

**Check C4:** rPGP with `default-features = false, features = ["pqc"]` verifies RSA signatures: Debian and Ubuntu `InRelease` and rustup's `.asc`. Test against the real archive keyrings. If not, enable the needed rPGP feature, or verify those with `sqv`, and update §11.1.

*Outcome (2026-12-14): passed for apt; rustup's key is refused, and rustup is checked without it (decision 37).* RSA is always built into rPGP 0.22 (its only default feature is `bzip2`), so no feature is added. `agm_sign::upstream` verifies, against the real keyrings, Debian 13's `trixie` `InRelease` (two RSA 4096 automatic keys and the Ed25519 stable key, SHA-256), `trixie-security` inline and as `Release` with `Release.gpg`, Ubuntu 26.04's `resolute-security` (RSA 4096, SHA-512), and the VS Code (RSA 2048) and Docker (RSA 4096) repositories; the signed text it returns is the `Release` file byte for byte. Three things rPGP does not do, which `agm` does, following `sqv`, apt's verifier on Debian 13:
- **a hash policy:** rPGP accepts MD5 and SHA-1 on RSA and EdDSA signatures. `agm` refuses them, on data signatures and on the self-signatures a key relies on;
- **self-signatures only:** rPGP's `verify_bindings` fails a whole key on any certification it cannot check, and Debian's keys carry certifications by other Debian keys. `agm` checks the newest self-certification, the subkey bindings with their back-signatures, revocations and expiry at the signature's time;
- **GnuPG trust packets:** Ubuntu's `ubuntu-archive-keyring.gpg` has a trust packet (tag 12) after each packet, and rPGP's grouping drops the user ids at the first one. `agm` removes them before parsing.

**Rust's signing key** (`108F 6620 5EAE B0AA A8DD 5E1C 85AB 96E6 FA1B E5FE`, as `static.rust-lang.org` and keys.openpgp.org publish it) has only SHA-1 self-signatures, from 2013 and 2014. `sqv` refuses it ("SHA1 is not considered secure since 2023-02-01"), and so does `agm`. The manifest signatures themselves use SHA-512. Rustup removed its own signature check in 1.26 (2023, PR #3277), so an online check by `agm` would be the only one. So rustup is checked by HTTPS and the manifests' SHA-256, and its `.asc` is carried unchecked (decision 37).

**Disk.** A full suite (Debian main amd64: 100–150 GB) is stored three times on one test machine (the online store, the volume, the site), and the development machine has 9 GB free. So the phase is tested without a full suite:

- **real metadata, few packages:** subset mode with explicit package lists moves into this phase (popcon ranking stays in 2c). A suite's complete real metadata, pinned at a date through `snapshot.debian.org` and `snapshot.ubuntu.com`, and only the payload of a few packages and their closure;
- **real package count, tiny payloads:** a *shrunk suite*, made by a test tool from a suite's real metadata, with every `pool/` file replaced by a minimal valid `.deb` and the indexes rewritten and signed with a test key. Full mode runs on it at the real count of packages and index files;
- **full size:** never on a test machine (decision 28). The disk a full suite needs is computed from the shrunk suite's counts and the suite's measured `pool/` size, and the operator guide states it.

*Shrunk suite (B9, 2026-12-16): `tests/e2e/shrunk.rs`, a test tool.* From the B3 cache, Debian `trixie` + `trixie-security` main amd64 shrink to 107,603 `Packages` stanzas and 72,771 minimal `.deb` files (the installer's `.udeb` files among them), each about 580 bytes, which `dpkg-deb` reads: 179 MB with the kept indexes. A full view's metadata phase over it finds the real counts, 61 indexes (without `sources`: no source file is made) and 71,531 packages, and its data phase would fetch 70,350 files, 41.5 MB, where the real suite has 160 GB. Making the `.deb` files takes about 15 s in a release build and several minutes in a test build, so that test is ignored by default and run in release: `cargo test --release --bin agm the_shrunk_suites -- --ignored`, with `AGM_APT_FIXTURES`. The tool takes the signer as a parameter: `agm`'s own keys are ML-DSA+Ed25519, which apt's `sqv` 1.3 does not take; B10 signs with a v6 Ed25519 key.

*Real clients (B10, 2026-12-16, apt 3.0.4, `sqv` 1.3.0): `tests/e2e/apt_clients.rs`.* An unprivileged apt with its own `Dir` options reaches `agm serve` through a CONNECT proxy. On a subset of `curl` from the real Debian and Ubuntu suites with the real `.deb` files of its closure, `apt update` passes with no warning, DEP-11 included, and `apt install --download-only curl` takes exactly what apt installs on an empty system (66 and 68 packages); a package left out fails at download with `404`. A client with apt-file's targets fails `apt update` against a repository without `contents`, its requests logged as `not-carried contents`, and passes with `Targets-Remove: Contents-deb` in its `.sources` stanza (`Contents-deb: no` there is ignored by apt 3.0.4). On a full view of the shrunk `trixie-security`, past its `Valid-Until`, `apt update` fails ("expired") and passes with `Valid-Until-Min`; `apt upgrade --download-only` on a `trixie` machine then takes 1,808 updates. apt-file and appstream are not installed here: the test gives apt their index targets, which is all they add to `apt update`.

*Scale at the real package count (B11, 2026-12-16): `shrunk_suite_pipeline` in `tests/e2e/scale.rs`,* release build, one run, 4 cores. Debian `trixie` + `trixie-security` main amd64, shrunk (B9; `icons` and `installer` kept, no `sources`), through the whole pipeline:

  | Step | Time | Peak memory |
  |---|---|---|
  | shrink (the test tool) | 11.3 s | 308 MiB |
  | sync, metadata and data: 70,415 files fetched | 34.8 s | 434 MiB |
  | plan: 2 suites, 71,531 pool files | 6.3 s | 389 MiB |
  | export, full release | 7.7 s | 390 MiB |
  | import, full release | 11.3 s | 361 MiB |
  | lookup of each of `trixie-security`'s 2,628 `.deb` | 4.0 µs each | |
  | site GC (108,686 blobs kept) | 0.4 s | |
  | site verify (108,867 blobs) | 1.5 s | |

  Space: the upstream files 170 MiB, the online store 186 MiB, the volume 147 MiB, the site 302 MiB (store 161, staging 141) as measured, which called the import without the end of its run. Beside C5's registry-like million (R31a: export 545 s, import 634 s), a full suite is a tenth of the files, and its time goes to the bytes, not the count: the overheads per file this run measures are small against 150 GB of `.deb` files. *R64 (2026-12-16):* `agm import` already drops the staging copies of what it applied at the end of each run (protocol §6.3 step 8): `run` forgets a volume once none of its transitions can apply, and `import::end_run` then removes every staged blob no remaining staged volume lists. The test had called `import::run` alone; through `end_run`, as `agm import` does, the site is 162 MiB, store 161 and staging 0, and the test asserts that staging holds no blob. The C5 runs above ("store + staging") were measured the same way, before their end of run. So a site needs the suite once, plus during an import the volume's copy in staging; a volume still waiting for its base keeps its own copy until it applies or `--pending-retention` drops it.

The phase:

- Debian then Ubuntu, multi-host dist sets; `InRelease` checked on the fetch host; every index kind the study keeps; grace period; `agm holes --affected`;
- subset mode from explicit lists: `pins`, with closure over `Pre-Depends`, `Depends` and `Recommends`, every alternative, every provider, and `Essential` and `Priority: required` always;
- **tests:** `apt-get update` and `apt-get install` against the mirror, unprivileged through apt's `Dir` options, on the subset and the shrunk suite, plus `apt-file` and `appstreamcli` where installed; the shrunk suite's scale.

**Status (2026-12-16): done** (B1–B11, B13–B16, B18–B29; B12 closed it). An apt repository mirrors Debian, Ubuntu, a vendor's archive or a PPA, in full, as a subset of pins (with their sources and, on request, their build dependencies) or as the newest N versions of each package, under every name its archives are served by, `InRelease` checked on the fetch host and kept, every index kind clients ask for carried with its `by-hash` names. Real apt 3.0.4 updates, installs, upgrades and runs `build-dep` against `agm serve` and against nginx over the static tree, on HTTPS and on plain HTTP with the distributions' default sources; a full suite runs at its real package count, shrunk.
- **Not yet:** a full suite's disk is computed, never run (decision 28); the build dependencies are one level deep (§7.3); the setup page is built and passed the lab and live nginx (R80, §11.3); `apt-file` and `appstreamcli` are not installed on this machine, so their requests are emulated by giving apt their `IndexTargets` (B10); the apt client tests run with apt 3.0.4 and `sqv` 1.3.0, here and in CI's `debian:trixie` jobs (R65).
- **Check (2026-12-16):** DESIGN, the protocol, `docs/operator.md` and `docs/refs/apt.md` were read against the code. The operator guide had no apt configuration: it gained its section (§2.1), and `agm config show` now names `build_deps`; `docs/refs/apt.md` §4 was corrected (`Valid-Until-Min` is the cadence times the overlap plus transit; newest mode and `build_deps`). CI then ran the release-only tests (B9, B11, B29) by name, beside the fixtures, determinism and client tests with nginx. R81 (2026-12-19) moved those heavy tests and the pinned fixture fetch to the manual heavyweight workflow; normal CI retains the tiny artificial real-apt smoke and offline tests.

#### Before the first deployment

Whichever phase first brings content a site wants (2a or 2b). These were done for cargo after phase 2a (decision 29); the MVP is now cargo, apt, rustup and git (decision 32), so the guide and the dry run are done again once phase 5 is (D5):

- an operator guide: what to run on which machine, in what order, for the small and the larger deployment (proposal §2): [`docs/operator.md`](docs/operator.md) (D1);
- a licence: `MIT OR Apache-2.0` (§11.2, decision 31, D3);
- a dry run by the guide, from a real lockfile online to `cargo fetch` on the site (D4): done, below.

**Rehearsal (2026-12-14), before the guide.** One online directory and one site on this machine, the site in a user, mount and network namespace with nothing but loopback, a hosts file from `agm serve --print-dns` and the site CA in the system bundle. A real lockfile (anyhow, itoa, cfg-if, memchr) went through `sync`, `plan`, `export`, `sign` and `bootstrap`, then the site followed the bootstrap README (`sha256sum`, `sqv` 1.6, `init`, `trust add`, `import`), and the real `cargo fetch` and `cargo build` ran through `agm serve` and then through the static tree behind nginx, whose access log fed `agm wishlist --from-log`. A seed, the channel's first (full) release and a release carrying one new crate (99 KB) were imported in turn. It found four defects, fixed as R41–R44: the real db-dump did not parse, the planner looped on a real closure, a lockfile of 5 crates closed to 2,262 versions (decision 30), and a seeded site could not take its channel's first release.

**D4, first run by the guide (2026-12-14).** Three Debian 13 root filesystems (exported from the `debian:trixie-slim` image), each in its own user and mount namespace: the online host with the network, the site and a client with none, sharing only a LAN of their own (the site at 10.0.0.5) and the media, bound read-only on the site. Podman itself cannot start containers on this machine, which is a container with a masked `/proc`. The guide was followed as written: a real lockfile (anyhow, itoa, memchr), `keygen`, `sync`, `plan`, a seed on an ISO image with `bootstrap`, then on the site `sha256sum`, `install`, `init`, `trust add`, `import`, `status`, the `sqv` 1.6 check; the client took the names from `--print-dns` and the CA by the Debian line of the trust file, and the real `cargo fetch` and `cargo build` ran through `agm serve`, then through the static tree and nginx, whose log fed `agm wishlist --from-log`. Two channel releases followed on one medium, the first full (2.8 MB), the second carrying one new crate (76 KB); the seeded site took both (R44), the later one imported first and waiting for its base, and the client built with the new crates through both servers. `verify`, `gc` and `backup` passed on both sides. Nine steps were wrong or missing in the guide: the binary called static (it needs glibc 2.39), no way to install `agm` online, no `mkdir` for the key directory, the site's commands not saying they run from the medium's root — fixed in the guide — and five that need code: `import` and `sign` take one volume where the guide passes `agm-*` (R48), `agm init` prints no CA fingerprint for clients to check, and `trust-setup.sh` is not a script (R49), the bootstrap directory cannot go on the ISO (R50), and glibc 2.39 rules out RHEL 9 and Debian 12 (R51). The lab's own constraints, not the guide's: one UID in the namespace (nginx runs as root there; dpkg cannot chown), the disc's contents extracted rather than mounted.

**D4, second run (2026-12-14), by the corrected guide, from fresh root filesystems:** `agm` built from source and installed, `keygen` into a new key directory, a seed exported, signed by naming the medium, and burned with `agm iso --bootstrap`; on the site, from that one disc, `sha256sum`, `install`, `init` (which printed the CA fingerprint), `trust add`, `import /media/in`, `status` and the `sqv` check; the client saved the certificate from `trust-setup.txt`, whose fingerprint matched `init`'s, and built through `agm serve` (with `--wishlist`, which recorded a miss) and through nginx (its log fed `agm wishlist --from-log`). Two channel releases on two media, imported out of order, applied together; the client built with the new crates through both servers, and `verify`, `gc` and `backup` passed on both sides. Nothing in the guide needed a fix. Left to the lab: `cargo build` ran on the host, from the same source; the disc was extracted, not mounted; nginx ran as root and was started rather than reloaded. **The MVP is ready to deploy** with the static binary (R51), on any x86_64 Linux; CI has run and passed on GitHub (R35, 2026-12-30).

**Static binary (R51, 2026-12-18).** `cargo build --release --locked --bin agm --target x86_64-unknown-linux-musl` builds a static x86_64 Linux executable: `file` says `ELF 64-bit LSB executable, x86-64, version 1 (SYSV), statically linked`, `readelf -d` says `There is no dynamic section in this file`, and `ldd` says `not a dynamic executable`; it is 22,804,080 bytes (22 MB) on the release build of 2026-12-18 and runs `--version` and `--help`. Rust's musl target otherwise builds a static PIE with a `.dynamic` section (`.cargo/config.toml` passes `-C relocation-model=static`); `ring`'s C is compiled with `musl-gcc` (named in `.cargo/config.toml`, found by cc-rs too, overridable by `CC_x86_64_unknown_linux_musl`), and `agm bootstrap` with no `--binary` ships the running static binary as `bootstrap/agm-x86_64-linux`, checked by `a_release_build_is_static_and_bootstrap_ships_it` in `tests/e2e/landing.rs`. Non-PIE is the price for an ELF with no dynamic section: `agm` is a local CLI, and losing executable ASLR is acceptable for it. CI installs `musl-tools`, builds the static binary, checks it with `file` and `readelf -d`, and runs the workspace and e2e tests with `AGM_STATIC_BIN` and `AGM_REQUIRE_STATIC` set.

**D5, the whole MVP by the guide, two runs (2026-12-19).** The D4 lab again (three fresh `debian:trixie-slim` root filesystems in their own namespaces, the site and the client with no route out, one medium read-only on the site), with cargo from a lockfile, an apt subset of 251 packages, a ripgrep asset, stable Rust (`minimal`) and two git repos of GitHub and GitLab: 350 MB on the first medium, synced in 33 s with the crates.io dump, imported in 8 s.
- **First run, four faults:** `apt` refused every command once the page's `.sources` file sat beside Debian's own, over another `Signed-By` (the page now disables such files first, `docs/refs/apt.md` §7); the guide asked for `git` on the online host only, where the site needs it to import (it now says so, and that a site can install it from its own mirror); a fresh Debian has neither `curl` nor `ca-certificates` (the guide gets them over plain HTTP first); `agm sync` said nothing of a git repository it synced (it prints a line).
- **Second run, fresh systems, the corrected guide and the page's apt and rustup commands as published:** no fix needed. The client installed `gcc` and `git` with apt and Rust with rustup's own script, cloned from both forges, took the asset, and built a project with crates and a git dependency. A second release (14 MB: crates, one package, one git repo more) was imported and used, and `verify`, `gc` and `backup` passed.
- **R80, the same site behind nginx 1.26.3:** the page came alike over HTTPS, plain HTTP, the address and an unknown name; `apt update` and `install` worked from the generated `.sources` over HTTPS and `apt update` from Debian's own file over plain HTTP, as did `cargo build` and `rustup toolchain install`. A crate host is `404` on plain HTTP.
- **Left to the lab:** it has one user, so apt ran without its `_apt` sandbox, nginx as root, and the packages that set another owner (nginx's) were unpacked but not configured; the medium was a directory, not a disc; the second run's binary was built without LTO; the git dependency came from `agm serve`, as the static tree had no git before G7, done since and checked behind nginx (`docs/refs/git.md` §9).
**H13, PyPI and uv by the guide, two runs (2026-12-23).** The D5 lab (three fresh `debian:trixie-slim` root filesystems, glibc 2.41, in their own namespaces; the site and the client with no route out; the medium read-only on the site), with the static `agm` built by §2.1, an apt subset of `curl` and `ca-certificates` for the client's first steps, a `pypi` repository from a project's `uv.lock` (requests and its four dependencies, made with `uv lock` against pypi.org), target Python 3.13 on `manylinux_2_41_x86_64`, and a `uv` repository of the latest uv (0.14.0) with CPython 3.13 for x86_64 Linux: a 195 MB seed, synced in 18 s, imported in seconds.
- **First run, one fault:** the client put the CA in the system's store as the page says, and uv's installer (curl) worked, but `uv python install` failed with `invalid peer certificate: UnknownIssuer`: uv reads its own bundled list, and the system's store only with `UV_SYSTEM_CERTS=1` (`--system-certs`), in 0.13.9 and 0.14.0 alike. The earlier checks (H8, H9, H11) had set `SSL_CERT_FILE`, so they missed it. `trust-setup.txt`, the setup page and the guide (§2.1, §5) now say so.
- **Second run, fresh systems and the corrected guide:** no fix needed. The client installed `curl` and `ca-certificates` with apt, trusted the CA, installed uv 0.14.0 with the installer from `astral.sh`, CPython 3.13.18 with `uv python install 3.13`, `requests` 2.34.2 with `uv pip install`, and the user's project with `uv sync --frozen`; `uv pip install flask`, not mirrored, failed.
- **Left to the lab:** one user, so apt ran without its `_apt` sandbox; the medium was a directory; pip and Poetry were not run here (H11 ran them against a site); `podman pull` needs subordinate ids this machine lacks, so the image's one layer was fetched from the registry by hand and checked against its digest.

**Setup page (R52, 2026-12-18).** `agm serve` answers `/.agm/` on every served name over HTTPS and plain HTTP, and `/` on any name the site does not serve, from files generated deterministically from the live snapshot trees, their roots and the site CA (`agm_serve::setup`): `index.html`, `ca.pem`, `trust-setup.txt`, and per apt repository `<id>.sources` (deb822: `URIs`, `Suites`, carried `Components` and `Architectures`, `Signed-By: /etc/apt/keyrings/agm-<id>.keyring`, `Valid-Until-Min: 2678400` on suites whose live `Release` carries `Valid-Until`), `<id>.keyring` (from `<archive>/.agm-keyring`) and `<id>.apt.conf` (`Acquire::Languages`) when translations are narrowed; cargo lists its host names and the CA and needs no configuration file. `agm static` writes the same files under each host's `.agm/` and in the generation's `.agm/setup/`; `web-config --nginx` serves them per host and its plain-HTTP default server serves `/` and `/.agm/` on other names (unknown TLS names stay refused at the handshake, where `agm serve` issues a leaf and answers the setup page). Verified locally: unit tests of generation, escaping, ordering and determinism; e2e tests over real `agm serve` HTTP/HTTPS for cargo and apt sites, the static tree and `file_server`, and a local cargo client that fetched the CA and page over plain HTTP, checked the fingerprint against `agm init` and ran `cargo build` with the CA from the page. The lab, a real apt client and live nginx followed with D5 and R80, above.

**Setup page, phase 3 (F5, 2026-12-19).** rustup and `github-release` need no client configuration, so the page says what the site has. For rustup: the commands with a profile the site carries, the installers, and per toolchain its names, profiles and targets, read from the live channel manifests, each distinct one parsed once when the site is opened. For release assets: `<id>.assets.txt`, every asset URL, as GitHub's own pages are out of reach. Real rustup runs the page's command against an imported site (F6); the installer is run by hand from a real release (F7).

**PyPI by popularity (H10, 2026-12-22).** On the pages and metadata H5 recorded and the real list of 2026-12-01 cut to their 13 projects (`crates/agm-src-pypi/tests/fixtures/h10-popular-2026-12-22/`), with the `latest` policy and H5's three targets: unbudgeted, the 13 roots select 13 versions and 24,683,018 bytes of files, what the closure of every root together selects. With half that budget, 9 roots are taken (11,518,600 bytes) and `urllib3`, `requests`, `brotli` and `backports-zstd` are cut, though `urllib3` and `requests` rank 6th and 8th: `urllib3`'s extras bring `brotli` and `backports-zstd`, whose wheels for three targets are most of the bytes, and `requests` needs `urllib3`. What is taken is closed: every dependency of a selected version, on each target it installs on, is met by a selected version that installs there, checked apart from the closure's code (`tests/popular.rs`). End to end, a list that ranks `markupsafe` first and a budget of 60,000 bytes take `six` alone (`tests/e2e/pypi.rs`). The extras policy weighs much in a budget: `default = "all"` brings what a project's extras need into its cost.

**Sdists (H15, 2026-12-22).** Of the 3,000 most downloaded projects, 58 publish only an sdist for their newest version; of the 54 under 2 MB, 3 state their dependencies in `PKG-INFO` 2.2 or later or in `[project]`, 2 in `setup.cfg`, and about 30 only through `setup.py`'s `install_requires`, which H19 reads; their `PKG-INFO` is metadata 1.0 to 2.1, which says nothing. On five of them, recorded (`crates/agm-src-pypi/tests/fixtures/h15-sdists-2026-12-22/`), the closure for CPython 3.13 on this machine is exactly what uv 0.13.9 installed and built with, by its log, with no note (`tests/sdists.rs`); it found that a `python_full_version` comparison held for any target, now fixed (§7.3). The H1 sample read again, the newest sdist of each of the 300 most downloaded projects under 3 MB (261): `agm` reads each as a reader written apart in Python with `tomllib` and `configparser` does, 228 with static dependencies, 438 build requirements; 33 leave their dependencies to `setup.py`, 4 name `setup_requires` there, 7 have an in-tree backend and 4 a backend outside the table (`python_sbom_backend` 3, `flit_scm` 1). End to end, a project with only an sdist brings its `[project]` dependency and its build requirement, and the next sync reads the sdist from the store (`tests/e2e/pypi.rs`).

**`setup.py` read (H19, 2026-12-23).** On eight sdist-only projects whose `setup.py` alone states what they need, recorded (`crates/agm-src-pypi/tests/fixtures/h19-setup-py-2026-12-23/`), the closure is what uv 0.13.9 installed and built with, with no note, and for `dkimpy` also `py3dns`, the other branch of its `try: import DNS` (decision 62). On the H1 sample (261), Python's `ast` finds `setup_requires` in 3 `setup.py` and `install_requires` in 17 by literals, names and dicts; `agm` finds every one. It now reads the dependencies of 30 of the 33 the H15 reading left unknown, and 447 build requirements (438). 11 notes remain: `ruamel.yaml`'s class (2), `pypdfium2`'s `**` of a call, `hatchling.ouroboros`'s `ast.literal_eval`, `pyyaml`'s backend with no hook, 2 projects whose dependencies are dynamic in flit and Poetry, and 4 backends outside the table. On the 53 sdist-only projects under 2 MB of the 3,000 most downloaded, 51 read with no note; 2 NVIDIA `wheel_stub` backends are notes. Of 26 hard cases gathered for the study, all read as their source says, and 3 are notes: `lief`'s path outside the sdist, `psycopg-c`'s `tomllib.load`, `pyyaml`. A use reads the bindings that reach it, since a name bound three times (`jsonpatch`'s `with open(...) as f`) otherwise gave one file's lines as another's. Ruff's parser has no recursion bound without `stacker`, whose `psm` builds C: the guard and the large stack of §7.3 stand in for it, and 5,000 nested parentheses, 5,000 minus signs, 300 nested f-strings and 3,000 operators on one line are refused before parsing. End to end, a `setup.py` reading `requirements.txt` and a module beside it brings their requirements in a second pass over the stored sdist (`tests/e2e/pypi.rs`).

**Setup page, phase 4 (H9, 2026-12-22).** `pypi` and `uv` need no client configuration either, only the CA, whose variable for each tool the page names. For `pypi`: `python -m pip install` and `uv pip install` with the first project, and `<id>.projects.txt`, every project of the snapshot's JSON API pages with its versions in PEP 440 order. For `uv`: the installer's command for the release whose installer is at `astral.sh/uv/install.sh` (told by the leaf's hash, so a hole does not matter), its PowerShell installer, `uv python install 3.N` for the newest Python that is not free-threaded, each uv version with the triples of its archives, and each Python with its triples, read from the build names. Like the asset list, both are read from the tree, holes included. Tests: real pip installs the page's project with only `PIP_CERT` (`tests/e2e/pypi_clients.rs`); on the real files, the page's installer command installs uv 0.13.9 from the site and that uv installs CPython 3.12.16 with the page's command (`tests/e2e/uv.rs`, ignored, `AGM_UV_FIXTURES`).

#### Phase 2c: planner

- deterministic planner (§6): popularity from the crates.io db-dump, version policies, budget, sticky selection, `plan --dry-run` and `--explain`;
- `cargo` `mode = "full"`: every version upstream lists, yanked ones included (lockfiles may name them), the served index filtered as in phase 2a; 910 GB on 2026-12-14 and about 11 GB a week (decision 36). A full mirror is never run on a test machine (decision 28): its scale test uses the real index and db-dump with minimal `.crate` files, as B9 does for apt;
- the revision of the closure rule for pins and roots (§7.3), which decides what a popularity selection costs: kept, optional dependencies left out when they fail (E3, decision 42);
- version policies by compatibility line, with `max` (§6.1). *Finding (2026-12-14):* `agm-plan`'s `latest-per-major` groups by the semver major (`Ecosystem::major`), so every 0.x version of a crate is one group and a 0.x crate keeps one version; `CoverRecent` and `LatestPerMajor` have no bound. Both are fixed (E2): `Ecosystem::line` gives Cargo's compatibility line (`1.x`, `0.<minor>`, `0.0.<patch>`), and both policies take an optional `max` (at least one version is always kept). The top-N table below is measured again with `latest-per-major`, `max = 2` and `3` (E3).

*Measured (2026-12-14), the top crates by 90-day downloads from that day's db-dump, each root's newest version, closed by `agm-plan` (`Registry::resolve`, `plan`) with normal and build dependencies, every target, dev dependencies left out:*

| Roots | Roots alone | Optional followed (today's rule) | Required only (no optional) |
|---|---|---|---|
| top 1,000 | 0.13 GB | 2,865 versions of 1,930 crates, 0.45 GB | 1,135 versions of 1,030 crates, 0.15 GB |
| top 5,000 | 0.85 GB | 11,261 versions of 6,773 crates, 2.08 GB | 6,386 versions of 5,227 crates, 1.10 GB |
| top 20,000 | 4.35 GB | 37,237 versions of 22,336 crates, 7.97 GB | 27,282 versions of 20,395 crates, 5.79 GB |

*With optional dependencies the figures are the closure with unresolvable dependencies skipped (before E3 changed the rule below). `plan` at the time did not skip them: a root whose closure holds one dependency with no matching version is cut whole (`closure_set` returns `None`), and 24 such dependencies (all versions yanked, as `core2` or `syn ^0.10`; only pre-releases, as `ort`) cut 3,316 of the top 5,000 roots, leaving 1,875 versions and 0.23 GB. An unresolvable **optional** dependency must not cut its root: the closure rule's revision has to settle that, with the size of each rule above. Popularity at these sizes is cheap; a full mirror is 910 GB (decision 36).*

*Measured again (2026-12-17, E3), the dump and the index of that day (index commit `3536881` of 2026-12-17T09:50Z, a shallow clone, `docs/refs/cargo.md` §9), roots ranked by 90-day downloads, `agm-plan`'s own `plan` with no budget, optional dependencies left out when they fail (E3); sizes are the `.crate` files'. Required dependencies only:*

| Roots | Policy | Roots alone | Selected | Roots cut |
|---|---|---|---|---|
| top 1,000 | `latest` | 0.13 GB | 1,136 versions of 1,030 crates, 0.15 GB | 0 |
| top 1,000 | `latest-per-major`, `max = 2` | 0.26 GB | 2,215 versions of 1,116 crates, 0.31 GB | 2 |
| top 1,000 | `latest-per-major`, `max = 3` | 0.36 GB | 3,058 versions of 1,181 crates, 0.43 GB | 8 |
| top 5,000 | `latest` | 0.85 GB | 6,367 versions of 5,227 crates, 1.10 GB | 33 |
| top 5,000 | `latest-per-major`, `max = 2` | 1.58 GB | 11,132 versions of 5,321 crates, 1.96 GB | 44 |
| top 5,000 | `latest-per-major`, `max = 3` | 2.19 GB | 15,069 versions of 5,434 crates, 2.63 GB | 65 |
| top 20,000 | `latest` | 4.33 GB | 26,192 versions of 19,967 crates, 5.61 GB | 523 |
| top 20,000 | `latest-per-major`, `max = 2` | 7.67 GB | 43,509 versions of 20,113 crates, 9.29 GB | 580 |
| top 20,000 | `latest-per-major`, `max = 3` | 10.48 GB | 57,608 versions of 20,212 crates, 12.28 GB | 639 |

*With optional dependencies followed (E10, the numbered graph of §6.2; the same machine, the same inputs; `% downloads` is the share of all 90-day downloads of the dump that went to the selected versions):*

| Roots | Policy | Roots alone | Selected | Roots cut | Optional left out | % downloads |
|---|---|---|---|---|---|---|
| top 1,000 | `latest` | 0.13 GB | 2,853 versions of 1,924 crates, 0.45 GB | 0 | 2 | 45.5 |
| top 1,000 | `latest-per-major`, `max = 2` | 0.26 GB | 3,894 versions of 2,083 crates, 0.58 GB | 2 | 4 | 48.9 |
| top 1,000 | `latest-per-major`, `max = 3` | 0.36 GB | 4,623 versions of 2,133 crates, 0.69 GB | 8 | 7 | 49.9 |
| top 1,000 | `cover-recent` 80 %, `max = 4` | 0.44 GB | 4,639 versions of 1,939 crates, 0.77 GB | 0 | 2 | 68.8 |
| top 1,000 | `cover-recent` 90 %, `max = 8` | 0.82 GB | 6,549 versions of 1,965 crates, 1.15 GB | 0 | 2 | 75.8 |
| top 5,000 | `latest` | 0.85 GB | 11,367 versions of 6,920 crates, 2.05 GB | 33 | 9 | 57.1 |
| top 5,000 | `latest-per-major`, `max = 2` | 1.58 GB | 16,138 versions of 7,131 crates, 3.01 GB | 44 | 16 | 59.2 |
| top 5,000 | `latest-per-major`, `max = 3` | 2.19 GB | 20,402 versions of 7,269 crates, 3.68 GB | 65 | 29 | 60.2 |
| top 5,000 | `cover-recent` 80 %, `max = 4` | 2.75 GB | 20,437 versions of 6,967 crates, 4.07 GB | 41 | 15 | 81.6 |
| top 5,000 | `cover-recent` 90 %, `max = 8` | 4.77 GB | 30,106 versions of 7,032 crates, 6.20 GB | 48 | 21 | 88.9 |
| top 20,000 | `latest` | 4.33 GB | 35,471 versions of 21,816 crates, 7.69 GB | 523 | 427 | 64.9 |
| top 20,000 | `latest-per-major`, `max = 2` | 7.67 GB | 53,402 versions of 22,056 crates, 11.47 GB | 580 | 809 | 67.2 |
| top 20,000 | `latest-per-major`, `max = 3` | 10.48 GB | 67,643 versions of 22,230 crates, 14.48 GB | 639 | 880 | 67.9 |
| top 20,000 | `cover-recent` 80 %, `max = 4` | 12.75 GB | 70,414 versions of 21,890 crates, 16.54 GB | 564 | 838 | 85.7 |
| top 20,000 | `cover-recent` 90 %, `max = 8` | 21.47 GB | 104,838 versions of 21,992 crates, 25.58 GB | 615 | 1,357 | 91.8 |

*Every row also measured before E10 gives the same figures. Reading the index files and planning, a row takes 4 s at the top 1,000, 21–28 s at the top 5,000 and 83–119 s at the top 20,000; the whole test peaks at 3.7 GB (VmHWM), the parsed popularity list and the loaded index files included. Downloads go largely to older patch releases that lockfiles hold, so policies that keep only the newest version of each line stop near two thirds of the downloads however many roots they take, and `cover-recent` reaches more of them for less: the top 5,000 at 80 % cover more than the top 20,000 with any `latest` policy, in about a third of the space. The roots cut are cut by a required dependency with no usable version (only pre-releases, or all yanked); optional dependencies cut nothing since E3.*

*A full mirror at scale, without its data (E8, 2026-12-17): `cargo_full_pipeline` in `tests/e2e/scale.rs`,* release build, one run each, 4 cores, 7 GB of memory. As B11 did for apt (decision 28), but on a sample, since the whole would not fit this machine's disk three times over: one crate in N of the popularity list of the 2026-12-17 dump, each with its real index file from the index at commit `3536881` (the same day), every `cksum` rewritten to a minimal `.crate` (a gzipped tar of one `Cargo.toml`, about 150 bytes), and a dump of the sampled crates; `mode = "full"`, through an in-memory upstream, so the times are agm's own:

  | Sample | Crates, versions | Sync | Plan | Export | Import | Online, volume, site |
  |---|---|---|---|---|---|---|
  | 1 in 40 | 10,329, 102,058 | 39 s | 20 s | 16 s | 33 s | 294, 93, 275 MiB |
  | 1 in 20 | 20,658, 204,259 | 81 s | 46 s | 40 s | 76 s | 636, 185, 553 MiB |
  | 1 in 10 | 41,316, 408,356 | 180 s | 101 s | 98 s | 217 s | 1,122, 370, 1,112 MiB |

  Each doubling of the sample multiplies the times by 2.1 to 2.3, a little more than linear, so the whole registry (413,000 crates, 4.08 million versions) would take about 40 minutes to sync, 20 to plan, 20 to export and 50 to import, without the `.crate` bytes, whose transfer and writing then dominate (910 GB). The index part of the whole: about 7 GB of index files, a snapshot tree of about 4.7 million nodes and 0.5 GB; an online side of about 11 GB and a site of about 11 GB besides the `.crate` files. The space check refused each sample before any `.crate` was asked: 25.2, 50.9 and 93.1 GB of real sizes, so about 0.9 TB for the whole (decision 36's 910 GB). Versions published after the dump have no size there (451 in the 1-in-10 sample) and count as files of unknown size; a version whose text is longer than a `.crate` URL carries (64 bytes) is left out (2 in the 1-in-10 sample). The 1-in-40 and 1-in-10 rows are from before the fix below.

  *Findings.* The first run stopped at a version of 83 characters: the full view turned a version no `.crate` URL can carry into a configuration error, ending the sync; it now leaves it out with a note, as the popularity list does (tested in E7's end-to-end test). Memory grew with the registry: the full view kept every index file it read, parsed with its dependencies, for the whole sync, about 1.7 GB in the 1-in-10 sample and so 17 GB for the whole; it now keeps none, and a subset view of the same upstream reads the few it needs from the store again. At 1 in 20, the sync's peak above what the test itself holds (0.86 GB) fell from 1.3 GB to 0.6 GB, and the refused sync's from 0.86 GB to 0.16 GB. What remains still grows with the versions, about 10 GB for the whole by the same rule: the measured peaks are of one process that holds the fixture and what earlier steps left, so a step's own cost is not separated. Bounding it, and measuring each step in a process of its own, is E11.

  *Each step in a process of its own (E11, 2026-12-17).* The index clone is now at commit `b95783a` (the same day; the sample has 2 versions more per 1,000), and `cargo_full_pipeline` runs each step as a child process of the test binary (`cargo_full_step`): the two syncs build the sample first and give their peak above it, and the other steps hold no fixture, so every peak below is the step's own. Memory probes at each stage of the 1-in-20 sync found, above the sync's start: the selection document built as a JSON tree before its text, 163 MiB; the fetch results and job list of the data phase, all of the view's `.crate` files in one batch, 136 and 41 MiB; the list of `.crate` files to fetch, 79 MiB (each with its URL and its `cksum` as hex text); and the fetch index, which kept each URL twice. Now the selection document and the fetch index are written as they go (`fsio::write_atomic_with`), in the same bytes (a test checks the selection against the CJSON of its tree); the data phase asks 4,096 `.crate` files at a time; a wanted file keeps its `cksum` as a hash and makes its URL when asked; the fetch index keeps each URL once.

  | Sample | Sample itself | Sync refused | Sync | Plan | Export | Import |
  |---|---|---|---|---|---|---|
  | 1 in 20 (before, one process) | 0.86 GB | +0.16 GB | +0.6 GB | | | |
  | 1 in 20 | 832 MiB | +74 MiB, 21 s | +116 MiB, 79 s | 462 MiB, 45 s | 734 MiB, 37 s | 1,290 MiB, 88 s |
  | 1 in 10 | 1,279 MiB | +139 MiB, 50 s | +159 MiB, 172 s | 813 MiB, 96 s | 1,352 MiB, 86 s | 2,342 MiB, 184 s |

  The sync's own peak grows by about 210 MiB per million versions above about 75 MiB (the database's page cache among them), so about 0.9 GB for the registry's 4.1 million: what stays is the list of files to fetch, the URLs asked in the run and the fetch index, each a few hundred bytes per version. The times are E8's. The steps after the sync are now the larger ones, and grow with the versions as fast: by the same rule about 8 GB to plan, 13 GB to export and 22 GB to import the whole registry, more than this machine has; and a second sync reads the fetch index whole, about 1 GB of text for the registry. Bounding them is E12.

  *Plan and export bounded (E12, in part, 2026-12-18).* Probes in each step, in a process of its own, on the 1-in-10 sample: the plan read the selection document as a JSON tree (about 540 MiB), built the file list of both plans of decision 40 even when they named the same versions, as a full view's always do, and wrote the ages document through a tree (160 MiB); the export held the bytes of every structural blob of the volume from the walk that found them to the archive that wrote them, the index files among them (about 1 GB). Now the selection and ages documents are read an entry at a time (an `ItemSink`) and the ages written as they go; the plan builds one file list when both plans name the same versions; a structural blob is kept as its hash, path and size, and its bytes are read from the store, checked against its hash, when its archive is written. One run each, release build:

  | Step, 1 in 10 | Before | After |
  |---|---|---|
  | Plan | 813 MiB, 96 s | 602 MiB, 86 s |
  | Export | 1,352 MiB, 86 s | 655 MiB, 98 s |
  | Import | 2,342 MiB, 184 s | 2,341 MiB, 188 s |

  The export reads the index files twice now, which costs about 10 s at this size. The import's peak is the site's overlay, built in `ImportStore::apply` after the commit: 1.65 GB of the 2.3 GB, where the commit of the 409,032 blobs adds 3 MiB. Bounding it, and measuring a second sync, is E13. The hand-written streaming of the documents is replaced by serde types in R71 (decision 43).

  *The selection and ages documents on serde (R71, 2026-12-18).* Written through `cjson::to_writer` and read from a buffered file with `cjson::from_reader`, in their declared order (§3.5), the cargo versions converted as they are read. One run on the 1-in-10 sample, the same steps as E12: sync 159 MiB above the sample, as before; plan 602 MiB, 81 s; export 654 MiB, 87 s; import 2,341 MiB, 194 s. No peak moved: the documents' trees were already gone (E11, E12), and what the plan holds is the fetch index, read whole (86 MB of text), and the file list. R72 takes the fetch index into the store.

  *The fetch index in the store, and a second sync (R72, 2026-12-18).* `cargo_full_pipeline` now syncs the sample a second time before the plan, and checks that the fetch index comes out the same: the stand-ins send no validators, so the 41,175 index files are fetched again, with the same bytes, and no `.crate` file is. One run on the 1-in-10 sample: the sync 154 MiB above the sample (159 before); the second sync 57 s, 196 MiB above it; plan 620 MiB, 81 s (602 before); export 654 MiB; import 2,342 MiB. The plan no longer reads the index whole, but now asks it once per `.crate` file, 409,030 reads of the store, and its peak rose by 18 MiB; what holds it was not measured. The fetch table makes the online directory 143 MiB larger than the 86 MB file did (1,378 MiB against 1,235 MiB), keys and tree pages included. The sync's peak is the index files it parses, which E13 looks at with the import.

  *A transition record's files as rows (R73, 2026-12-18).* A record's row is now its head; each file is a row of `transition_files`, keyed by the record and the file's index (store format 4, with a migration that split each record once until R84). The export writes a record a file at a time instead of as one CJSON value of its whole list, GC trims a history from the heads alone, and `Store::transition_file` reads one file by `tid` and index, for the repair lines of phase 6. One run on the 1-in-10 sample: export 509 MiB, 86 s (654 MiB before); the other steps as in R72 (plan 620 MiB, import 2,342 MiB); the online directory 1,228 MiB (1,378 MiB). The `tid` is still hashed over the transition's text in memory; it is hashed as a stream once the transition is a serde type (R74). The `tid`s of the golden tests did not change: the storage is not part of what they hash.

  *`volume.json` streamed (R74, 2026-12-18).* `volume/1` is a serde type written in the order protocol §5.3 declares, `transitions` last and each one's `files` last; the exporter writes it through a buffer, the `tid` hashes a transition as it is written, and the bundle id's `[repository, bases, result]` keys are written the same way. The `tid`s and bundle ids change with the order (golden: `R2DQNWH8`, `8ZEWJ5B2`, `20261208T1947Z-813e1c34`, checked by an independent computation); a volume exported before R74 keeps the `tid`s its history recorded, and a site that imported one names its files with the new ones, so their repair lines do not match. No deployment holds such a volume. The import copies `volume.json` into the site's staging once, under `--max-manifest`, and reads only the copy: the typed digest, the trust statements, the signatures (rPGP's streaming `Signature::verify`, one pass per signature checked) and the parse each read it as a stream, and staging it is a rename. A test swaps the medium's file after the copy and the import is unchanged. One run on the 1-in-10 sample: import 2,278 MiB (2,342 MiB before, the manifest's text); export 520 MiB (509); the other steps as in R73. What the import still holds is the parsed volume, every file of it, and what E13 finds. `agm sign` still reads the manifest whole, on the sign host, over bytes it built.

  *The other formats on serde (R75, 2026-12-18).* Roots, histories, `report/1`, `state/1`, `static-tree/1`, `releases/1`, `retired/1`, `cargo-names/1`, `trust-statements/1` and the trust documents of protocol §9.2–9.3 are serde types, written in their declared order through `cjson`'s formatter and read strictly by `cjson::from_reader`; `releases/1` and `retired/1`, which were pretty-printed JSON, are now CJSON. A root's id changes with its order (golden `2f3121c4…`, its view `348105be…`, `3c00256b…` once views are `snapshot/1` too), and so does a trust statement's signed body (`agm`, `epoch`, `action`, then the field its action changes): a statement signed before R75 no longer verifies. No deployment holds either. A volume's `trust` list holds typed statements (`agm_core::trust`), not JSON trees. `cjson` no longer writes a `serde_json::Value`; reading into one is left to the upstream parsers and the `fetch-index/1` migration, which R76 moves.

  *Upstream JSON as typed serde (R76, 2026-12-18).* The cargo index lines, the dump's `metadata.json`, PyPI's PEP 691 and JSON API pages and GitHub's release JSON (for `github-release` and `uv`) are read with `serde_json` straight into each source's own types: the fields `agm` uses are checked, a missing, repeated or mistyped one refused, and every other field skipped whatever it holds, floats and integers above 2^53 included, as each `docs/refs/` page records. A cargo index line is no longer a tree. The `fetch-index/1` migration (R72) streams its entries through a serde seed. `cjson` keeps only the formatter and the typed readers: the hand-written parser, `from_cjson`, `from_cjson_with` and `ItemSink` are gone, and no document is read into a `serde_json::Value`. Decision 43's work is done; what the import still holds is E13's.

  *The import's overlay streamed and compacted (E13, 2026-12-18).* The import's peak was the site's overlay, built in `ImportStore::apply` after the transition commit: the walk read every raw index file into memory, `filter_index` parsed every line into owned labels and dependencies with parsed requirements, and all filtered files were built while the raw bytes and parsed lines were still held. At 1 in 10 the raw index files alone are 778 MiB (E12 found the overlay 1.65 GB of the import's 2.3 GB on the 2026-12-17 dump). Now the walk keeps only each index file's path and hash (`store.contains`, no bytes read); `IndexFilter` (`agm_src_cargo::filter`) parses one file at a time into compact lines: lowercased crate names and requirements interned as `u32` ids, dependencies as pairs of ids in one flat list, and no labels on the filter path; the closure is settled with the same fixed point; a second pass re-reads each file from the store, assembles its kept lines, inserts the derived blob and collects its `SnapshotFile`, then `build_tree`. `filter_index` runs on the same engine and `closure_problems` keeps its exact messages; tests compare the streaming filter with `filter_index` on holes, cut dependencies and the real fixtures, and compare the overlay tree with the one `filter_index` makes. The output is unchanged: the plan root is `6a3926dc…`, the tree 471,727 nodes and 51 MiB, the site 1,198 MiB, and the fetch index identical across the second sync. One run each, release build, on the 2026-12-18 dump (window 2026-09-20 to 2026-12-18; the 1-in-10 sample has 41,450 crates, 412,946 versions, 13,070 yanked, 76 without a `.crate` URL, 41,293 index files (41,294 index requests with `config.json`), index 778 MiB; 157 crates have no index file):

  | Step, 1 in 10 | Before | After |
  |---|---|---|
  | Sync refused (1 GiB free) | +178 MiB, 32 s | +178 MiB, 36 s |
  | Sync | +177 MiB, 172 s | +177 MiB, 170 s |
  | Second sync | +218 MiB, 35 s | +218 MiB, 43 s |
  | Plan | 625 MiB, 81 s | 625 MiB, 80 s |
  | Export | 536 MiB, 88 s | 536 MiB, 89 s |
  | Import | 2,415 MiB, 211 s | 803 MiB, 173 s |

  The import's peak fell from 2,415 MiB to 803 MiB, under 1 GiB: the overlay now holds only compact line metadata, the present set and one file's bytes (raw and kept) at a time, not the raw index bytes or all filtered bytes. What remains of the 803 MiB is the parsed volume, its file list and the store's page cache, unchanged by this task. The second sync is 218 MiB above the sample on this dump (41,294 index requests with `config.json`) against 196 MiB on the 2026-12-17 dump in R72 (41,175 index requests); E13 did not touch it. The import still grows with the registry: 803 MiB at 1 in 10 extrapolates to about 8 GB for 4.1 million versions, most of it the parsed volume and file list rather than the overlay, where E12 extrapolated 22 GB. The import reads each index file twice now (to parse, then to write the kept lines) and was still faster (173 s against 211 s).

**Status (2026-12-18): the cargo part is done** (E1–E13, R70–R76; E9 closed it). A `cargo` repository selects by popularity from the crates.io db-dump (`cargo-popularity/1`, E1), with version policies by compatibility line (`latest`, `latest-per-major` with `max`, `latest-n`, `cover-recent` with `max`), optional dependencies followed and left out when they fail (E3, decision 42), a budget, `stick` counted in new snapshots and the ages of each plan; `agm plan --dry-run` and `--explain` plan again from what the sync read, and `mode = "full"` mirrors every version of every crate the dump lists, yanked ones included, less `drop` (E5–E7). A full mirror's sync, plan, export and import are bounded (E8–E13): on the 2026-12-18 dump at 1 in 10, the sync peaks 177 MiB above the sample, the second sync 218 MiB above it, plan 625 MiB, export 536 MiB and import 803 MiB, most of what remains in the import being the parsed volume and file list, about 8 GB extrapolated for the whole registry. The L3 check passed on 2026-12-18 (`scripts/refcheck-cargo.sh`: cargo 1.100.1 fetched 7 crates for a serde lockfile from a site served by `agm serve`; line in `docs/refs/cargo.md` §9). The formats and streaming documents were reworked in R70–R76.
- **Phase 2c is done** (2026-12-24): its PyPI part came with phase 4 (H10, H16, §6, the PyPI status below). apt's popcon roots (§7.3, §10) are phase 7's, which lists them. The full registry's import extrapolates to about 8 GB and was not run (decision 28); the second sync's 218 MiB above the sample is the index files it parses. R79 is apt-reference work, not the cargo part of phase 2c.

#### Phase 3: toolchains

**Status (2026-12-19): phase 3 is done without `uv`** (F1–F8, R82; F8 closed it). `github-release` and `rustup` repositories sync, plan, export, import and serve at their original URLs; `agm holes --affected` names the toolchains and installers a removed file breaks (F4), the setup page lists what a site has of both (F5), and real rustup and curl use an imported site in the tests (F6). F8 read §8.2, §9.2, §9.4, the two reference pages and the operator guide against the code; what it corrected is which kinds index what did arrive before a local error stops the sync (§9.2).

- **Live checks (F7), by hand, 2026-12-19:** `scripts/refcheck-rustup.sh` installed rustup 1.29.4 and Rust 1.100.1 from a site with the real `sh.rustup.rs` script and compiled for two targets: 172.6 MB synced, 174.9 MB to the client, within 200 and 180 MiB. `scripts/refcheck-github-release.sh` used 1 API call, within 3. The lines are in §9 of each reference page.
- **CI** stays offline (R81): these budgets are the scripts' own, and the ceilings R81 proposes for CI are still proposals.
- **Not yet:** `uv`, its Python builds and check C3 come after the MVP, with PyPI. `/archive/` tarballs are an open proposal (§8.2), and a site's `rust-toolchain.toml` reaches a rustup repository through feedback mode, as a toolchain widened for one run (decision 67). A Windows host's files are mirrored and checked, but no Windows client has used them.
- **Next (decision 32):** phase 5 (git, G1–G11), D5 and phase 4 (PyPI and `uv`, H1–H20) and phase 6 (feedback mode, I1–I17) are done; phase 7 (hardening) is next.

**F3 status (2026-12-19): implemented and verified.** The one-repository rustup configuration, strict typed manifest/config/selection parsing and bounds, explicit/dated/tracking/latest-N alias resolution, alias-aware version checks, sidecar-first verification and per-alias coherence, profile/target/component and compression selection (including gzip fallback and zst refusal), current plus archive installers with real Linux/Windows sidecar forms, authoritative online-only selection commit/planning/GC/verify, distinct-root overlap and adapter-level local-versus-view error propagation are implemented. Independent review corrections cover sidecar ordering, strict served paths, local error propagation, preserving intact blobs on size-only metadata mismatches, and the export walk's leading slash before `sh.rustup.rs/`. R82, done after it, types the local errors of the shared fetch path; L3 passed (F7).

Current evidence, rerun on 2026-12-19: **40 `agm-src-rustup` tests passed** with `testing` (26 unit + 7 real-fixture + 7 artificial-fixture); **128 `agm-online` unit tests passed with 1 ignored, plus 2 integration tests passed**; **176 `agm-core` tests passed**; and **34 e2e tests passed with 7 ignored**, including both rustup pipeline/determinism tests and the tiny real-rustup client smoke. The full workspace gate then passed: build, all workspace tests, clippy with `-D warnings`, `cargo fmt --all --check`, `cargo deny check`, and `git diff --check`. Independent final review also passed host-failure aggregation and payload ordering. F3's Done criteria are met. The real L1 directory measures 1,283,623 bytes including its README; artificial `client_fixture` is 6,084/3,913 total/studied bytes and `pipeline_fixture` 24,689/4,752 after Windows bare-sidecar modeling. Stand-ins remain distinct from real upstream/installer evidence.

**F2 status (2026-12-19): implemented.** `github-release` now has strict configuration, decision-45 selectors, decision-46 failure atomicity, typed release/asset parsing, bounded API reads, ETag/Link metadata caching, the shared decision-44 budget, decision-47's API-only token, verified redirect downloads, per-repository root overlap and direct offline serving. Recorded ripgrep fixtures and mock/loopback tests cover sync, plan, export, import and serve; no automated test uses live GitHub. The fixture-free required-interop/static workspace run passed (31 e2e/7 ignored), as did workspace clippy, fmt and diff checks. A final review correction separated remote limit headers by auth-class transition and added two-direction offline regressions plus a budget CJSON golden test. Independent review then required and received fixes for API redirect refusal before auth/rate recording, published hash/size checks on asset 304, selection/index atomicity, pre-I/O canonical URL validation, mandatory GitHub views, `.agm-`-free owner/repository segments, bounded state reads, the fixture link and normalized duplicate-key refusal. The targeted suites and the full fixture-free required-interop/static workspace now pass (32 e2e/7 ignored), including a real loopback HttpFetcher proof that API redirect targets are never requested while asset redirects still work, with clippy, fmt and diff checks clean. F3 is implemented and verified.

**F1 study (2026-12-18):** [`docs/refs/github-release.md`](docs/refs/github-release.md) and [`docs/refs/rustup.md`](docs/refs/rustup.md) are complete against the template, with live measurements (GitHub core REST 60/h unauthenticated and its redirect/storage headers; rustup 1.29.4 manifests, `manifests.txt`, sizes, Windows `.exe` installer paths, self-update and `rustup-init` paths), the existing parsers' gaps and the refined F2–F8. The study changed no code (only the existing parser/plan skeletons existed at that time).

**Check C3, run in H1 (2026-12-21):** does uv embed its Python download metadata in the binary, or fetch it at run time? **Embedded.** uv 0.13.9 compiles in `crates/uv-python-managed/download-metadata.json` of its tag (6,816 builds, URL and SHA-256 each), and `uv python install` made no request but the build's, logged with `RUST_LOG=uv_client=debug`. What C3 did not foresee: the build comes from `releases.astral.sh`, falling back to `github.com` with a warning (`docs/refs/uv.md` §3); §9.3 is updated, and a site serves both names (decision 61).

- `github-release`, then `rustup` (manifests checked against their `.sha256` over HTTPS on the fetch host, `.asc` carried unchecked (decision 37), profiles, `holes --affected` for payload holes); then `uv` with Python builds in its later phase;
- **tests (layered strategy implemented in R81):** normal CI is offline/loopback only with committed small pinned real metadata/excerpts plus artificial payloads (no live upstream/API requests, no `AGM_*_FIXTURES`). R81 proved tiny artificial valid installable rustup components with real rustup 1.29.4: toolchain install and target add passed through the default hostname, local CONNECT proxy/site CA and `--no-self-update`, in 6 requests/3,913 actual served response bytes; exact sequence assertions are version-aware, and no fallback to positive-only L2 is needed. Future `curl` coverage uses a filtered L1 `github-release` view. Cached `AGM_RUSTUP_FIXTURES` L2 is manual-only, never push/PR. `rustup toolchain install`/`target add` live large installs and GitHub L3 are hand-run only; `uv python install` remains with the deferred `uv` work.

#### Phase 4: PyPI

**Execution order under decision 32:** after phase 3 without `uv`, phase 5 (git) and D5 come first; see the execution-order note at the start of §11.3. This section is listed here for numbering.

**Study (H1, 2026-12-21):** [`docs/refs/pypi.md`](docs/refs/pypi.md) and [`docs/refs/uv.md`](docs/refs/uv.md), with check C3 (below). It changes five things assumed here and in §7: a simple page is JSON or HTML by `Accept`, and pip before 22.2 (Ubuntu 22.04's) reads HTML only; Poetry reads `/pypi/<p>/<v>/json`, pip and uv no JSON API page; no sdist has a `.metadata` file, so its dependencies need the sdist itself, while every wheel measured has one; `uv.lock` names files and their SHA-256 like `Cargo.lock`, and `uv sync --frozen` fetches no page; uv downloads Python from `releases.astral.sh` before `github.com`. Tasks H2–H14 are in `docs/tasks.md`; the study's four questions are decided (decisions 59–62).

**Status (2026-12-24): phase 4 is done** (H1–H20; H14 closed it, reading §7, §9.3, the protocol's `pypi` and `uv` parts, the two references and the guide against the code).

- **Built:** `agm-src-pypi` reads the pages, Python's rules (H3) and the exact inputs; a `pypi` repository syncs `uv.lock`, `pylock.toml` and hashed requirement files for its targets into `pypi-selection/1` (§3.5), asking only the pages whose serial moved (H4), and closes its pins and unhashed requirements over the dependencies the wheels' `.metadata` give (H5, §7.3). An sdist is read, never run: its static dependencies and its build requirements are closed where no wheel fits (H15), with what its `setup.py` or in-tree backend states, parsed by Ruff's parser (H19, decision 63). By popularity under a budget (H10, §6), `stick`, `drop`, `--dry-run` and `--explain` (H16). The snapshot holds what a plan serves, not what it only read (H17); pages are structural and files payload, it crosses an exchange whole with any file a hole, and `verify --online` repairs from the selection (H6). A site serves the pages cut to what it holds, by `Accept` (H7, §7.2). A `uv` repository syncs uv's releases and the builds each release's list names into `uv-selection/1`, served at `github.com`, `releases.astral.sh` and the installer at `astral.sh` (H8, §9.3). The setup page lists both with their commands (H9); the guide covers both (H12).
- **Checked:** pip 26.3.1 and 22.0.2, `uv pip install`, `uv sync --frozen`, Poetry 2.5.3 and `uv python install` against a site in the e2e tests (`tests/e2e/pypi.rs`, `uv.rs`); live by hand from pypi.org and GitHub (H11, `scripts/refcheck-pypi.sh`, `scripts/refcheck-uv.sh`); and by the guide alone on fresh systems with no route out (H13, above), which found that uv ignores the system's trust store without `UV_SYSTEM_CERTS=1`.
- **Not done:**
  - `.zip`, `.tar.bz2` and `.tar.xz` sdists are notes, not read (§7.3);
  - PyPy and GraalPy builds, and other indexes than PyPI, until a deployment asks;
  - `uv self update` from a site is not measured (`docs/refs/uv.md` §3); the static tree is checked behind nginx by CI only, as this machine has none.

#### Phase 5: git

**Study (G1, 2026-12-19):** [`docs/refs/git.md`](docs/refs/git.md). It changes four things assumed in §8.1: `git clone --mirror` also copies every pull-request ref (115,000 for `rust-lang/rust`), bundles are reproducible only when packed with fixed options, a transition may need no bundle, and hidden refs are not access control. Tasks G2–G10 are in `docs/tasks.md`; decisions 56–58 answer its three questions.

**Status (2026-12-20): phase 5 is done** (G1–G11; G10 closed it). A `git` repository is a group of repos, branches and tags with their full history (decision 56), fetched by the system's `git` and carried in reproducible bundles (decision 57) into bare repositories on the site. Clients clone and fetch from the original URLs through `agm serve`, or from a static tree with the limits of §8.1; LFS objects come by a policy, from the repo's own server or, once allowed, the one its `.lfsconfig` names (§8.3); single files answer at the forges' raw URLs; cgit shows the repositories under a name of the site's own. G10 read §8, the protocol's git parts, `docs/refs/git.md` and the operator guide against the code; what it corrected is the selection's format here, the completeness check (git's `rev-list`, not `fsck`), the hosts of a git root (protocol §3.3), and two remnants of `git clone --mirror`.

- **Tests:** 1,018 in the workspace, with real `git`, `git-lfs` 3.6.1 and cargo in `tests/e2e/git.rs`: seeds, increments, force-pushes, lost and damaged bundles, rollbacks, protocols v0 and v2, the static tree, LFS holes and misses, other LFS servers, raw files by every form of ref.
- **Live checks, by hand, 2026-12-19:** `scripts/refcheck-git.sh` passed on five repositories of GitHub, GitLab and `gitlab.kitware.com`, through `agm serve` and nginx (`docs/refs/git.md` §9). D5 ran the whole MVP by the guide with clone and fetch, before G8; LFS, raw files and cgit have not been through the lab.
- **Not done:**
  - the repos of mirrored packages as a selection (`from_packages`, §6, §10): the planner is built (phase 2c); it waits for a deployment that asks;
  - LFS uploads and locks, and pushes: the mirror is read-only, by design;
  - for a static tree, the LFS batch API and the raw URLs, which need `agm serve` (§8.1, §8.3);
  - gitweb, and cgit over HTTPS or with Debian's own service users: the guide's setup was tried with cgit alone, as one user (`docs/refs/git.md` §9);
  - which of a tag and a branch of one name GitHub's raw host gives: not measured; `agm` gives the tag, as git and GitLab do;
  - an `.lfsconfig` on another branch than the default: only the HEAD's is read, as git-lfs reads the checked-out one;
  - `agm holes --affected` for git: `agm holes` lists the LFS objects that are holes, by path.

#### Phase 6: feedback mode

- state lines → catch-up transitions, repair lines (`A`, `R`), `report.json` with strict online parsing, wishlist filling, `status --review`, `status --scan` (Cargo.lock, `rust-toolchain.toml`, requirements, `uv.lock`), recovery with `status --report --have`, `keep_catchups`, `redact` patterns (protocol §11.2).

**Phase 6 is done** (2026-12-28, I16). Built: state and repair lines (I2, I4), the catch-up export and its retries (I3, I5), the wishlist and scan filters (I6, I7), the import log, `report.json` and its review (I8, I9), the report online (I10), wishes and scans in every kind's selection (I11, I12, decision 67), alternatives for cargo and PyPI (I13, decision 68), recovery with a have list (I14), `agm answer` (I15, decision 66), and PyPI pages that drop what a hole breaks (I17). Each with its e2e test in `tests/e2e/feedback.rs` (and `pypi_holes.rs`).

**The round by the guide (I16, 2026-12-28).** The `agm` binary on this host, a `pypi` repository of live pypi.org (`six` pinned, Python 3.13 on `manylinux_2_41_x86_64`), a key from `agm keygen`; the site (`agm init`, `trust add`, `import`, `serve --wishlist`) and pip 26.3.1 on Python 3.13.5 in a user and network namespace with only loopback, `/etc/hosts` pointing pypi.org and files.pythonhosted.org at `agm serve`; a scanner that removed six's wheel from the seed's payload on the way in (`missing=1`).
- **Mode 1:** the configuration gained `packaging` (#2); the site's state line, typed lowercase on paper, `status --review`ed, went to `agm export --catch-up`; the catch-up applied, and pip installed `packaging` from the site; its miss on `certifi` went to the wishlist.
- **Mode 2:** `agm status --report report.json pypi --repairs retry --scan proj` (a `requirements.txt` pinning `idna==3.10`) held the retry of six's wheel, the wish for certifi and the scan entry, as `--review` showed. `agm answer report.json` synced and planned #3 with certifi and idna 3.10 for that run, and exported the catch-up with six's wheel again; imported, `missing=0`, and pip installed six, idna 3.10 and certifi. `agm.toml` named neither.
- **Again:** `scripts/round-feedback.sh` runs the round (`AGM`, `AGM_PIP`, `AGM_CA_FILE`); it passed a second time, unchanged.
- **Found:** `agm answer` did not say which pins it took for the run (I18, now done); `status --review` did not show a report's recovery, now fixed.

**Not built or not checked:** the round used PyPI only, on one host: cargo against real crates.io needs its 2.5 GB dump, and cargo, apt and git rounds ran in the e2e tests only (fake upstreams, real cargo); recovery and alternatives were checked by e2e tests, not by the round. No deployment has used feedback mode. A git repository recovers with whole bundles (a have list holds the store's blobs, not git's objects). `agm answer` takes no `--reference-time`.

**Study (I1, 2026-12-25).** What phase 6 starts from:

- **Built:** the formats of everything that crosses back, in `agm-core` with golden tests: state and repair lines (`lines.rs`), `report/1` (`report.rs`), the have list (`have.rs`). The online history records each release and seed transition with its `tid` and `files` (`history.rs`). `keep_catchups` is parsed and used by nothing. `agm serve --wishlist` and `agm wishlist --from-log` record a `404` on a mirrored host.
- **Not built:** everything that writes or reads them. `agm status` prints `seq=`, `root=`, `live=` and `missing=`, not state lines. A site prints each applied transition's `tid` but keeps no file list, so it cannot name a hole by index. The wishlist checks the host only, not the path and name filters of protocol §10 and §11.2. `agm plan` and `agm export` take no state, repair, report or have input.

**Where each input enters.** Every kind makes its selection at `agm sync`, so an input that changes what a repository holds enters there, as a change for that one run, and reaches every subscriber with the next snapshot (protocol §10). An input that changes only what one site receives enters at export:

| Input | Changes | Enters |
|---|---|---|
| state line, a report's `repositories`, a have list | what one site receives | a catch-up export |
| repair `R` (retry) | what one site receives | the same catch-up, its files carried again |
| wish, scan entry | the shared selection | the answer's sync, as a pin for that run |
| repair `A` (alternatives) | the shared selection | the answer's sync, its files unavailable for that run |
| a wish for something not mirrored | nothing | listed for the operator (protocol §10) |

What a site sends never enters the online directory. Each input is read from the file named on the command line, used for that run and forgotten; only the run's own output names it (protocol §4.0). A catch-up enters a repository's history only with `keep_catchups`, and never a channel's release list. An *answer* is what the online side sends one site in reply: `agm answer` syncs what the input's requests touch, plans it and exports the catch-ups, in one run (decision 66). The question left for the owner is in §13; the tasks are I2–I16 in `docs/tasks.md`.

#### Phase 7: hardening

- split fetch and sign hosts with rebuild-and-check (protocol §9.5), candidate directories, independent fetches;
- apt subset mode ranked by popcon (the planner's popularity is cargo's so far); pinned old apt versions in an extra repository signed offline (§9.1);
- pass-through for huge one-off items, streamed from upstream to the medium without storing (§3.5);
- more ecosystems.

Its tasks are J1–J12 in `docs/tasks.md` (2027-01-01): the split hosts' study first, the key of the pinned-versions repository and the new kinds wait for the owner's decisions.

**The study of split hosts (J1, 2027-01-01).** Protocol §9.5 read against the code. Signing, co-signing and quorums exist; nothing builds or checks a candidate.

- **One fetch path, so record and replay.** Every kind but git fetches through one trait, `agm_src_http::Fetcher::get` (`crates/agm-src-http/src/downloads.rs`), and tests already script it. So the sign host need not rewrite any kind's selection as a function of stored inputs. It reruns the same `agm sync` against a replaying `Fetcher`:
  - **The fetch host records** each request the sync made: its URL, with what changes the answer (`Accept`, `?format=`), and its outcome. The outcome is the hash of the body used, which is stored as a blob, or a status (`404`) or a transport error, since fallbacks and failed views must replay too.
    - A `304` records the stored body it reused, so a replay always answers `200`, and conditional headers are ignored.
    - A redirect's target is never recorded: GitHub's and LFS's are signed URLs (`docs/refs/git.md`).
    - Much of this exists: the fetch index already maps each URL to its body's hash.
  - **The sign host** answers each request from that record and the candidate's bodies, after checking each body's hash. Any request the record lacks fails its view, which the fetch host's run would then have shown as failed too.
  - **Git** is the exception: system `git`, not the trait. The sign host fetches from the candidate's bundles into its own bare repositories, checks them (`git bundle verify`, `git fsck`), and selects from their refs. LFS objects go through the trait, checked by their SHA-256 oid.
- **Payload is present by reference.** The sign host holds the roots and nodes it signed, not their payload. But a sync writes a view's selection only when its files are in the store (apt's `pool/`, cargo's `.crate` files, …), and skips fetching what the store holds. On the sign host, a payload blob counts as present if a root it signed reaches it, or if the candidate's `blobs/` holds it with the right hash. Replay never serves payload.
- **State flows from the sign host to the fetch host.** Several syncs read the previous state:
  - PyPI asks a page again only if its serial changed;
  - the ages of cargo and PyPI come from the live snapshot (decision 40);
  - `github-release` keeps its previous selection when a selector matches nothing;
  - plans take their bases from the channel history.

  The sign host's copy is authoritative: it is what it rebuilt and signed. The candidate names the digest of the state it started from, and the sign host refuses one that differs from its own ("state diverged"). After each signed run, the sign host writes its state (selections, ages, histories, fetch-index entries), and the fetch host takes it back. That state is global, not site state; both hosts are on the online side.
- **By kind:**

  | Kind | Inputs a sync reads | Upstream signature | What the sign host checks beyond the replay | Notes |
  |---|---|---|---|---|
  | `apt` | `InRelease` (`Release`, `Release.gpg`), the indexes, `pool/` files | `InRelease`, against the archive keyring | the whole chain, as the sync does: signature, then index hashes, then file hashes | a variant's `404` and its fallback are recorded |
  | `cargo` | `config.json`, index files, the operator's lockfiles, the crates.io dump for popularity | none | each `.crate` against its index `cksum` | the dump (2.5 GB gzipped, `docs/refs/cargo.md` §2) is streamed and never stored; the ranking derived from it is carried instead (decision 69) |
  | `pypi` | the simple API's root (serials), project pages, JSON API pages, `.metadata` files, the operator's inputs | none | each file against its page's SHA-256 | pages skipped by serial come from the previous selection (the state rule) |
  | `git` | bundles of the fetch host's bare repositories | none; objects are named by SHA-1 with collision detection | `git bundle verify`, `git fsck`; refs only as given | the sign host packs its own bundles, reproducible for one git version only (decision 57); co-signers compare refs and objects (decision 70) |
  | `github-release`, `uv` | GitHub API answers, assets, uv's `download-metadata.json` at each tag | none | each asset against the API's `digest` where given; each Python build against uv's list | the token stays on the fetch host |
  | `rustup` | `manifests.txt`, manifests, `.sha256` sidecars, installers, components | `.asc` carried, not checked (decision 37) | sidecar, then manifest, then component hashes | its selection already records every online input |
  | `http` | its URLs | none | nothing: only an independent fetch helps | |
  | feedback | a report or paper lines, for one run | none | as `agm answer` checks them | carried in `inputs/`, deleted after the run (decision 8) |

- **Unsigned sources** (all but apt) are checked for consistency only: each file against the hash its index gives. A fetch host that forges an index and its files together passes. Only independent fetches (J6) catch that, or the quorum of sign hosts if each also fetches.
- **The reference time** is the candidate's. A sign host reads no clock: its operator confirms the time with `--at`, and it refuses a time earlier than the last one it signed (decision 72).
- **Built (J2, 2027-01-01):** `agm_online::record`, used through `sync::sync_recording` and `sync::sync_replay`.
  - The record is in memory; J3 gives it a format inside `candidate.json`.
  - GitHub's API answers are read whole and recorded (`Fetch::get_recorded`).
  - Cargo records the name and popularity lists it derived from the dump, as `CratesDump`, and a replay takes them instead of the dump (decision 69).
  - Signed URLs, LFS and the dump's bytes are never recorded.
  - A test per kind (`http`, `cargo` with and without popularity, `apt`, `pypi`, `github-release`, `rustup`, `uv`) replays a recorded sync on a second online directory, and checks that every file it writes is byte for byte the same; a `304` replays against the replay's own state.
  - In these tests the replay holds every body, payload included. A sign host holding only what a candidate carries needs J4's payload by reference.
- **Built (J3, 2027-01-01):** `agm candidate` (`agm_online::candidate`) writes `candidate-<id>/`, `candidate/1` in protocol §9.5.
  - One `blobs/` holds everything by hash: the bodies the run's requests used and the transitions' payload files, git bundles included. The study's `inputs/` and `git/` are folded into it: both are blobs, and a sign host looks them up by hash.
  - The state is named by digest: the state files by their bytes, each history and snapshot record by its CJSON, each fetch index by its entries in URL order. J4 compares the list with its own; J13 carries the state itself.
  - The fetch host records its snapshots when it plans, and no transition or release.
- **Built (J4, 2027-01-02):** `agm check-candidate` (`agm_online::check`), protocol §9.5 steps 1–4.
  - The rebuild runs on the sign host's own directory, since its state is the reference. A redb persistent savepoint and a copy of the state files undo it when the candidate is refused or the check stops half way (`check/` in the online directory). Blobs written to `objects/` since the savepoint stay, unreferenced, for `gc`.
  - A foreign base is refused before the rebuild, by the results of the transitions the sign host exported; the rebuild's own bases come from its release lists.
  - The test round: a candidate with an extra blob, a forged index body, a foreign base or a blob not its hash is refused, and the state is unchanged after each; the honest one is accepted, and the sign host then has the fetch host's state digests.
  - Split out: git (J14), refused until then; payload by reference (J15), since a sign host's store holds the payload it exported, and `gc` keeps what kept roots reach.
- **Built (J5, 2027-01-02):** steps 5 and 6.
  - What runs after the rebuild (the export, or the co-signer's comparison and record) runs before the savepoint is released: a failure there undoes the check too.
  - A co-signer compares meaning, not bytes: `volume.json` names every file the site reads by hash, and the structural blobs by the kept roots, so the same transitions, kept roots and files, with the same bundle id, time and trust statements, are the same volumes for the site. The volume split, archives and `meta` may differ (`--volume-size`), and are not checked.
  - The co-signer records the signer's volumes as its own export (`release::record_export`), so the two sign hosts keep the same state; the end-to-end test checks their state digests are equal.
  - `agm cosign` without `--candidate` still signs without a rebuild, for two keys on one online host.
- **Consequences for the tasks:** J2 becomes the record and replay of the fetch path, done once for every kind, and the payload-by-reference rule goes into J4. The state's return is a new task, J13. The owner decided the four questions the study raised (decisions 69–72).

#### When a deployment asks (decisions 24 and 26)

Built when a deployment needs them, not before:

- the issuing CA in own and provided modes, `agm ca export`, the port-80 CA endpoint (proposal §7);
- role builds: one binary with a Cargo feature per role (decision 25, proposal §11);
- `replica/1` from site to server, `--listen-plain` and `--trusted-proxy` (proposal §6, §8);
- `agm cosign --signature FILE` for signatures made elsewhere (an HSM);
- the store's large blobs on object storage (proposal §9);
- the built-in DNS responder (`agm serve --dns`), a data-diode sender (`agm send --diode` with carousel repetition), re-signed filtered apt indexes;
- the `dir` source, `agm ca split`;
- `agm site run`: import and serving in one process, swapping the served view after each import, so a site with `agm serve` updates without a restart (proposal §8); `/.agm/health`, `/.agm/metrics` and `Cache-Control` for a load balancer or a caching proxy in front (proposal §6);
- a media station on Windows: free space is read through `statvfs`, Unix only;
- packaging: systemd units (a timer for `sync`, `plan` and `export`, a service for `serve` stopped around each import, a timed `import --watch --once` where the static tree serves), rotation of the wishlist and blocked logs, the files' modes and owners (D2, moved out of the MVP by decision 29);
- a longer apt grace period: `keep` retaining more than the previous root (protocol §12). Each extra root's dropped `.deb` files would be carried again in every release, since a transition assumes only what its base root reaches (protocol §5.1);
- PyPI's pages after holes: a version whose dependency's files are all holes stays listed, and installing it fails on that dependency; dropping such versions until nothing changes, as cargo's index does, needs each version's `.metadata` read on the site, itself payload (protocol §4.1, H14);
- a single file bigger than a whole volume, travelling in parts across volumes; it is refused now (protocol §5.3), and would need the parts listed in `volume.json`.

## 12. Decisions

Decided 2026-12-08:

1. **Filtered indexes for cargo and PyPI:** yes (§7.2).
2. **apt index:** upstream unchanged. Full-suite mirroring (`mode = "full"`) is recommended for Debian and Ubuntu, and subset mode stays available (§7.3).
3. **Dependency defaults:** all optional Cargo dependencies of a pin, while lockfile entries are taken exactly (decision 30); all PyPI extras except a deny-list (§7.3).
4. **Git implementation:** system `git` for transfer and serving; cgit or gitweb for browsing (decision 26). gix was ruled out: it has no server side, no bundle support and no delta compression (gitoxide `crate-status.md`, checked 2026-12).
5. **Git history:** full history.
6. **DNS:** generated configs for external DNS servers (§5.2); the built-in responder when a deployment asks for it (decision 26).
7. **Holes from scanners in transit:** payload travels one entry per blob in standard ZIP/tar transport archives, which may be altered, extracted or repacked on the way. Removed files make snapshots partial, not unusable, and apt keeps its upstream index (§3.3).
8. **Online keeps no site state, not even combinations:** state is per repository. Each repository has a linear, shared history of snapshots; volumes carry per-repository transitions valid for any site; subscriptions are chosen offline (§3.3). Reports, repairs and recovery lists are used for one plan, then deleted. Holes are offline knowledge, reported only to ask for repairs (§3.3).
9. **State returned to the online side:** usually nothing. Sites subscribe to feedback-free channels (weekly or monthly releases of all repositories, with overlap and periodic seeds). A site that is behind sends per-repository state lines on paper (`crates-top5000 41-QK`). Have lists, per repository, are for recovery only (§3.3).
10. **Snapshots:** content-addressed trees in the blob store, identified by root hash (§3.2). Bundles are simply the missing blobs plus the new roots.
11. **Bundle authentication:** post-quantum hybrid, kept OpenPGP-compatible so third parties can verify: a v6 ML-DSA-65+Ed25519 signature (RFC 9980) made with rPGP. Manual digest check as an option (§4).
12. **Online/offline interface:** specified in [`docs/protocol.md`](docs/protocol.md) v1 (draft).
13. **Ecosystems on day one:** Debian, Ubuntu, crates.io, PyPI, Git with LFS, rustup toolchains, uv and its Python toolchains, plus GitHub release assets.
14. **Stable selection:** selected versions stay for `stick` snapshots after they stop being chosen (decision 40). There is no transfer budget: oversized transitions are split across volumes, never cut (§6).
15. **Determinism:** online outputs are pure functions of inputs, configuration, histories and a declared reference time, so independent sign hosts can rebuild and co-sign them (protocol §1, §9.5).
16. **Transfer media:** exFAT, NTFS and ISO 9660 + Joliet. Every file has one readable name with a familiar extension (protocol §5.2, §5.8).
17. **Export destination:** `agm export` writes either straight to a mounted transfer medium or to a local directory; both are supported (protocol §5.8).
18. **Tier-1 report:** leaves only on outbound media, write-once preferably. There is no paper encoding; paper is for state and repair lines.
19. **CLI:** `clap` with `clap_complete`, for help on every command and shell completions.
20. **Store:** hybrid. Small blobs (under 3 KiB, one redb page; 64 KiB until R25 measured the page cliff) and all metadata live in a `redb` database; large blobs stay plain files. Local only: the protocol is unchanged (§3.1).
21. **`ring` stays:** it is the one dependency that compiles C (vendored, through `cc`, no system library). The pure-Rust rustls providers were evaluated on 2026-12-11 and judged less mature (§11.1).

Decided 2026-12-11:

22. **Lean core, open seams** (§1): `agm` does what only it can do, and leaves every other job open to a tool that does it better, through documented formats and interfaces. Unknown deployment parameters become options with simple defaults. Full static serving is supported, so any web server, object store or CDN can serve the mirror ([`docs/proposal-roles.md`](docs/proposal-roles.md)).

Decided 2026-12-11, after the plan review ([`docs/review-plan.md`](docs/review-plan.md)):

23. **Order after phase 1:** real content to a real client first. cargo from explicit lists (2a), apt in full mode and from explicit lists, after a study of the archives (2b), then the planner (2c), toolchains, PyPI, git, feedback mode, hardening. Each phase ends with a real-client test, determinism of its sources, a real upstream fixture and a read of DESIGN against the code (§11.3).
24. **Serving seams follow deployments:** the issuing CA modes, role builds and the site-to-server replica are built when a deployment needs them, not before phase 2. Static serving comes with phase 2a. `agm site run` waits too (2026-12-13): a site that serves with `agm serve` stops it, imports and starts it again, seconds of downtime per import, and one that cannot afford them serves the static tree.
25. **Role separation through Cargo features** of one binary (`--no-default-features --features serve`), not separate binaries: one source tree, one CI, one bootstrap layout, with the same guarantee of what each build links.
26. **On request, under decision 22:** the built-in DNS responder, a data-diode sender and re-signed filtered apt indexes. Protocol §5.7 stays the interface for diode products. cgit or gitweb replace `agm`'s own git viewer.
27. **Defects first:** a store format version (R23) and the interop tools in CI (R24) are done before phase 2.

Decided 2026-12-14:

28. **No full mirror on a test machine:** no test machine will have the disk for a full apt suite or C5's 100 GB of large blobs. Full size is checked at the real count with tiny payloads (the shrunk suite) and at the real blob size with fewer blobs (R40), and extrapolated from both. The first site that mirrors a full suite measures it on its own hardware. CI runs on GitHub's free runners, which hold the build and the small hermetic test suite but no scale test. R81 (2026-12-19) enforces that split: B9/B11/B29 and pinned apt L2 run only in the bounded manual heavyweight workflow, not on push/PR.
29. **The MVP is cargo across the gap:** phase 2a's content, deployable. The operator guide, licence and a dry run by the guide (D1, D3, D4), and CI run once on GitHub (R35), come before phase 2b. Packaging is not in it (the owner's decision, 2026-12-14): the operator runs each step by hand, the import included, as the guide says; systemd units and log rotation wait for a deployment that asks.
30. **Cargo lockfiles are taken exactly** (2026-12-14, the owner's decision): a lockfile entry is selected as it is named, without a closure, and only required dependencies (normal and build, not optional) count for the closure rule, the served index filter and `agm verify` (§7.1, §7.3). Pins keep the conservative closure. The conservative rule made a 5-crate lockfile 2,262 versions (R43).
31. **Licence: `MIT OR Apache-2.0`** (2026-12-14, the owner's decision), the usual dual licence of the Rust ecosystem. Both are already allowed for dependencies, so `cargo deny` checks agm's own crates with the same list (D3).
32. **The MVP has more than cargo** (2026-12-14, the owner's decision; it widens decision 29): cargo, apt, Rust toolchains through rustup (with `github-release`, which phase 3 builds first) and git. In that order: phase 2b (apt), phase 3 without `uv` (`github-release`, `rustup`), phase 5 (git). PyPI (phase 4), `uv` and the planner (phase 2c) come after the MVP. What D1–D4 did for cargo is done again for the whole: the guide gains each kind, and a dry run by the guide covers them all (D5). Cargo alone stays deployable meanwhile.
33. **apt on plain HTTP** (2026-12-14, the owner's decision; B13): the apt hosts are answered on port 80 as well as 443, by `agm serve` and by the static tree's web server, so the default `http://` sources of Debian and Ubuntu work unchanged ([`docs/refs/apt.md`](docs/refs/apt.md) §1.3, §4.5). Only the apt hosts, only GET and HEAD; apt's integrity comes from the upstream `InRelease`. Every other host stays HTTPS only. Done in B13 (2026-12-16): `agm serve --listen-http`, `web-config --nginx --listen-http`; real apt checked against both.
34. **A setup page** (2026-12-14, the owner's proposal; R52): a fresh client may not have the sources a site serves even where they are the standard ones (pockets, vendor repositories, PPAs), and the vendors' pages are out of reach. `agm serve` publishes, on plain HTTP and HTTPS, under `/.agm/` on every served name and at `/` on any name it does not serve (its own address), an `index.html` built from the live snapshots and the configuration: the site CA and its fingerprint, then per repository the client configuration (apt `.sources` files and keyrings) and what each needs, in the order to follow. `agm static` writes the same files, so a web server over the static tree serves them too. It extends the CA download of [`docs/proposal-roles.md`](docs/proposal-roles.md) (own mode). See [`docs/refs/apt.md`](docs/refs/apt.md) §7. Done in part (R52, 2026-12-18): `agm_serve::setup` generates the files from the live snapshots and the site CA; `agm serve` and `agm static` serve and write them, and the guide's §5 starts from the page; a real apt client in the lab and live nginx passed with D5 and R80 (2026-12-19).
35. **Third-party apt repositories are in the MVP** (2026-12-14, the owner's decision; it widens decision 32): vendor repositories (Docker, Microsoft, VirtualBox, …) and Launchpad PPAs, in phase 2b, with a newest-N mode for those that keep every version, and their keyrings handed to clients by the setup page (decision 34; [`docs/refs/apt.md`](docs/refs/apt.md) §6, B15, B16).
36. **crates.io full and by popularity are in the MVP** (2026-12-14, the owner's decision; it widens decision 32): a `cargo` repository may mirror every crate version (`mode = "full"`), or select by popularity under a budget (§6: `roots`, `versions`, `budget`, `stick`, `exclude`). So the cargo part of phase 2c comes into the MVP, after phase 2b; its PyPI part stays with phase 4, after the MVP. Sizes from the db-dump of 2026-12-14: 4,058,256 versions of 408,921 crates, 910 GB (32.5 GB of it yanked); the newest version of each crate 67 GB; 566 GB published in the last year, about 11 GB a week, which is what a weekly release of a full mirror carries.
37. **rustup is checked by HTTPS and SHA-256, not by its `.asc`** (2026-12-14, the owner's decision; check C4): Rust's signing key has only SHA-1 self-signatures, which `agm` refuses as `sqv` does, and rustup itself stopped checking signatures in 1.26. The fetch host checks each channel manifest against its `.sha256`, both fetched over HTTPS, and each component against the manifest's hash; the `.asc` files are carried and served unchanged, unchecked. Revisit if the Rust project publishes a key with SHA-2 self-signatures or a new signing scheme.
38. **Upstreams and views, and suites as templates** (2026-12-15, the owner's decision; it replaces B4's configuration format). What the fetch host downloads (`[upstream.<id>]`) is configured apart from what sites receive (`[repository.<id>]`, a view, `from = "<upstream>"`), §3.3 and §10:
    - **Views only narrow** their upstream: releases, suites, architectures, components, languages, index kinds, and the mode (full, subset, later popularity and newest-N). Anything the upstream does not have is refused when the configuration is read. A repository without `from` is its own upstream under its own name, so existing configurations and online directories keep working.
    - **Sync per upstream, plan per view.** The sync fetches the union of what the upstream's views need, and every view is planned from the same synced state, so views of one upstream agree on `dists/` within a release. The fetch index and cargo's name list are kept per upstream, the selection per view. Every file apt and cargo fetch has a published hash, so the sync looks it up in the store before fetching it: a file served under two archives (Ubuntu's `ports.ubuntu.com` and `archive.ubuntu.com` for 26.04 arm64) is downloaded once.
    - **apt suites are templates.** `releases` lists the releases; a suite is written in full with `{release}` (`"{release}-security"`), the only placeholder, and expands once per release; a suite without it is one suite. `[upstream.<id>.release.<name>]` narrows one release (suites, architectures, components, languages, index kinds). An upstream with `releases` has `{release}` in every suite and one without has it in none: a fixed suite beside templated ones goes in an upstream of its own, since it would belong to no single release. The suites of one release form one dist set for the subset closure, which runs per release (B18). No distribution is built in: Debian, Ubuntu (with its ports archive as a third archive) and vendors are all written the same way, and each archive gives the configured architectures its `Release` lists. Chosen over a `pockets` field, Ubuntu's word, which Debian lacks.
    - **`languages`**: `"all"` (the default, every `Translation-*` `Release` lists) or a list. apt asks for the user's language and fails on a listed one that is `404`, so a list makes the setup page (R52) hand out `Acquire::Languages` for clients (`docs/refs/apt.md` §2.2).
    - **A site serves a suite from one repository** (B24, the owner's decision, 2026-12-15): a site with Debian 12 and 13 machines takes `debian-12` and `debian-13`, never `debian-13` and `debian-13-dev`, because it answers each path from one repository, and two of them at different snapshots would mix one's `InRelease` with the other's indexes. That is a site's problem only: online, two upstreams may name one suite (the sync downloads its indexes once, by their published hash, B19), and two views of one suite are both planned and exported. The snapshot root records its suites under every name it serves them (protocol §3.1), and the site refuses an overlap when a transition applies (`view-overlap`, protocol §6.3, B20), whatever upstreams the roots name. The export cannot check it, since the online side does not know which repositories a site holds (§3.3, "Why per repository"), and `agm subscribe` cannot either, as first planned: the site learns a view's suites from its first root. A seed that would start a second view of a suite is ignored with a note, and a view subscribed before the first import is the one chosen. Cargo and PyPI each serve one index host, so a site takes one cargo repository and one PyPI repository, whatever their upstreams.

39. **The online fetch engine becomes async** (2026-12-15, the owner's decision; the review of 2026-12-15, F4, [`docs/review-architecture.md`](docs/review-architecture.md)). B25 kept the sync code blocking: each worker a thread with its own fork of the client, its own runtime and connections, made again for each batch. Instead the sync runs on one tokio runtime, the server's stack, so no new crate: `Fetcher` is async, a semaphore per host (`fetch_concurrency`) and one cap over all requests bound what is in flight, and each host keeps one set of connections for the whole sync. Chosen for the long run over keeping the blocking client with longer-lived forks: more kinds and hosts fan out (apt `pool/`, cargo, git, release assets), and one runtime makes limits, timeouts and cancellation one place. Store writes stay blocking, on a blocking thread; outputs keep the job order, so determinism holds (decision 15). R61, after the online code becomes a library (R58) and before the per-kind sync interface (R59), which is async from the start. Done (R61, 2026-12-17): the engine and the HTTPS client are a crate of their own, `agm-fetch`, the client behind its `http` feature, so `agm-online` holds no network code (§3.5).
40. **Stickiness is counted in snapshots, not time** (2026-12-15, the owner's decision). `stick` was a duration (26 weeks) after a version stopped being chosen. It becomes a number of new snapshots of the repository (default 26), with no minimum duration: the history gives it for every kind without a clock or upstream dates, aging alone never makes a snapshot, and a pause expires nothing. An urgent extra snapshot ages every retained version by one, and a faster cadence shortens the time a version stays; the owner accepted that. A yank or a deprecation now ends stickiness, though a pin or lockfile entry still chooses a yanked version. Rejected: keeping versions on the site past the selection, which would make sites differ and need the indexes rewritten there; publication age, which not every kind's index records; "until removed", which only grows (§6.3).
41. **The site side becomes a library now** (2026-12-17, the owner's decision). The review of 2026-12-15 (F1) made `agm-online` necessary and `agm-site` optional. Without it, the end-to-end tests drive the site through the binary's own modules and cannot leave it (R60), and the site's errors stay text. The owner chose to make it before the cargo part of phase 2c, rather than when a second binary or harness needs it: phase 2c and phase 3 add site code (overlays, new kinds' validity) that would otherwise land in the binary. `agm-site` holds the site commands' logic with typed errors (R67), and the end-to-end and scale tests then move to tests driven through `agm-online` and `agm-site` (R69). Rejected: waiting, which lets the binary grow and keeps the tests in it.
43. **Documents as serde types, in the order their format declares** (2026-12-18, the owner's decision, on [`docs/proposal-documents.md`](docs/proposal-documents.md)). The owner challenged CJSON as a hand-written parser and writer over `serde_json::Value` trees, and asked whether large documents should be JSON Lines. The proposal answers with what E11 and E12 measured: the cost is the tree and the whole-document read, not the syntax. Accepted as recommended: CJSON documents become serde types, written through an `agm-core` formatter and read with derived strict types (Part A); the fetch index and the transitions' `files` become store tables (Part B); `volume.json` is copied to staging under a bound, its signatures checked by streaming, and parsed as a stream, with no protocol change (Part C, C1); upstream JSON is read with plain `serde_json` into typed structs (§7 of the proposal). JSON Lines only where records are appended or streamed and never hashed whole. And, the owner's addition: **an object's fields come in the order its format lists them, not sorted**, and a map's keys (objects whose keys are data) by their UTF-8 bytes; protocol §1 says so, and each format of the protocol gives its order, small fields first and long lists last (`volume.json`'s `transitions`, a transition's `files`), so a streaming reader knows the head before the lists. CJSON is therefore no longer a JCS subset; nothing needed that, since every hash and signature is over the bytes as written. The format tags stay, since nothing is deployed: each format takes the new order, and its golden vectors change, when it moves to serde (R71–R75); until then the code writes the sorted order the protocol had. The tasks are R70–R77.
42. **Optional dependencies are followed, and popularity views cover recent downloads** (2026-12-17, the owner's decision, on the table of §11.3, E3 and E10). Pins and roots keep following optional dependencies, since features are unknown and common ones turn optional dependencies on (`serde`'s `derive` is `serde_derive`); following required ones only would save about a quarter and break ordinary builds. An optional dependency that fails is left out and reported, never cutting its dependent (E3, §7.3). A popularity view takes the top 5,000 by 90-day downloads, each with `cover-recent` at 80 % and `max = 4`: 4.07 GB and 81.6 % of the downloads on 2026-12-17, where the top 20,000 with `latest-per-major`, `max = 2`, gave 11.47 GB and 67.2 %, because downloads go largely to older patch releases that lockfiles hold. A root someone named keeps `latest-per-major` with `max = 2`. A larger site raises the top N and the share, or sets a budget (§6.2).

44. **GitHub's shared unauthenticated budget is 20 calls/hour** (2026-12-19, the owner's decision): across `github-release` and future `uv`, `agm` checks and records its fetch-host usage before each core REST call and stops at 20 unauthenticated calls in the hour, reserving 40 of GitHub's 60 for urgent fixes. This is `agm`'s budget, not a change to GitHub's limit. Decision 47 separately authorizes the optional token and its authenticated limits.
45. **GitHub draft/prerelease selection** (2026-12-19, the owner's decision): `latest` and `latest-n` skip drafts and prereleases, and tag globs skip both. An explicit tag may name a prerelease; draft visibility follows GitHub's API response rather than an `agm`-invented filter (§9.4).
46. **GitHub empty selections and moved assets fail closed** (2026-12-19, the owner's decision): a listed asset returning `404` fails the view as **upstream moved** and preserves its previous selection. A tag or asset glob matching nothing is a configuration/selection error and also preserves the previous selection (§9.4).
47. **Optional `GITHUB_TOKEN`, scoped to the API only** (2026-12-19, the owner's decision): the fetch host reads it from the environment at sync time. It is never stored in the store, selection or snapshot, never logged and never site state. It is sent only to `api.github.com` on the initial API request, never to `github.com` asset downloads, redirect targets or storage hosts. With a token, GitHub's authenticated limits and response headers replace decision 44's unauthenticated 20-call cap. `403`/`429` always fails clearly with reset/`Retry-After`, with no retry loop (§9.4).
48. **rustup `latest-n` and manifest aliases** (2026-12-19, the owner's decision): take the last N dated manifests from `manifests.txt`, counting point releases separately. Serve dated and versioned manifests for every selected release; the newest selected release of each tracking channel also supplies its canonical `stable`/`beta`/`nightly` path. Explicit version/dated-only selections serve only their own paths (§9.2, protocol §3.3).
49. **rustup compression formats** (2026-12-19, the owner's decision): default to `["xz"]`, allow `["xz", "gz"]`, and refuse `["gz"]` when the manifest lists xz, because current rustup prefers `xz_url`. F3 also implements the reference client's `else url` fallback: when xz is absent, gzip is carried even under the default `["xz"]`; gz-only with xz remains refused (§9.2).
50. **rustup installer and self-update defaults** (2026-12-19, the owner's decision): for every configured host, carry current `rustup-init[.exe]` and the archive version named by `release-stable.toml`, with verified sidecars, plus the release file and `sh.rustup.rs/`. Add no older archives or extra installer-version switch in F3. The setup page may offer `curl https://sh.rustup.rs | sh` (§9.2, F5).
51. **rustup's `complete` profile** (2026-12-19, the owner's decision): accept it in configuration, but fail the sync naming every unavailable component; never silently skip them and add no force-like override in F3. Warn in the operator guide that rustup deprecates the profile and that it commonly fails (§9.2). F3 implements this together with decision 53's aggregated explicit/applicable availability failures.
52. **One online rustup repository; all distinct rustup roots overlap** (approved 2026-12-19, the owner's decision): the online configuration permits exactly one independent rustup repository. On a site, every two distinct rustup roots overlap on the fixed upstream hosts, regardless of upstream names or disjoint selected leaves, so two cannot be subscribed together (§9.2, protocol §3.1).
53. **Required distinct hosts and aggregated availability failures** (approved 2026-12-19, the owner's decision): `hosts` is required, non-empty and distinct, with no native-host default. Every unavailable explicit or applicable component or target fails the view before payload download, and the error names all of them; inapplicable global profile entries are not errors (§9.2, §10).
54. **Selected zst fails closed** (approved 2026-12-19, the owner's decision): when a selected component/target advertises zst, the view fails rather than silently choosing a lower-preference archive, because rustup prefers zst and F3 does not carry it (§9.2).
55. **Every required manifest alias and sidecar is mandatory** (approved 2026-12-19, the owner's decision): every alias required by decision 48 and its own `.sha256` and `.asc` must be present and coherent, or the view fails and keeps its previous selection. Verification is sidecar-first per alias, and aliases of one release must carry identical manifest bytes/hash (§9.2, protocol §9.5).
56. **Git mirrors carry branches and tags** (2026-12-19, the owner's decision, on G1): every `refs/heads/` and `refs/tags/` ref, and no pull-request or other ref, which for `rust-lang/rust` are 115,000 against 344 (§8.1).
57. **Git bundles are reproducible** (2026-12-19, the owner's decision, on G1): packed with one thread, without reusing the mirror's deltas or bitmaps, and from sorted tips, so that the same refs and git version give the same bytes. It takes about 12 times as long (6.1 s against 0.5 s for tokio). The bundle is kept and recorded, so a resend does not pack again (§8.1).
58. **The first git is clone and fetch** (2026-12-19, the owner's decision, on G1): then the dry run of the whole MVP (D5). LFS, `raw.githubusercontent.com` and browsing (G8, G9) follow it.
59. **Python's rules are `agm`'s own code** (2026-12-21, the owner's decision, on H1, question 3): PEP 440 versions and specifiers, PEP 508 requirements and markers, and wheel tags are written in `agm-src-pypi`, as strict as the specifications, with their examples as golden tests, rather than taken from Astral's `pep440_rs` and `pep508_rs` (14 dependencies besides, checked 2026-12-21). Adding `regex` and `url` for them is accepted, and `toml` for the lockfiles and `pyproject.toml`; any other new crate is discussed as usual (§11.1).
60. **PyPI pages by `Accept`** (2026-12-21, the owner's decision, on H1): `agm serve` answers each simple page as PEP 691 JSON or as HTML by the request's `Accept`, as `pypi.org` does, both derived offline from the filtered index (§7.2); a static tree holds HTML, which every client measured reads, pip before 22.2 included. `/pypi/<p>/<v>/json` is carried raw for every version carried, for Poetry; `/pypi/<p>/json` is not (`docs/refs/pypi.md` §3).
61. **uv's files under Astral's names too** (2026-12-21, the owner's decision, on H1): a site serves Python builds, uv's archives and its installer at `releases.astral.sh` (`/github/<repo>/releases/download/…`, `/installers/uv/…`) and `astral.sh/uv/install.sh` as well as at `github.com`, the same blobs, so `uv python install` and the installer need no setting and give no warning (§9.3, `docs/refs/uv.md`).
62. **Build requirements of sdists are read, never run** (2026-12-21, the owner's decision, on H1): the sdist of a version carried always travels; when no carried wheel fits some target, its build requirements are followed: `[build-system].requires` (setuptools without it), the additions of its backend by a table read in their source, `setup_requires` read statically from `setup.cfg` and `setup.py`, and an in-tree backend's `get_requires_for_build_wheel` read the same way, by the rules of `docs/refs/pypi.md` §2. What that reading cannot follow, and `.zip` sdists, are reported (§7.3).
63. **`setup.py` parsed by Ruff's parser** (2026-12-23, the owner's decision, on H19): `ruff_python_parser` and `ruff_python_ast` 0.0.25, Astral's, MIT, pure Rust, the grammar of current Python, rather than a parser of `agm`'s own, which H19 had begun. They bring 29 crates (`ruff_unicode_names2` under `Unicode-DFS-2016`, now allowed) and an MSRV of 1.98. `rustpython-parser` 0.4.0 brings as many and lags the grammar. Without the `stacker` feature, which needs C, the parser recurses without a bound, so `agm` bounds the input before parsing and parses on a large stack (§7.3).
64. **Every format at version 1 until the first release** (2026-12-23, the owner's decision, on H16 and R84): compatibility is kept between releases, and none is out yet, so it only costs code, tests and docs. Every format tag and the store's format version are 1, and a format changes in place, with no new version, no reader of an earlier shape and no migration (R84 removed them, R85 brought every format back to 1). A state of an earlier build, online or on a site, is not supported: the strict parse may refuse it, and it is made afresh. From the first release on, a changed format takes the next version and the release reads or migrates the one before.
65. **Repositories that share paths serve their union** (2026-12-24, the owner's decision, on R87: `agm` does the work and warns, rather than refusing and leaving it to the operator): a `uv` and a `github-release` repository may take the same releases. Both fetch an asset from its one URL and check it by the release's digests, and a sync skips an asset whose digest names a blob the store holds, so a shared asset is stored once and, where GitHub gives its digest, fetched once. A site answers a path from the first repository in lookup order, `uv` before the others and then by id (`Kind::lookup_rank`), since uv checks the hashes its repository synced against; a hole falls through to another repository holding the same file, never a different one, in `agm serve` and the static tree alike. `agm plan` warns of each path two of them hold with different content, naming the one sites serve (protocol §3.1, §12).
66. **One command answers a site** (2026-12-25, the owner's decision, on I1): an *answer* is what the online side sends one site in reply to what it sent: its state lines, repair lines, report or have list. `agm answer FILE... --to DIR` makes it at one reference time: it syncs only the repositories the input's wishes, scan entries and alternatives touch, with those requests added for that run; plans them, recording snapshots that every subscriber shares (protocol §10); and exports, for each repository the input names, a catch-up from the site's snapshot to the latest with the retried files carried again, ready for `agm sign`. It prints what it could not serve and the requests for something not mirrored, for the operator to approve. Nothing of the input is kept, and the catch-ups enter the history only with `keep_catchups` (protocol §4.0). A channel release answers nobody. The steps stay functions underneath, and `agm export --catch-up` stays for state lines alone (I3); there is no `agm sync --feedback`. (I15)
67. **Every kind takes a wish for one run** (2026-12-27, the owner's decision, on I12): a wish or a scan entry is added to the run's selection whatever the kind, not only where a selection is ranked within a budget. Cargo, PyPI and apt in `subset` mode take it as a pin; rustup, uv and `github-release` by widening the repository's settings (a toolchain, target, host or component; a uv release, Python or triple; a release's tag and asset), and a mirrored git repository by mirroring all its LFS objects. The widening is applied to the configuration in memory and never written, so the next run plans as configured. Something not mirrored at all (a git repository, a release of a repository no view lists) stays for the operator to approve (protocol §10). (I12)
68. **Alternatives, for cargo and PyPI** (2026-12-28, the owner's decision, on I13): an alternatives repair is built in phase 6, as §13 recommended. The answer's sync leaves out every version one of whose files is named, as if upstream had not published it, so the selection picks others for what needed it; it is shared by every subscriber until a later run selects those versions again. Only cargo and PyPI take it, their selection closing over dependencies; any other kind refuses it, with a retry as the way out. The named files count toward `max_repair` with the retries. `agm export --catch-up` refuses it, as it needs that sync first, which `agm answer` runs. A site does not wait for the answer: its holes stay served as protocol §7.1.1 says, and the PyPI pages drop what needs them as the cargo index does (I17). (I13)
69. **Cargo's popularity reaches the sign host as a derived ranking** (2027-01-01, the owner's decision, on J1): the fetch host carries the ranking it derived from the crates.io dump (a few MB), not the 2.5 GB dump. The sign host trusts it for the ranking alone. The ranking decides only which crates enter, and every crate is still checked against its index, which is unsigned either way.
70. **Co-signers compare git bundles by refs and object ids** (2027-01-01, the owner's decision, on J1): bundles are reproducible for one git version only (decision 57), so a co-signer checks that each bundle holds the same refs and the same objects as its own, not the same bytes. Sign hosts may then run different builds of git (`docs/modes.md` §3.2).
71. **The state returns to the fetch host on the candidate's media** (2027-01-01, the owner's decision, on J1): after each signed run, the sign host's selections, ages, histories and fetch-index entries go back to the fetch host by the same media or link as the candidate, the other way. It is global state, never site state.
72. **The sign host's operator confirms the reference time** (2027-01-01, the owner's decision, on J1): the sign host reads no clock. It takes the time on the command line (`--at`, as `agm sign` does), refuses a candidate whose reference time differs from it, and refuses a time earlier than the last one it signed.

## 13. Open questions

**PyPI and uv (H1, 2026-12-21):** the study's four questions are decided (decisions 59–62).

**Git:** the three questions of G1 are decided (decisions 56–58).

**Feedback mode (I1, 2026-12-25):** of its two questions, the first is decided (decision 66: one command, `agm answer`); one is open.

**Alpine (R98, 2026-12-30), the owner's to decide:** whether `apk` becomes a kind, and in which phase. [`docs/refs/apk.md`](docs/refs/apk.md) found it close to `apt`: signed indexes served unchanged, a `full` or `subset` mode, packages checked through the index's `C:` and their own `datahash`, no new crate. Two questions would come with it.
- **Holes:** apk installs around a missing file and leaves the system half-installed (§3.2 there), and the signed index cannot be cut on the site. Re-sign a filtered index with a site key, or leave holes to the hole list and a retry? *Recommendation:* leave the index as it is at first, as apt does, and list re-signing under "When a deployment asks".
- **`Packages.adb`:** carry the v3 index, which no client fetches yet, once its signature is understood? *Recommendation:* carry `APKINDEX.tar.gz` only, until a client fetches the other (§7 there).

**RPM (R99, 2026-12-30), the owner's to decide:** whether an `rpm` kind is built, for which families, and in which phase. [`docs/refs/rpm.md`](docs/refs/rpm.md) found the format easy (whole-file SHA-256 everywhere, content-addressed metadata, dnf fails cleanly on a hole) and two new things for `agm`:
- **The site answers how clients find repositories:** Fedora's metalink (`mirrors.fedoraproject.org`), Rocky's and Alma's mirrorlists, generated from the live snapshot. *Recommendation:* yes, as the setup page is generated; it is the only way stock repo files work unchanged.
- **Trust:** Rocky and Alma sign `repomd.xml`; Fedora and EPEL sign only packages. Verify Fedora's packages' RSA signatures online, with rPGP, since nothing signs its metadata? *Recommendation:* yes, and Rocky's or Alma's `repomd.xml` against their keys; RHEL stays out until a deployment brings a subscription.

**Arch Linux and the AUR (R100, 2026-12-30), the owner's to decide:** whether an `arch` kind is built, and what to do about the AUR. [`docs/refs/arch.md`](docs/refs/arch.md) found the official repositories the simplest yet (whole-file SHA-256 and the packager's signature in the database, unsigned databases, pacman fails cleanly on a hole, a rolling release that `agm`'s whole-snapshot model fits). The AUR is recipes, not packages: each build fetches its sources from arbitrary hosts (14 hosts for the top 30) and often from crates.io or npm, with nothing signed.
- **The AUR:** mirror its git and RPC and every source by its checksum, or build chosen AUR packages online and carry them, signed by the operator, as a pacman repository of the operator's? *Recommendation:* the second, as a later kind; a mirror of the AUR alone installs nothing offline.

**Open VSX (R101, 2026-12-30), the owner's to decide:** whether an `openvsx` kind is built, for VSCodium, code-server, Theia and the other editors that use Open VSX, and whether Microsoft's Visual Studio Marketplace is offered as a second upstream for VS Code. [`docs/refs/openvsx.md`](docs/refs/openvsx.md) found:
- **Open VSX** publishes each `.vsix` with its SHA-256 and a registry signature, through a REST API a mirror can read.
- **Serving is new:** clients query a gallery by `POST` and fetch assets on fixed paths. `agm serve` would answer the queries from the snapshot, which no kind does; the static tree cannot.
- **The Marketplace speaks the same protocol** at other addresses, with assets on per-publisher hosts. VS Code checks each package against its signature offline, and a mirror carries both unchanged.
- **The Marketplace's terms** (December 2026) forbid scraping it and any mirror or feed VS Code installs from, and name Microsoft's Private Marketplace, with a GitHub Enterprise or Copilot Business sign-in, as the route.
- **The owner's position, 2026-12-30:** those terms bind the operator who uses the service. They are not law and do not stop `agm` from implementing the protocol; the operator who runs such a mirror is solely responsible for its use, and the docs say so where that upstream is configured.
- **`.vsix` files from GitHub releases** can be a third source of the same gallery, for extensions that are on neither registry, or that their publisher keeps off Open VSX. With `ms-vscode.cpptools`, a stand-in gallery built from the release alone installed in VS Code. The release's signature halves, zipped, verified as the Marketplace's own; without them VS Code refuses unless `extensions.verifySignature` is off.
- **Some extensions download at first start:** CodeLLDB's registry package is a bootstrap that fetches its platform package from a fixed GitHub release URL. A `github-release` repository serves that URL unchanged; the gallery could instead list the platform packages, unsigned (§6.1).
- **The question left:** build it, and when? *Recommendation:* an `openvsx` kind with its gallery responder, the Marketplace and GitHub release files as further sources, when a deployment asks.


No design decision is open for F2: owner decisions 44–47 are implemented and its former implementation choices are resolved in §9.4 and `docs/refs/github-release.md` §8. F3 implements owner decisions 48–55 and its former implementation choices are resolved in §9.2/§10 and `docs/refs/rustup.md` §5/§8; independent-review corrections are applied. **F3 is done.** R82, the one F3 follow-up, is done. The `/archive/` on-demand path and uv's `releases.astral.sh` first URL remain deferred proposals, excluded from F2. R81 records the proposed CI size/RAM/scratch/request budgets without measuring the heavyweight ones, and validates the artificial rustup fixture feasibility and small-client ceilings; those budgets are proposals, not owner decisions. Five checks are listed, each scheduled in a phase (§11.3) with a fallback if it fails; C1 and C2 are done, and C5 is done at the full small-file count and the reduced large-blob size allowed by decision 28, with the combined 100 GB case extrapolated rather than run (R31a, R36, R40):

| Check | Question | Phase |
|---|---|---|
| C1 | rPGP security status and the `ml-dsa` advisory | 1a, before `agm-sign`; again on rPGP 0.23.1 (2026-12-24, R90): no advisory left |
| C2 | concatenated multi-signer signatures with rPGP and `sqv --signatures N` | 1b, first |
| C3 | uv's Python download metadata: embedded or fetched at run time | phase 4, H1 (2026-12-21): embedded, nothing fetched; builds come from `releases.astral.sh`, then `github.com` |
| C4 | rPGP without default features verifies RSA (`InRelease`, rustup `.asc`) | 2b, after the study (B2); passed for apt; rustup without its SHA-1 key (decision 37) |
| C5 | the store at scale: a million small blobs and 100 GB of large ones | before phase 2; the small half at full size (R31a, R36), the large half at this disk's size and extrapolated (R40, decision 28) |

C1 was run again on rPGP 0.23.1 (2026-12-24, R90, §4): its crypto stack fixed the four advisories rPGP 0.22 carried, and `deny.toml` ignores none. Before: rPGP 0.22's crypto stack carried four advisories with no fixed release. They were ignored with reasons in `deny.toml` and analysed in §4. A new advisory in rPGP's crypto stack is a reason to run C1 again, and a cryptography fix in it a reason to update the tree even without a new rPGP release.

**The store engine.** redb is kept: its page cliff is avoided by the 3 KiB inline limit, and what remains of C5's costs is `agm`'s own (R32 removed the last copies; §11.3). Two of its limits may matter later: copy-on-write pages rewritten up to the root on every change, and one process per database, so a separate `agm serve` cannot read while `agm import` writes (proposal §3). R34 measured fjall behind the trait the engine now sits behind (§3.1, R33) and kept redb (decision 28). LMDB and SQLite would allow readers in other processes, but bring C code, against decision 21. If R31 or serving from a separate process needs more, the fit for immutable, content-addressed blobs is append-only pack files with a sorted index, with a small database for the metadata.

Decided 2026-12-12:

28. **The store engine stays redb.** R34 measured fjall against redb behind the backend trait (R33). fjall's wins are real but narrow (a 1.6× faster bulk import at 100,000 registry-sized files, 1.2× at serving with the node cache, and 10–35 % less disk), and they cost what the online host cannot plan for: a fjall store is a directory of LSM-trees that compact in the background, so its disk use and latency are less predictable, and `agm backup` — which copies `store.redb` live because one file commits atomically — would need a snapshot or paused writes that is not implemented. redb's worst case in the matrix is 1.6× fjall's, its peak memory is the more predictable of the two (502 MiB against 699 MiB on the tiny-file import), and its warm lookups are faster (2.3–2.7 µs against 2.8–3.1 µs). The backend trait stays as the seam for a pack-file backend if R31 or serving from a separate process ever needs one. Figures in §11.3.
