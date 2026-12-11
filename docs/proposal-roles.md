# Proposal: one binary per role, two CA modes, one server

*Status: proposed 2026-12-11, revised the same day with the operator's answers (§8). Not decided. It would change DESIGN §2 ("One binary, `agm`, is used on both sides") and §5.1–§5.3.*

## 1. The question

`agm` is one binary with every command. A real deployment can spread the roles over different machines:

| Role | Where | Does |
|---|---|---|
| **Fetch** | internet-connected | `sync`, `plan`, `export`, `gc`/`verify --online`, `statement add` |
| **Sign** | no internet (split layout, protocol §9.5) | `keygen`, `sign`, `cosign`, `statement sign`, `bootstrap`; later, rebuilding a release from raw inputs |
| **Media station** | where media enter, beside the scanner | `copy`, `join`, `iso`; checking a volume |
| **Site** | offline | `init`, `trust`, `import` (`--watch`), `status`, `holes`, `activate`, `gc`, `verify`, `backup` |
| **Server** | offline, near the clients; **one per site** | `serve` |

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
| 1 | `agm site run`, with the served view swapped after imports; `serve` re-reading live roots | small | before phase 2: the small shape needs it today |
| 2 | Issuing CA and chain in `serve`; leaf validity capped at the issuer's; own mode's `/.agm/` HTTP endpoint and fingerprint check; provided mode's `agm ca request`/`install`, with the name-constraint checks; expiry and new-domain warnings | medium | before phase 2: phase 2 adds crates.io and its index domains, which provided mode must cover |
| 3 | Role crates and binaries, `agm check`, per-binary dependency assertions in CI, role-aware `bootstrap` and `self-update` | medium | before phase 2: phase 2 adds the planner and the cargo adapter, which `agm-site` and `agm-serve` must not link, and moving them later costs more |
| 4 | `replica/1`: `publish` and `replicate` | medium | only once a larger deployment puts the server on its own machine |
| later | Own mode's `agm ca split` and `export-root` | small | on request |

## 8. Decisions and open questions

**Decided by the operator (2026-12-11):**
- One server per site.
- Small systems: everything on one offline machine, no organisation root CA; the server provides `agm`'s own CA to clients.
- Larger systems: the server is given an intermediate CA.

**Still open:**
1. In larger systems, is the server a different machine from the site (import) host? If never, step 4 is dropped.
2. In provided mode, does the PKI sign a request (`agm ca request`, the key stays on the server), or does it hand over a key (`agm ca install --key`)? Both are planned; the first is recommended.
3. Will the organisation PKI issue a name-constrained intermediate, and accept re-issuing it when new domains are mirrored? If it only issues unconstrained intermediates, `agm` still refuses to issue outside the served domains, but the guarantee then rests on the server alone.
4. Is the media station a separate machine? If not, `agm check` is a convenience rather than a need.
