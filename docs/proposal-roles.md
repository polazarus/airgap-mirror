# Proposal: one binary per role, two CA modes, one server

*Status: proposed 2026-12-11, revised the same day with the operator's answers (§8) a capacity estimate (§9), off-the-shelf serving (§11), and object storage (§12). Not decided. It would change DESIGN §2 ("One binary, `agm`, is used on both sides") and §5.1–§5.3.*

## 1. The question

`agm` is one binary with every command. A real deployment can spread the roles over different machines:

| Role | Where | Does |
|---|---|---|
| **Fetch** | internet-connected | `sync`, `plan`, `export`, `gc`/`verify --online`, `statement add` |
| **Sign** | no internet (split layout, protocol §9.5) | `keygen`, `sign`, `cosign`, `statement sign`, `bootstrap`; later, rebuilding a release from raw inputs |
| **Media station** | where media enter, beside the scanner | `copy`, `join`, `iso`; checking a volume |
| **Site** | offline | `init`, `trust`, `import` (`--watch`), `status`, `holes`, `activate`, `gc`, `verify`, `backup` |
| **Server** | offline, near the clients; one per site, a second for availability (§9) | `serve` |

Two deployment shapes are expected:

- **Small:** everything offline is one machine (site, server, often the media station), with no organisation PKI. `agm` is its own CA, and the server hands that CA to clients.
- **Larger:** the organisation's PKI gives the server an intermediate CA. Clients already trust the organisation's root and need no setup. The server may be a different machine from the site (§6).

The challenge: is one binary still the right unit?

## 2. What the code shows today

Measured on the phase 1 code (2026-12-11):

1. **Every role carries every role's code.**
   - The binary links 259 crates.
   - `agm-sign` alone brings 203 of them: rPGP with ML-DSA, SLH-DSA and RSA.
   - `agm-serve` needs 111. The server also gets the HTTP client, the archive writers, the signing code and, from phase 2 on, every source adapter and the planner.
   - In an accredited network each binary is approved per host, and the daemon every client can reach is the largest binary of all.
2. **The CA model fits only the small shape.**
   - `agm serve` loads `ca/ca.key`, the root that `agm init` made, and issues a leaf per SNI name on the fly (`src/site.rs`, `CertResolver`).
   - It sends **the leaf alone** (`agm-serve` `certified_key`). Under an organisation intermediate, that chain fails: clients hold the organisation's root, not the intermediate.
   - Nothing imports a provided CA, sends a chain, checks name constraints against the served domains, or caps a leaf's validity at its issuer's.
   - Clients get the CA only from `ca/ca.pem` and `trust-setup.sh`, copied by hand.
3. **Import and serve share one store, opened by one process at a time.**
   - The store is a redb database. redb holds an exclusive lock per process (`DatabaseAlreadyOpen`), and `agm serve` keeps it open for its lifetime.
   - `serve` reads the live roots once, at start (`site::open_site`).
   - On one machine, a new import is not served until `serve` restarts, and the import may fail to open the store while `serve` runs.
   - On two machines it cannot work without a network file system, and redb over NFS is not safe.

Points 2 and 3 matter even in the small shape.

## 3. What one binary does well, and should keep

- **One thing to check at bootstrap,** and one version everywhere.
- **The small shape** is one machine, and there one binary is simplest.
- **Tests:** they drive every role in one process (`src/e2e.rs`).

Versions are not the real constraint: every format crossing a gap carries its version (`volume/1`, `trust-policy/1`, …), so mixed versions are detected.

**Verdict:**
- The single source tree and the shared crates are right.
- The single *deployment unit* is right for the small shape, and wrong for the larger one, where the fetch, sign, site and server hosts each want only their own code.
- Splitting binaries does not fix points 2 and 3; §5 and §6 do.

## 4. Proposal A: role binaries, `agm` kept for the small shape

| Binary | Commands | Must not link |
|---|---|---|
| `agm-online` | `sync`, `plan`, `export`, `statement add`, `gc`/`verify --online`, `copy`, `iso` | signing secret keys are never loaded |
| `agm-sign` | `keygen`, `sign`, `cosign`, `statement sign`, `bootstrap` (and `rebuild`, protocol §9.5, later) | any network client |
| `agm-site` | `init`, `trust`, `import` (`--watch`), `status`, `holes`, `activate`, `gc`, `verify`, `backup`, `publish` (§6), `self-update`, `copy`, `join`, `check` | the HTTP client, source adapters, the planner, archive writers, signing |
| `agm-serve` | `serve`, `ca` (§5), `replicate` (§6), `self-update` | rPGP, the HTTP client, the archive code |
| `agm` | everything, as today: the small shape's one binary | — |

- **Code layout:** the command code moves from `src/` into role crates (`agm-cli-online`, `agm-cli-sign`, `agm-cli-site`, `agm-cli-serve`). Each binary is then a thin package over one of them, and `agm` is a thin package over all four. Separate packages make Cargo enforce what each binary links, with no feature flags to get right.
- **CI:** assert each binary's dependency list. For example, `cargo tree -p agm-serve` must not contain `pgp`, `hyper` with `client`, `zip` or any `agm-src-*`. Run `cargo deny` per binary.
- **`agm check <volume>`** (new): verify a volume's signatures and hashes without a store, for a separate media station or scanner.
- **Bootstrap and updates:**
  - `bootstrap/` carries `agm-<role>-<arch>-<os>` and `agm-<arch>-<os>`, all in one signed `SHA256SUMS`.
  - `self-update` replaces the running binary with the file for its own role.

## 5. Proposal B: an issuing CA and its chain, in two modes

The server always issues leaves from an **issuing CA** and sends **its chain**: the leaf, then every certificate from the issuer up to the root, root excluded. What differs between the modes is where the issuing CA comes from.

```
ca/issuer.pem   the issuing CA certificate
ca/issuer.key   its private key (mode 0600); the only key serve loads
ca/chain.pem    the certificates above the issuer, root excluded; empty when the issuer is the root
ca/root.pem     own mode only: the root clients install
```

### Own mode (small shape): `agm init`

- As today, `agm init` makes the root, and it also issues the leaves (`issuer` = root, empty chain). No PKI, so nothing to enrol.
- **The server provides the CA.** Besides HTTPS, `agm serve` answers plain HTTP on port 80 for exactly the files a client needs to trust it, at `/.agm/ca.pem`, `/.agm/trust-setup.sh` and the per-tool snippets, under every served name. Every other HTTP request is redirected to HTTPS.
  - A client fetches the CA before it can trust anything, so this download is unauthenticated: accepted on an offline network.
  - `agm init` and `agm status` print the root's SHA-256 fingerprint. `trust-setup.sh` prints it too and checks the file it installs, so an operator can compare it out of band.
- **Optional hardening:** `agm ca split` (one-time) turns an own-mode site into a root plus an issuing intermediate. The root key can then leave the machine (`agm ca export-root`, then delete), so a compromised server can only mint until the intermediate expires.
  - Useful, not required: on one machine without a PKI, the simple default stays.

### Provided mode (larger shape): an intermediate from the organisation PKI

- **`agm ca request --subject …`:**
  - Generates the issuing key on the server. The key never leaves it.
  - Writes a PKCS#10 request asking for `basicConstraints CA:true, pathlen:0`, `keyUsage keyCertSign`, and `nameConstraints` permitting the served domains.
  - Prints those domains for the PKI officers, taken from the subscribed repositories' trees and, before the first import, from the config.
- **`agm ca install --cert issuer.pem --chain chain.pem [--root root.pem]`** checks, before switching:
  - the certificate matches the key, is a CA, may sign certificates, and is valid now;
  - the chain links issuer to root, and to `--root` if given;
  - every served domain is permitted by the name constraints of the issuer and of every certificate above it. A domain outside them is reported and gets no certificate.
- **Organisations that generate the key themselves:** `agm ca install --key` instead of `request`.
- **Leaf validity:** at most the issuer's `notAfter`, and at most the current 30 days. Today `agm-pki` does not cap it at the issuer's.
- **Renewal:**
  - `agm status` warns from 30 days before the issuer expires.
  - `agm ca request --renew` makes a new key and request, and the old issuer serves until the new one is installed.
- **New domains:** a new repository can add a domain that the constraints do not permit. Activation reports it (`agm status`, and the activation output) and points to `agm ca request` for a widened intermediate. The domain is served only once it is permitted; until then its names get no certificate, rather than one that clients would reject.
- **Clients:** nothing to install. The HTTP endpoint for `/.agm/ca.pem` is off in this mode.

### Both modes

- `serve` loads only `issuer.key`, never a root key unless the root is the issuer (own mode, before any `split`).
- The issued leaves stay in memory, as today, keyed by name.
- **Check before deciding:** clients must enforce name constraints on an intermediate. OpenSSL, Go, rustls/webpki and current Java do; old embedded clients may not. In provided mode the PKI's policy decides; `agm` only refuses to issue outside them.

## 6. Proposal C: the store, for one server

### Server on the site machine (both shapes, the usual case)

- **One process owns the store:** `agm site run --watch <landing> --listen …` imports and serves, and swaps the served view after each import or activation. Requests already running finish on the old view.
- This removes the restart and the lock conflict, without a second copy of the store on disk.
- `agm serve` alone stays, for a site that imports by hand, with today's rule: stop it, import, start it. Letting a separate `agm import` reach a running `serve` would need the two processes to hand the database over, which `site run` makes unnecessary.

### Server on its own machine (larger shape, if it happens)

There is still one server, so no cascading and no multi-host fan-out. The site master feeds it a read-only replica:

```
replica.json        replica/1: seq, created, and per repository: live root,
                    retained roots, overlay root, missing set (a blob hash)
replica.json.sig    Ed25519 signature by the site's replica key
objects/<hh>/<hex>  blobs, by hash
```

- **`agm-site publish --to DIR [--since SEQ]`** writes the document, its signature, and the objects the server lacks.
- **`agm-serve replicate --from DIR`** has three steps:
  1. Checks the signature against the key pinned when the server was set up, and that `seq` only increases.
  2. Copies the objects it lacks, checking their hashes. Every blob is authenticated by being reachable from a root in the signed document, as in volumes (protocol §5.2). An interrupted run resumes.
  3. Swaps the served view, then removes what nothing listed reaches.
- **Transport:** a directory carried by any copy tool, or over a diode, so the direction of connections between the two machines does not matter.
- **The key:** Ed25519, through `ring`, already linked for TLS, so the server gains no OpenPGP stack. A signature checked on arrival inside the offline network is not exposed to quantum forgery years later; the format names its algorithm, so ML-DSA can replace it.
- **Holes:** they replicate as the missing set, and still answer `410 Gone`.

### Rejected

- **A network file system:** redb's lock and memory mapping are not safe over NFS or SMB.
- **The server importing the volumes itself:** this already works, but it puts the import code (rPGP) and the trust decisions on the server. It remains possible; it is not the recommendation.

## 7. Plan, if accepted

| Step | What | Size | When |
|---|---|---|---|
| 0 | Benchmark `agm serve`: requests a second for small index files, MB/s for large blobs, handshakes a second; and the decoded-node cache DESIGN §5.3 promises | small | first: §9 rests on estimates |
| 1 | `agm site run`, with the served view swapped after imports; `serve` re-reading live roots | small | before phase 2: the small shape needs it today |
| 2 | Issuing CA and chain in `serve`; leaf validity capped at the issuer's; own mode's `/.agm/` HTTP endpoint and fingerprint check; provided mode's `agm ca request`/`install`, with the name-constraint checks; expiry and new-domain warnings | medium | before phase 2: phase 2 adds crates.io and its index domains, which provided mode must cover |
| 3 | Role crates and binaries, `agm check`, per-binary dependency assertions in CI, role-aware `bootstrap` and `self-update` | medium | before phase 2: phase 2 adds the planner and the cargo adapter, which `agm-site` and `agm-serve` must not link, and moving them later costs more |
| 4 | `replica/1`: `publish` and `replicate`, applied by any number of servers; `--print-dns` with several addresses | medium | needed by the larger shape (§8); after phase 2 at the latest |
| later | Own mode's `agm ca split` and `export-root` | small | on request |

## 8. Decisions

From the operator, 2026-12-11:

- **Larger systems put the server on its own machine,** to separate roles and access. The replica of §6 is therefore needed for them (step 4 of §7 is no longer optional).
- **Small systems:** everything on one offline machine, no organisation root CA; the server provides `agm`'s own CA to clients.
- **Provided mode accepts both:** a request signed by the PKI (`agm ca request`, the key stays on the server, recommended) and a key handed over (`agm ca install --key`).
- **Name constraints:** both are accepted. A constrained intermediate is checked against the served domains; an unconstrained one is accepted with a warning, and `agm` still issues only for served domains.
- **The media station** may be a separate machine or the site itself; `agm check` serves the first case.
- **Servers:** one per site was the first answer; §9 asks whether performance calls for more.

## 9. Capacity: one server for 1,000 developers?

*Estimates, not measurements: no load generator is installed on the development machine, and `agm serve` has not been benchmarked. Step 0 of §7 measures it.*

### 9.1 Load

Assumptions for 1,000 developers with continuous integration, during 10 working hours:

| Source of load | Requests | Bytes |
|---|---|---|
| Developers, warm caches: index lookups, a few new packages, `apt update` | small | small |
| A Rust release every 6 weeks: half the developers update within the hour, about 150 MB each | — | 75 GB in an hour, about 21 MB/s |
| CI, the dominant load: 5,000 jobs a day with cold caches, each about 300 index requests and 300 MB of crates, wheels, packages and toolchains | 1.5 million a day | 1.5 TB a day |

That averages about 42 requests and 42 MB a second, with peaks about five times higher: **about 200 requests a second and about 210 MB/s (1.7 Gbit/s).**

### 9.2 What one server does

- **Bytes:** TLS through rustls, AES-GCM with AES-NI, runs at about 1–3 GB/s per core. The peak takes about one core, so **the network link is the limit.** A 1 Gbit/s port saturates at about 110 MB/s, below the peak; a 10 Gbit/s port has about 5× headroom.
- **Requests:** 200 a second is far below what hyper and rustls handle; even without the node cache, the work per request is microseconds.
  - DESIGN §5.3 promises cached tree nodes and binary searches, but the code reads and decodes each node from redb and scans it linearly. That is a gap to fix (`docs/tasks.md`), not a reason for more servers.
- **Handshakes:** ECDSA P-256 leaves; thousands of handshakes a second per core. HTTP/2 and keep-alive make handshakes rare per request.
- **Disk:** the hot set (indexes, popular packages, the current toolchain) fits in RAM. NVMe serves the rest; a spinning disk would be the bottleneck under CI's cold reads.
- **git (phase 6) is the exception:** a clone makes the server build a pack, which costs seconds to minutes of CPU for a large repository. A hundred CI jobs cloning at once would saturate a server. The remedies are git's own: reachability bitmaps, shallow or partial clones in CI, and `bundle-uri`, where pre-built bundles are served as plain blobs, which `agm` already stores (`git/<hh>/<h12>-<repo>.bundle`).

**Sizing for 1,000 developers:** 8–16 cores, 32–64 GB of RAM, NVMe, 10 Gbit/s. This should carry the load with several times headroom, provided CI keeps its caches where it can.

### 9.3 So: more servers for performance? No. For availability, yes.

- **Performance:** one server is enough, if the network and disk are sized as above. Only git at CI scale, in phase 6, may need more, and git's bitmaps, shallow clones and bundles come first.
- **Availability:** one server is a single point of failure for every build. An hour's outage costs 1,000 developer-hours, and updating the server stops everyone. That is the reason for a second server, and it is cheap in this design:
  - **Servers are stateless replicas** (§6). Any number can apply the same `replica.json`; a second server costs a machine and nothing else.
  - **What stays per server:** the issuing key (one intermediate per server in provided mode; in own mode the root issues for both), the cache of leaves, and the 404 logs. The site collects the logs into the wishlist.
  - **Failover:** a shared address moved by VRRP (keepalived) for active/standby, or DNS listing both addresses for active/active. `agm serve --print-dns` would accept several `--address` values.
- **Locality:** several buildings or sites behind slow links want a server each. That is the same replica mechanism, one target per location.

**Recommendation:** design the server as a stateless replica that can run more than once, and deploy one server, plus a standby where outages are costly. Add servers for locality or for git-heavy CI, not for package traffic.

## 10. Open questions

1. Is the cost of an outage high enough to warrant the standby from the start?
2. Is CI configured to keep caches? Without them, CI is nearly all the traffic, and the link sizing above depends on it.
3. How large are the git repositories to mirror, and does CI clone them in full? This decides whether phase 6 needs more than one server.
4. Does the infra team require an approved web server on port 443, or only a load balancer in front? This decides between §11.2 and §11.3.

## 11. Off-the-shelf components for the infra team

In larger systems the infra team runs the server. Their usual tools are load balancers (HAProxy, F5, keepalived), reverse proxies and caches (nginx, Varnish), monitoring (Prometheus), and sometimes an approved web server they must use on port 443. Three patterns, from least to most change:

### 11.1 What `agm serve` lacks for them today

- **Health:** no endpoint a load balancer or monitor can probe.
- **Metrics:** none.
- **Plain HTTP behind a proxy:** none, and no handling of the forwarded client address.
- **Cache headers:** no `Cache-Control`. A cache in front can revalidate (the `ETag` is the blob's hash), but cannot know what never changes.
- **Certificates for a terminating proxy:** the issuing CA issues leaves only inside `serve`, on demand, so a proxy that terminates TLS has nothing to load.
- **The store is not a file tree:** a blob up to 64 KiB (`DEFAULT_INLINE_MAX`), which includes most index files, lives inside the redb database. A stock web server cannot read it.

### 11.2 Off-the-shelf in front of `agm serve` (recommended)

- **Layer-4 load balancer, TLS passed through** (HAProxy `mode tcp`, F5 FastL4, keepalived/LVS):
  - Works today, apart from health checks; nothing to export, since `agm serve` keeps its certificates.
  - The load balancer routes by address, or by SNI without decrypting.
  - **Recommended default.**
- **Layer-7 proxy terminating TLS** (nginx, HAProxy `mode http`, F5 with TLS profiles):
  - `agm-serve certs --to DIR` writes one certificate and key per served host name, from the issuing CA, with the chain, in the PEM layout these tools load.
  - It runs again after a replica that adds host names or before the leaves expire, and the proxy reloads.
  - In provided mode the PKI can instead issue the proxy's certificates directly, from the domain list `agm ca request` prints; `agm` is then not involved in TLS at all.
  - `agm serve --listen-plain ADDR --trusted-proxy ADDR` answers the proxy without TLS, on an internal address only, and takes the client address from `Forwarded` / `X-Forwarded-For` for its logs.
- **Caching proxy** (nginx `proxy_cache`, Varnish): `agm serve` sends `Cache-Control`.
  - Files a source declares immutable (crate files, wheels, `.deb` files, toolchain archives: their URL names a version) get a long `max-age` with `immutable`.
  - Everything else gets `no-cache`, with the hash as `ETag`, so caches revalidate and get `304`.
  - `410 Gone` (a hole) gets a short `max-age`, so a filled hole shows up.
- **For all three:**
  - `GET /.agm/health`: `200` once a view is loaded, `503` before. With `?ready`, `503` while a replica is being applied.
  - `GET /.agm/metrics`: Prometheus text with requests by status, bytes, the age of the live snapshots, the replica `seq`, and the holes.
  - `--print-dns` with the load balancer's address.
- **Nothing in the protocol changes,** and HTTP/2, `Range`, `If-Range` and `ETag` pass through standard proxies.

### 11.3 Off-the-shelf instead of `agm serve`, for static content

For an infra team that must use an approved web server on port 443, and runs no custom daemon there.

- **`agm-serve replicate --materialize DIR`** writes the live snapshots as a plain file tree, `DIR/<generation>/<host>/<path>`, then switches `DIR/current` (a symlink) atomically.
  - Files of the store are hard-linked when they are on the same file system, so large blobs take no second copy; small ones are written out.
  - Overlay files replace the upstream ones at filtered paths, and the raw upstream index is never written there.
  - Generations are kept for the retained roots, so a download in progress finishes on the files it started.
- **`agm-serve web-config --nginx|--apache`** generates the web server configuration:
  - one virtual host per served name;
  - content types from the node attributes;
  - `410` for each hole, from a generated map;
  - the cache headers of §11.2;
  - the certificates of §11.2.
- **`agm` stays on the server machine,** but only applies replicas and writes files: it holds no listening socket.
- **What is lost against `agm serve`:**
  - `ETag` is the web server's (size and time), not the hash: still correct for revalidation, since the tree switches atomically.
  - The 404 wishlist comes from parsing the web server's access log instead.
  - The Git LFS batch API and the git viewer (phase 6) are `agm` handlers; with this pattern they need `agm serve` behind the web server for those paths only, or are unavailable. git smart HTTP itself works through the web server's CGI with `git http-backend`, since `agm` keeps real bare repositories.
  - A hard-linked file must never be written: the tree is read-only for the web server, or copies are used when the file systems differ.

### 11.4 Off-the-shelf artifact managers (Artifactory, Nexus)

`agm serve` speaks each ecosystem's native protocol (sparse cargo index, PyPI simple, apt), so an artifact manager can use it as the upstream of its remote repositories. Clients then point at the artifact manager instead of the original host names, and the mirror is no longer transparent. This needs nothing from `agm`, and teams that already run one may prefer it.

### 11.5 Plan

| Step | What | Size | When |
|---|---|---|---|
| 5 | §11.2: `/.agm/health` and `/.agm/metrics`, `Cache-Control` per source, `--listen-plain` with `--trusted-proxy`, `agm-serve certs` | small | with step 2 (CA modes), before phase 2 |
| 6 | §11.3: `--materialize` and `web-config` | medium | when an infra team requires its own web server; designed with the replica (step 4) so it is one more target |

## 12. Object storage

On-premises S3-compatible storage (Ceph RGW, MinIO, NetApp StorageGRID, Dell ECS, Garage, …) is what infra teams offer for terabytes. The question is where it fits.

### 12.1 Why it fits

- **The store is content-addressed:** a blob's key is its SHA-256, and a blob never changes once written. That is object storage's model: whole-object `PUT`, no rename, no overwrite, no partial update.
- **Atomic writes:** a `PUT` appears whole or not at all. That replaces today's temporary file and rename, and S3-compatible stores give read-after-write consistency for a single object.
- **The split already exists** (`agm-core` `store.rs`):
  - blobs under 64 KiB live in the redb database: tree nodes, roots, most index files;
  - larger ones are files under `objects/<hh>/<hex>`: the packages, toolchains and bundles, which is nearly all the bytes.
  - Object storage replaces only `objects/`. The database stays on local disk: it is small, it holds the mutable state (histories, live pointers, holes), and its blobs are read on every request.
- **The change is contained:** only `store.rs` and `backup.rs` touch `objects/`. A `BlobBackend` trait (put, open with range, head, list, delete) with a local and an S3 implementation covers it.

### 12.2 Where it helps

| Host | Use | Gain |
|---|---|---|
| Fetch host | the online store's large blobs | it grows for years (DESIGN §4.6 retention): scale-out storage instead of resizing a disk |
| Site master and server | one bucket shared by both: the site writes at import, the server only reads | the replica (§6) carries only the small database part and the signed document, since the large blobs are already in the bucket. A standby server (§9.3) needs no copy of the terabytes, so adding one becomes nearly free |
| Backups | `agm backup --to s3://…` | object lock (WORM) for retention, and no second copy of what never changes |

**Access separation (§8) maps onto bucket policies:**
- the site holds write credentials;
- the servers hold read-only ones;
- no one may delete except `agm gc` on the site.
- **Object lock or versioning:** keys never need overwriting, so turning either on is free. A compromised writer then cannot swap the bytes under an existing key.

### 12.3 How it is served

- **Streamed through the server (default):** the server reads the object with a range request and streams it to the client, as from local disk today. At the peak of §9 (about 210 MB/s) the server moves the bytes twice, from the bucket and to the client: fine on 10–25 Gbit/s.
  - Clients see only the mirrored host names, and the network policy stays simple.
- **Redirect to the object store (optional):** `302` to a presigned URL takes the bytes off the server. But clients must reach the object store's address and trust its certificate, and they see a host name that is not mirrored. That breaks the transparent mirror, and some network policies forbid it. Off by default.
- **Latency:** the first byte from object storage takes milliseconds, not microseconds. This is acceptable for packages, because index lookups stay local: tree nodes and small files are in the database, and R21 caches the decoded nodes.
- **Local cache:** a read-through cache of recently served large blobs on the server's NVMe absorbs a release-day burst (every developer downloading the same toolchain). It is bounded, and keyed by hash, so it never needs invalidating.

### 12.4 What does not fit

- **The redb database on object storage:** it needs a local file system with locks and memory mapping.
- **Serving straight from a bucket** (the §11.3 file tree written to object storage, behind a proxy): there is no hard link, so each path would be a second copy of its blob, and many keys cannot be switched at once.
  - Consistency would rest on upload order: packages first, then indexes, then `Release` last, as apt's by-hash design allows.
  - Possible, but worse than §11.2 with object storage behind `agm serve`.
- **Staging during import:** it stays local, and committing a volume uploads its blobs.

### 12.5 Integrity and operations

- **Hash checks:** an S3 `ETag` is not a SHA-256. `agm` sends `x-amz-checksum-sha256` where the store supports it, and checks by hash on read anyway, as it does on local disk (`agm verify` re-hashes, R7).
- **Garbage collection:** `agm gc` lists the bucket and deletes what no kept root reaches. A bucket lifecycle rule cannot know reachability, so it is not used for that; a lifecycle rule may still clean up incomplete multipart uploads.
- **Large files:** above 5 GiB a blob is uploaded in multipart; parts of up to 2 GiB (§5.8 of the protocol) do not change this.
- **Client library:** a minimal SigV4 signer over the HTTP client `agm` already has (as `rusty-s3` does), rather than `aws-sdk-s3` and its hundreds of crates. `ring` stays the only C dependency.
- **Tests:** an in-process S3-compatible fake built on the existing hyper server. A test against MinIO or Ceph runs where one is available, and is skipped otherwise, like the `xorriso` test.

### 12.6 Plan

| Step | What | Size | When |
|---|---|---|---|
| 7 | `BlobBackend` in `agm-core`; local backend unchanged; S3 backend with streaming reads, range reads and multipart; `agm backup` to a bucket | medium | after R21 (the node cache): object storage latency needs it |
| 8 | Shared bucket for site and server: the replica without large blobs; read-only server credentials; the read-through cache | small, once 4 and 7 exist | with the replica (step 4) |
| later | Presigned redirects; the fetch host on object storage | small | on request |

### 12.7 Questions

1. Which object store does the infra team run, and does it support `x-amz-checksum-sha256` and object lock?
2. Is the server allowed to reach the object store, and is the site? With separate machines for site and server (§8), both need a route to it, write for the site, read for the server.

