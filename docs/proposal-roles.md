# Proposal: one binary per role, and replicas for far serving hosts

*Status: proposed 2026-12-11, not decided. It would change DESIGN §2 ("One binary, `agm`, is used on both sides") and §5.*

## 1. The question

`agm` is one binary with every command. A real deployment has hosts that are far apart, in different networks and security zones:

| Role | Where | Does |
|---|---|---|
| **Fetch** | internet-connected | `sync`, `plan`, `export`, `gc`/`verify --online`, `statement add` |
| **Sign** | no internet (split layout, protocol §9.5) | `keygen`, `sign`, `cosign`, `statement sign`, `bootstrap`; later, rebuilding a release from raw inputs |
| **Media station** | where media enter, beside the scanner | `copy`, `join`, `iso`; checking a volume |
| **Site master** | offline core | `init`, `trust`, `import` (`--watch`), `status`, `holes`, `activate`, `gc`, `verify`, `backup` |
| **Serving host** | offline, near the clients, possibly several, possibly in another zone | `serve` |

The challenge: is one binary still the right unit when these are different machines?

## 2. What the code shows today

Measured on the phase 1 code (2026-12-11):

1. **Every role carries every role's code.**
   - The binary links 259 crates.
   - `agm-sign` alone brings 203 of them: rPGP with ML-DSA, SLH-DSA and RSA.
   - `agm-serve` needs 111. A serving host also gets the HTTP client, the archive writers, the signing code and, from phase 2 on, every source adapter and the planner.
   - For an accredited network, each binary on each host has to be approved. The daemon exposed to every client is then the largest binary of all.
2. **The serving host holds the root CA private key.**
   - `agm serve` loads `ca/ca.key` and issues a leaf per SNI name on the fly (`src/site.rs`, `CertResolver`).
   - Name constraints are optional and off by default.
   - An attacker who takes a serving host gets a CA that every client trusts, for any name.
   - Several serving hosts would each need that key.
3. **Import and serve share one store on one machine.**
   - The store is a redb database. redb holds an exclusive lock per process (`DatabaseAlreadyOpen`), and `agm serve` keeps it open for its lifetime.
   - `serve` reads the live roots once, at start (`site::open_site`).
   - So a serving host cannot be another machine, short of a network file system. redb over NFS is not safe.
   - On one machine, a new import is not served until `serve` restarts, and the import may fail to open the store while `serve` runs.

Points 2 and 3 are problems even for a single host. Point 1 matters as soon as the roles are on separate hosts.

## 3. What one binary does well, and should keep

- **One thing to check at bootstrap,** and one version everywhere.
- **The small case:** one mirror host per LAN is the usual setup (DESIGN §5.2), and there one binary is simplest.
- **Tests:** they drive every role in one process (`src/e2e.rs`).

Versions are not the real constraint: every format crossing a gap carries its version (`volume/1`, `trust-policy/1`, …), so mixed versions are detected.

**Verdict:** the single source tree and the shared crates are right. The single *deployment unit* is not, once roles are on different hosts. Splitting the binaries alone also fixes nothing about points 2 and 3, which need their own changes (§5, §6).

## 4. Proposal A: role binaries, plus `agm` for the small case

| Binary | Commands | Must not link |
|---|---|---|
| `agm-online` | `sync`, `plan`, `export`, `statement add`, `gc`/`verify --online`, `copy`, `iso` | signing secret keys are never loaded |
| `agm-sign` | `keygen`, `sign`, `cosign`, `statement sign`, `bootstrap` (and `rebuild`, protocol §9.5, later) | any network client |
| `agm-site` | `init`, `trust`, `import` (`--watch`), `status`, `holes`, `activate`, `gc`, `verify`, `backup`, `publish` (§6), `self-update`, `copy`, `join`, `check` | the HTTP client, source adapters, the planner, archive writers, signing |
| `agm-serve` | `serve`, `replicate` (§6), `self-update` | rPGP, the HTTP client, the archive code, the CA root key |
| `agm` | everything, as today | — |

- **Code layout:** the command code moves from `src/` into role crates (`agm-cli-online`, `agm-cli-sign`, `agm-cli-site`, `agm-cli-serve`). Each binary is then a thin package over one of them, and `agm` is a thin package over all four. Separate packages make Cargo enforce what each binary links, with no feature flags to get right.
- **CI:** assert each binary's dependency list. For example, `cargo tree -p agm-serve` must not contain `pgp`, `hyper` with `client`, `zip` or any `agm-src-*`. Run `cargo deny` per binary.
- **`agm check <volume>`** (new, in `agm-site`): verify a volume's signatures and hashes without a store, for the media station and the scanner.
- **Bootstrap and updates:**
  - `bootstrap/` carries `agm-<role>-<arch>-<os>` and `agm-<arch>-<os>`, all in one signed `SHA256SUMS`.
  - `self-update` replaces the running binary with the file for its own role.
  - The out-of-band hash check stays one line per file.

## 5. Proposal B: no root CA key on serving hosts

- **Root:** the root CA stays on the site master. It is used only to enrol serving hosts and to renew them.
- **Enrolment:**
  - Each serving host generates its own key and sends a request to the site master: `agm-serve enrol`, then `agm-site enrol <request>`.
  - It receives an intermediate CA with a critical `nameConstraints` extension, permitting only the mirrored domains. The intermediate lives about 90 days and is renewed through the replica channel (§6).
  - The serving host keeps issuing leaves on demand, as today, but from the intermediate.
- **Compromise:** a stolen serving host can then only mint certificates for names it already serves, until its intermediate expires.
- **Clients** trust only the root, as today, so they see no change.
- **Check before deciding:** every client stack must enforce name constraints on intermediates. OpenSSL, Go, rustls/webpki and current Java do; old embedded clients may not.
- **Single host:** the same split applies there too. `agm init` makes the root and one intermediate, and `serve` loads only the intermediate.

## 6. Proposal C: serving hosts as read-only replicas

A serving host owns its own store and is fed by the site master. It never shares the master's database.

### The replica format

A directory or HTTPS path, so any copy tool, a one-way link or a pull can carry it:

```
replica.json        replica/1: seq, created, and per repository: live root,
                    retained roots, overlay root, missing set (a blob hash)
replica.json.sig    signature by the site's replica key
objects/<hh>/<hex>  blobs, by hash
```

- **What it lists:** `replica.json` names only roots, by hash. Every blob is authenticated by being reachable from a root in a signed `replica.json`, exactly as volumes authenticate structural blobs (protocol §5.2).
- **The key:** Ed25519, through `ring`, already linked for TLS, so `agm-serve` gains no OpenPGP stack.
  - A replica signature is checked on arrival, inside the offline network, so quantum forgery years later does not apply.
  - The format names its algorithm, so ML-DSA can replace Ed25519 when a small implementation is accepted.
- **Ordering:** `seq` only increases, and a replica older than the one applied is refused, the same way an old volume is.

### Commands

- **`agm-site publish --to DIR [--since SEQ]`** writes `replica.json`, its signature, and the objects a target lacks: everything reachable, or only what changed since `SEQ`.
- **`agm-serve replicate --from DIR|URL`** does the update in four steps:
  1. Checks the signature against the site key pinned at enrolment, and the `seq`.
  2. Walks the trees, copying and hashing only the objects it lacks. Since everything is addressed by hash, an interrupted run resumes.
  3. Swaps the served view in memory: requests already running finish on the old view. This is the hot reload that §2 point 3 lacks.
  4. Removes what no listed root reaches any more.
- **Pull mode:** a serving host can expose its own replica at `/.agm-replica/`, so hosts can cascade across sites or zones over HTTPS. Pushing a directory covers zones where the serving host may not open connections inward.
- **Holes:** they replicate as the missing set, and still answer `410 Gone`.
- **Renewal:** the enrolment renewal (§5) travels in the same channel.

### One host

`agm` keeps a single process that owns the store: `agm site run --watch <landing> --listen …` imports and serves, and swaps the view after each import. This removes the restart and the lock conflict without duplicating the store on disk. A second process never opens the database.

### Rejected

- **A network file system:** redb's lock and memory mapping are not safe over NFS or SMB.
- **Every serving host as a full site importing the volumes:** this already works today, but each host would need the import code (rPGP), the trust state and its own `accept-policy` decisions, and they would drift apart. It remains possible; it is not the recommendation.

## 7. Plan, if accepted

| Step | What | Size | When |
|---|---|---|---|
| 1 | Hot swap of the served view; `agm site run` (import and serve in one process); an intermediate CA with name constraints, with the root out of `serve` | small | before phase 2: fixes §2 points 2 and 3 even for one host |
| 2 | Role crates and binaries, `agm check`, per-binary dependency assertions in CI, role-aware `bootstrap` and `self-update` | medium | before phase 2: phase 2 adds the planner and the cargo adapter, which `agm-site` and `agm-serve` must not link, and moving them later costs more |
| 3 | `replica/1`: `publish`, `replicate`, pull mode, enrolment and renewal | medium | when the first deployment has a serving host apart from the site master; it can wait |

## 8. Questions for the operator

1. Are serving hosts in another zone than the site master? In which direction may connections go between them: push, pull or neither (then directories carried by hand or over a diode)?
2. How many serving hosts, and do they all serve every repository? A replica could carry a subset of repositories per host.
3. Must every client stack accept name-constrained intermediates? Old Java or embedded clients would need checking.
4. Is the media station a separate machine from the site master? If not, `agm check` is a convenience rather than a need.
