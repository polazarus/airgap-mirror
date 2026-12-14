# Proposal: a lean core with open seams

*Status: proposed 2026-12-11, rewritten the same day around the operator's principle (§1). The principle is DESIGN §12 decision 22. After the plan review ([`review-plan.md`](review-plan.md)), decisions 23–26 settle the plan: static serving and `site run` come with phase 2a; the CA modes, role builds (through Cargo features, not separate binaries) and the replica wait for a deployment that needs them; cgit or gitweb replace `agm`'s own git viewer. The schedule is DESIGN §11.3; §11 and §12 below are annotated with what became of each step.*

## 1. The principle

`agm` stays lean and flexible. It does what only it can do: deciding what crosses the gap, crossing it verifiably, and applying it on the far side. Every other job sits behind a documented seam, so that a tool that does the job better, in general or in a given organisation, can take it over.

Deployments vary and most of their parameters are unknown in advance: the PKI, the load balancer, the object store, whether there is a second server, whether the media station is its own machine. They are therefore options, not questions. Each one is supported in its simplest form, with defaults for the smallest deployment, and none of them is required.

Full static serving is the main application: the served content can be written as plain files that any web server, object store or CDN can serve.

## 2. Deployments

| Role | Does |
|---|---|
| **Fetch** (internet) | `sync`, `plan`, `export`, `gc`/`verify --online`, `statement add` |
| **Sign** (no internet; split layout, protocol §9.5) | `keygen`, `sign`, `cosign`, `statement sign`, `bootstrap`; later, rebuilding a release |
| **Media station** (the site itself, or its own machine) | `copy`, `join`, `iso`, `check` |
| **Site** (offline) | `init`, `trust`, `import` (`--watch`), `status`, `holes`, `activate`, `gc`, `verify`, `backup` |
| **Server** (offline, near the clients) | serving: `agm serve`, or the static tree (§5) behind any web server |

- **Small:**
  - Everything offline is one machine, with no organisation PKI.
  - `agm` is its own CA, and the server hands that CA to clients.
- **Larger:**
  - Roles are on separate machines, to separate access.
  - The organisation's PKI gives the server an intermediate CA.
  - The infra team runs the server with its own tools.
  - One server; a second one is optional, for availability (§10).

## 3. What the phase 1 code shows

1. **Every role carries every role's code.**
   - The binary links 259 crates; `agm-sign` alone brings 203 (rPGP with ML-DSA, SLH-DSA and RSA), and `agm-serve` needs 111.
   - The server also gets the HTTP client, the archive writers and the signing code, and from phase 2 on every source adapter and the planner.
2. **The CA model fits only the small shape.**
   - `agm serve` loads the root key `ca/ca.key` and issues a leaf per SNI name on the fly.
   - It sends the leaf alone (`agm-serve` `certified_key`), which fails under an organisation intermediate.
   - Nothing imports a provided CA, exports certificates for another TLS terminator, checks name constraints, or caps a leaf at its issuer's validity.
3. **Import and serve share one redb store, which one process opens at a time.**
   - `serve` keeps the store open and reads the live roots once, at start.
   - A new import is not served until a restart, and on two machines the store cannot be shared safely.
4. **Serving is not reproducible outside `agm`.**
   - There is no file tree: blobs under 3 KiB, including many index files, are inside the database.
   - There are no cache headers, health endpoint, metrics or plain-HTTP backend for a proxy in front.
5. **DESIGN §5.3 promised cached tree nodes and binary searches,** while `agm-serve` read and decoded every node from redb per request and scanned it linearly. *Fixed by R21:* `NodeCache` and binary-search lookups.

## 4. The core and the seams

| Job | `agm` does it | The seam, for another tool |
|---|---|---|
| Fetching upstream | sources per ecosystem | *later:* a `dir` source that snapshots a directory kept by another mirror tool (debmirror, bandersnatch, …) |
| Selection, snapshots, transitions, volumes | core | the formats of `docs/protocol.md` |
| Signing | `agm sign`, `agm cosign` | standard OpenPGP v6 detached signatures, concatenated. *Planned:* `agm cosign --signature FILE` adds a signature made elsewhere (an HSM, `sq`) |
| Checking a volume | `agm import`, `agm check` | `sqv --signatures N`, `sha256sum` |
| Transport | `copy`, `iso`, `--watch` | any copy, diode or ISO tool: volumes are plain directories (protocol §5.8) |
| Scanning | — | any scanner; parts joined by `agm join` |
| Applying, holes, trust | core | — |
| Storage | local disk | *later:* object storage for large blobs (§9) |
| Serving | `agm serve` | **the static tree (§5)** behind any web server, object store or CDN; any load balancer or proxy in front of `agm serve` (§6) |
| TLS | own CA, or a provided intermediate (§7) | certificates exported for any TLS terminator; or the PKI issues them directly |
| DNS | `--print-dns` snippets for any DNS server | a built-in responder only on request (decision 26) |
| Monitoring | — | `/.agm/health`, Prometheus `/.agm/metrics` (§6) |
| git browsing | — | cgit or gitweb on the bare repositories, instead of `agm`'s own viewer (decision 26, DESIGN §8.1) |

## 5. Full static serving

### 5.1 The static tree

`agm static --to DIR` writes what `agm serve` would answer as plain files. It runs on the site, or on the server from a replica (§8).

```
DIR/
  current -> g000042        switched last, atomically; current.txt too, for targets without symlinks
  pool/<hh>/<hex>           each blob once, by hash; the generations hard-link into it
  g000042/
    .agm/generation.json    static-tree/1: generation, the live root and overlay of each repository
    .agm/hosts.txt          the host names served
    .agm/holes.txt          <host>/<path> of each hole: answered 410
    .agm/types.txt          <host>/<path> <content-type>, where a node attribute sets it
    .agm/blobs.txt          the hashes the generation links: what pool GC keeps
    <host>/<path>           the files, hard links into pool/
    <host>/<dir>/.agm-index the `.` entry of a directory URL (a path ending in /)
  g000041/                  kept while a retained root needs it: the apt grace period, downloads in flight
```

- **Disk:**
  - Each distinct blob is stored once, in `pool/`.
  - `--link copy` handles other file systems: each file is copied with `std::fs::copy`, which clones the blocks where the file system can (btrfs, XFS).
  - `--keep N` (default 2) keeps the newest generations; older ones go, and so do the pool files only they linked.
  - *Not yet:* the pool linking to the store's own large files, so they take no second copy.
  - A generation shares the unchanged files of the one before it.
- **Filtered paths** (the cargo and PyPI indexes) hold only the overlay files, never the raw upstream index, as `agm serve` answers them.
- **Hidden names:** `.agm`-prefixed names are never served (protocol §3.3). The web server configuration denies them, so `.agm/` and `.agm-index` are safe to keep in the tree.
- **The tree is read-only for the web server.** Because files are hard links into `pool/`, a write through the web server would corrupt the pool.

### 5.2 Serving it

- **`agm static web-config --nginx --to DIR --certs DIR [--listen ADDR]`** prints one example configuration, for nginx's `http` block (built in A17):
  - one server block per host name, and a default server that refuses the handshake for any other name (`agm serve` issues a certificate for any name and answers `404`; nginx has no certificate to show);
  - the `.agm-index` directory index, and `404` for a directory without one;
  - `410` for the listed holes, through a `map` on `$host$uri`;
  - the content types: protocol §12's table written out, since nginx's `mime.types` differs, and an exact location for each file whose node sets one;
  - the certificates of §7: those absent from `--certs` are issued by the site CA, `<host>.pem` and `<host>.key`, the own-mode part of `agm ca export`;
  - the denial of `.agm-` names, reachable only by the index;
  - with `--access-log FILE`, the access log in the `agm_vhost` format, for `agm wishlist --from-log`.
  - **It names one generation**, not `current`: the holes and types it holds belong to that generation's files. After each `agm static` it runs again and `nginx -s reload` is the switch; requests already running finish on the old generation, which `--keep` keeps.
  - *Not yet:* the cache headers of §6, which wait with them (DESIGN §11.3, "When a deployment asks"). The file sets `map_hash_bucket_size`, which an `http` block setting it too would duplicate.
- **Other web servers** (Apache, Caddy, IIS) use the same `.agm/` lists, which are documented. `agm` writes one example, not a generator per server.
- **Object storage or a CDN:**
  - Sync a generation with the infra team's own tool (`rclone`, `s5cmd`, …), then switch the pointer their proxy reads.
  - `agm` needs no S3 client for this.
- **Equivalence:** a test checks that for every path, `agm serve` and nginx over the static tree answer the same status, bytes and content type. The exceptions are the dynamic endpoints of §5.3, and names the site does not serve (above).

### 5.3 What stays dynamic

| Endpoint | Without `agm serve` |
|---|---|
| git smart HTTP | `git http-backend` through the web server's CGI, on the bare repositories, which `agm` keeps as real repositories. Or fully static: dumb HTTP (`git update-server-info` at activation), slower to clone, plus `bundle-uri` bundles as plain files |
| git web viewer | cgit or gitweb on the same bare repositories (§4) |
| `raw.githubusercontent.com` | *optional:* written at activation for each mirrored branch and tag tip; otherwise `agm serve` for that host only |
| Git LFS batch API | `agm serve` for `…/info/lfs/objects/batch` only, or an off-the-shelf LFS server. The LFS objects themselves are static files |
| the 404 wishlist | `agm wishlist --from-log FILE [--host NAME]` reads the web server's access log in the common or combined format, the host first (`vhost_combined`, which `web-config --access-log FILE` sets for nginx) or given by `--host`, and records each `GET` or `HEAD` answered `404` as `agm serve` does. Holes are not carried to the blocked log |
| certificates on demand by SNI | exported certificates (§7) |

`agm serve` stays the default server: no copy of anything, `410` and hash `ETag`s natively, the dynamic endpoints included. It is one consumer of the same content, no longer the only one.

## 6. Off-the-shelf in front of `agm serve`

- **Layer-4 load balancer, TLS passed through** (HAProxy `mode tcp`, F5 FastL4, keepalived/LVS): works today, apart from a health check. **Recommended default.**
- **Layer-7 proxy terminating TLS:** loads the exported certificates (§7). `agm serve --listen-plain ADDR --trusted-proxy ADDR` answers it without TLS, on an internal address, and logs the client address from `Forwarded` / `X-Forwarded-For`.
- **Caching proxy:** `agm serve` and the generated configuration send `Cache-Control`.
  - Files a source declares versioned (crate files, wheels, `.deb` files, toolchain archives) get a long `max-age` with `immutable`.
  - Everything else gets `no-cache`, with the hash as `ETag`, so a revalidation costs a `304`.
  - `410` gets a short `max-age`, so a filled hole shows up.
- **For all of them:**
  - `GET /.agm/health` answers `200` once a view is loaded and `503` before; with `?ready`, `503` while an update is being applied.
  - `GET /.agm/metrics` gives Prometheus text: requests by status, bytes, the age of the live snapshots, the update `seq`, and the holes.
  - `--print-dns` with the load balancer's address, or several addresses.
- **Artifact managers** (Artifactory, Nexus) can use `agm serve` or the static tree as the upstream of a remote repository. This needs nothing from `agm`, but clients then point at the artifact manager and the mirror is no longer transparent.

## 7. TLS: an issuing CA and its chain

Whatever serves always presents a leaf from an **issuing CA**, with the chain above it, root excluded.

```
ca/issuer.pem  ca/issuer.key   the issuing CA; the only CA key a server loads
ca/chain.pem                   the certificates above it, root excluded; empty when the issuer is the root
ca/root.pem                    own mode only: the root clients install
```

### Own mode (the small shape's default)

- `agm init` makes the root, and the root is the issuer, as today.
- **The server provides the CA:** plain HTTP on port 80 answers `/.agm/ca.pem`, `/.agm/trust-setup.txt` and the per-tool snippets under every served name, and redirects everything else to HTTPS.
  - That download is unauthenticated, which is acceptable on an offline network.
  - `agm init`, `agm status` and `trust-setup.txt` all show the root's SHA-256 fingerprint for an out-of-band comparison.
- **Optional:** `agm ca split` makes an issuing intermediate, so the root key can leave the machine.

### Provided mode

- **The key stays on the server:** `agm ca request` generates it and writes a PKCS#10 request for a CA certificate with `pathlen:0` and name constraints permitting the served domains, whose list it prints.
- **Or the key comes from the PKI:** `agm ca install --key`, when the PKI generates keys itself.
- **`agm ca install --cert … --chain … [--root …]`** checks, before switching:
  - the certificate matches the key, is a CA, may sign certificates, and is valid now;
  - the chain links up to the root;
  - every served domain is permitted by the name constraints of every certificate in the chain.
  - An unconstrained intermediate is accepted with a warning: `agm` still issues only for served domains, but that limit then rests on the server alone.
- **Leaves** last at most 30 days, and never past the issuer's `notAfter`.
- **Warnings:** `agm status` warns 30 days before the issuer expires, and when a newly mirrored domain lies outside the constraints; that domain gets no certificate until a widened intermediate is installed.

### Both modes

- `agm ca export --to DIR` writes a certificate and key per served host name, with the chain, for a TLS terminator, a web server over the static tree, or an artifact manager. In own mode, `agm static web-config --certs DIR` already does this for the names of a static tree (§5.2).
- It runs again after an update that adds host names, or before the leaves expire.
- In provided mode the PKI may instead issue those certificates directly, from the printed domain list; `agm` is then out of TLS entirely.

## 8. From the site to the server

### On one machine

`agm site run --watch <landing> --listen …` is one process that owns the store. After each import or activation it swaps the served view, and with `--static DIR` it also writes the next generation. Requests already running finish on the old view.

This removes the restart and the lock conflict without a second copy. A separate `agm serve` keeps today's rule: stop it, import, start it.

### On separate machines

The site feeds the server a signed replica, which the server checks and applies. It then serves it with `agm serve`, or writes a static tree for another server.

```
replica.json        replica/1: seq, created, and per repository: live root,
                    retained roots, overlay root, missing set (a blob hash)
replica.json.sig    Ed25519 signature by the site's replica key (through ring)
objects/<hh>/<hex>  the blobs the server lacks
```

- **`agm-site publish --to DIR [--since SEQ]`** writes the document, its signature, and the objects the server lacks.
- **`agm-serve replicate --from DIR [--static DIR]`** applies it:
  1. Checks the signature against the key pinned when the server was set up, and that `seq` only increases.
  2. Copies the objects it lacks, checking their hashes. Every blob is authenticated by being reachable from a root in the signed document, as in volumes (protocol §5.2), and an interrupted run resumes.
  3. Swaps the view, or writes the next static generation.
  4. Removes what no listed root reaches.
- **Transport:** a directory carried by any copy tool, or over a diode, so the direction of connections between the machines does not matter. Any number of servers can apply the same replica.
- **The key:** a replica signature is checked on arrival inside the offline network, so it is not exposed to quantum forgery years later. The format names its algorithm, so ML-DSA can replace Ed25519.

**Rejected:** a network file system under redb (not safe), and the server importing volumes itself. That one works today, but it puts the import code and the trust decisions on the server.

## 9. Object storage

- **Static content in a bucket:**
  - Sync the static tree with the infra team's tool (§5.2).
  - Nothing in `agm` is needed, and this comes first.
- **The store's large blobs in a bucket:** later, only if the store itself must live there.
  - **Fit:** the store is content-addressed, so a blob never changes, which is object storage's model.
  - **What moves:** only `objects/` (blobs of 3 KiB and more: the packages, toolchains, bundles, tree nodes and the larger index files). The redb database and the small blobs stay local.
  - **Containment:** only `store.rs` and `backup.rs` touch `objects/`, so a `BlobBackend` trait with a local and an S3 implementation covers it.
  - **Access:** the site writes and the server only reads, through bucket policies; object lock is free, since keys never need overwriting.
  - **Replica size:** a bucket shared by site and servers shrinks the replica to the small part.
  - **Serving:** the server streams from the bucket. Presigned redirects are off by default, since they would show clients a host that is not mirrored.
  - **Client:** a minimal SigV4 signer over the existing HTTP client, rather than `aws-sdk-s3`.

## 10. Capacity

*The load is an estimate; the server's side was measured on 2026-12-11 (task R22, below).*

- **Load:** about 1,000 developers with CI and cold caches. That is roughly 1.5 TB and 1.5 million requests a day, peaking around 200 requests and 210 MB/s (1.7 Gbit/s).
- **One server carries it** with 8–16 cores, 32–64 GB of RAM, NVMe and 10 Gbit/s; the link is the limit, not the CPU. The same holds for nginx over the static tree.
- **The exception is git at CI scale (phase 5):** packing a large repository costs seconds to minutes of CPU. Shallow clones, bitmaps and `bundle-uri` come first.
- **Measured (R22):** `agm serve`'s own stack on 2 of 4 Haswell cores (the client on the other 2, over localhost, data in the page cache), 50,000 small files and a 256 MiB blob: **37,000 small-file requests a second** (11,000 without the node cache), **1.8 GB/s** (14 Gbit/s) for the large blob over 4 connections, and **1,200 TLS handshakes a second**. That is about 180 times the estimated request peak and 8 times its bandwidth, on two cores. Disk reads and a real network are not in these figures.
- **A second server is for availability, not speed.** An outage stops every build. Servers are stateless replicas (§8), so a second one costs a machine.

## 11. Role binaries

*Superseded in form by decision 25: the roles below become Cargo features of one binary (`--no-default-features --features serve`), with the same guarantee of what each build links. They are built when a deployment asks (decision 24). The table still says what each role runs and must not link.*

| Binary | Commands | Must not link |
|---|---|---|
| `agm-online` | `sync`, `plan`, `export`, `statement add`, `gc`/`verify --online`, `copy`, `iso` | signing secret keys are never loaded |
| `agm-sign` | `keygen`, `sign`, `cosign`, `statement sign`, `bootstrap` (and `rebuild` later) | any network client |
| `agm-site` | `init`, `trust`, `ca`, `import`, `status`, `holes`, `activate`, `gc`, `verify`, `backup`, `static`, `publish`, `site run`, `wishlist`, `check`, `copy`, `join`, `self-update` | the HTTP client, source adapters, the planner, archive writers, signing |
| `agm-serve` | `serve`, `replicate`, `static`, `ca request`/`install`/`export`, `self-update` | rPGP, the HTTP client, archive code |
| `agm` | everything: the small shape's one binary | — |

- **Code layout:** the command code moves from `src/` into role crates, so that Cargo enforces what each binary links.
- **CI:** asserts each binary's dependency list and runs `cargo deny` per binary.
- **Bootstrap and updates:** `bootstrap/` carries every binary under one signed `SHA256SUMS`, and `self-update` replaces a binary with the file for its own role.
- **With static serving,** a server machine may run no `agm` daemon at all: `agm-serve replicate --static` runs from a timer and holds no listening socket.

## 12. Plan

| Step | What | Size | Now (DESIGN §11.3) |
|---|---|---|---|
| 1 | R21 (decoded-node cache, binary search) and R22 (benchmark) | small | done |
| 2 | `agm static`: the tree, the pool, generations, `.agm/` lists, the nginx example, `wishlist --from-log`, the equivalence test | medium | phase 2a, with the cargo index as its first large consumer |
| 3 | `agm site run` with view swaps and `--static`; health, metrics and `Cache-Control` | small | when a deployment asks (decision 24): until then, stop `agm serve` around an import, or serve the static tree |
| 4 | Issuing CA and chain, own and provided modes, `agm ca export`, the port-80 CA endpoint | medium | when a deployment asks (decision 24) |
| 5 | Role builds and dependency assertions in CI | medium | when a deployment asks, as Cargo features (decision 25) |
| 6 | `replica/1`: `publish` and `replicate` (to a store or a static tree); `--listen-plain`, `--trusted-proxy` | medium | when a deployment separates site and server |
| 7 | `agm cosign --signature FILE` | small | on request (HSM) |
| 8 | The store's large blobs on object storage | medium | on request |
| 9 | git: cgit or gitweb instead of `agm`'s own viewer; dumb HTTP and `bundle-uri` | — | phase 5 |
| later | `dir` source; `agm ca split` | small | on request |

## 13. Decisions

**Decided (2026-12-11):**
- The principle (§1), recorded as DESIGN §12 decision 22.
- One server per site, a second optional.
- The two deployment shapes of §2: separate machines in the larger one, for separating roles and access.

**Unknown, so every option is supported rather than chosen:**
- PKI: request or provided key; constrained or unconstrained intermediate.
- Whether the infra team runs `agm serve` behind its load balancer, or its own web server over the static tree.
- Whether there is object storage, and of which kind.
- Whether there is a standby server.
- Whether the media station is its own machine.
- How CI caches.
- How large the git repositories are.
