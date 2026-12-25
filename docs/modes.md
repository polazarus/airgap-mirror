# Operating modes by security requirement

Status: **draft**. This document helps choose how to run `agm` for a given security level. The mechanisms are specified in [`protocol.md`](protocol.md); the reasons are in [`../DESIGN.md`](../DESIGN.md).

**What is built (2026-12-25):** mode 0, with its options; of split signing, cosigning and quorums are built, the sign hosts' rebuild-and-check is phase 7. Modes 1 and 2 need feedback mode, phase 6 of DESIGN §11.3, which is being built: `agm status` prints state lines and retry repair lines, and `agm export --catch-up` answers them; there are no alternatives repairs, no `report.json` and no lockfile scan yet. Of mode 2, only the wishlist exists: `agm serve --wishlist` records it on the site, and `agm wishlist --from-log` from a web server's access log.

## 1. What a mode decides

Every deployment answers the same questions:

| Question | Options |
|---|---|
| What may leave the air gap? | nothing · paper · a reviewed device |
| What may the online side remember? | per-repository histories only (always) · plus logs of planning runs (never recommended) |
| How is a volume authenticated? | PQ-hybrid signature · plus manual digest · plus several signers |
| What checks files in transit? | nothing · a scanning station (holes allowed) |
| How does content reach the online side? | one internet-connected host · separate fetch and sign hosts |

The modes below combine these choices. Modes 0–2 are cumulative: each includes everything of the ones before it. Mode 3 is an exceptional procedure, usable from any of them.

## 2. Modes

### Mode 0 — One-way (strictest)

**Nothing ever leaves the air gap.**

- **Updates:** channel subscriptions only (protocol §5.6). Releases arrive weekly or monthly with an overlap window, and seeds periodically.
- **Transport:** removable media, or a **hardware data diode** carrying the volumes over a one-way network link (protocol §5.7). Files are sent several times, the receiver settles each volume before applying it, and late copies fill holes.
- **Media travel one way.** A medium that goes back online is an outbound channel, whatever `agm` writes on it. So use write-once optical media (the `iso` profile), or media that never return. The import station mounts media read-only.
- **Online knowledge:** none about any site. Channels and releases are global.
- **Not available:** wishlists, repairs, lockfile scans, catch-ups. A site that misses more than the overlap waits for the next seed.
- **Holes:** stay local. Packages whose dependencies were removed are hidden from cargo's index; PyPI's pages and apt's index still list them, and they fail to install (protocol §4.1, §7.1.1).
- **Sizing:** set `overlap` and the seed interval from the longest expected interruption. Release volumes grow with the overlap.

**Leakage bound:** zero bits per round, provided media travel one way.

### Mode 1 — Paper feedback

**Only handwritten or printed lines leave, and only when needed.**

- **Everything from mode 0,** plus occasional paper:
  - **state lines** (`crates-top5000 41-QK`) for repositories that are behind, answered by a catch-up instead of waiting for a seed;
  - **repair lines** (`crates-top5000 42 7KQ2M9XA A: 118, 4021-4023 /K7`, naming a release or seed transition) to get alternatives for packages whose dependencies were removed, or to retry false positives.
- **Rules:**
  - one sheet per repository, if even the set of repositories a site follows must not travel together;
  - every sheet reviewed by an operator before it leaves, and again online before it is used;
  - online, the paper is used for one planning run, then destroyed.

**Leakage bound:**
- a state line names a snapshot of a shared history: a few bits;
- a repair line names `k` files among `n` delivered: up to `log2(C(n, k))` bits, about 17 bits per file for 100k files. The paper limit is 500 indices, but repairs should be rare and small. Online flags unusual requests.

### Mode 2 — Reviewed report

**A device carries a `report.json` out, after review.**

- **Everything from mode 1,** plus:
  - **wishlist:** URLs that offline users requested and got a 404 on, only for mirrored hosts and public package names;
  - **lockfile scan:** package names and versions from offline projects.
  - **Name filter:** for both, a name is only included if it appears in an upstream index the site holds or in the registry's public name list (protocol §11.2). Unmirrored public packages can be requested; internal package names never leave;
  - **import errors**, for diagnosis.
- **Rules:**
  - **write-once outbound media** (e.g. a CD-R or a WORM USB stick), with the report as the only file;
  - `agm status --review` shows the full content in human-readable form, and an operator approves it;
  - online, strict parsing rejects any unknown field or out-of-range value. Nothing is stored after planning.
- **Effect on other sites:** wishes are added to shared repositories, so every subscriber receives them. No site-specific state appears online.

**Leakage bound:** the wishlist and scan reveal which public packages a site uses. That is the purpose of this mode, and the reason for the review.

### Mode 3 — Recovery (exceptional, any mode)

**A device carries a have list for one repository out.**

- **When:** only when a repository's state can't be recognised, i.e. it's older than the online history, or the store was changed by hand. In modes 0 and 1, waiting for a seed is the alternative.
- **What leaves:** the SHA-256 hashes of that repository's blobs on site.
- **Online validation:** every hash must be one the online side already knows for that repository. Anything else rejects the whole list, since it would mean corruption or an exfiltration attempt.

**Leakage bound:** essentially the set of snapshots and holes of one repository. Use it only when needed.

## 3. Hardening options

These apply to any mode and stack with it.

### 3.1 Authentication of volumes

| Level | Setting | Effect |
|---|---|---|
| Default | one signer, `"algorithms": [30]`: OpenPGP v6 ML-DSA-65+Ed25519 | post-quantum hybrid. Third parties can verify with Sequoia `sqv` (tested with 2.6). Other RFC 9980 implementations should work but are untested. |
| Hash-only hedge | `"algorithms": [30, 32]` | an SLH-DSA-SHAKE-128s signature is also required, relying on hash functions only |
| Manual digest | operator compares a digest of `volume.json`, written on paper online, before import: `agm sign` and `agm cosign` print it (100 bits, four groups of five Crockford characters), `agm import --expect-digest` refuses a volume that does not match (`digest-mismatch`) | protects against a compromised signing key only if the digest comes from an independent host, e.g. a second sign host that rebuilt the volume. Costs a person every round. |
| Several signers | `{ "signers": 2, "algorithms": [30] }`, or one signer from each of two groups (protocol §9.2) | no single online operator or host can authorise a volume. Trust changes need the same quorum. |

### 3.2 Separation of the online side

| Level | Layout | Effect |
|---|---|---|
| Default | one online host fetches, plans and signs | simplest |
| Split | a **fetch host** (internet) and a **sign host** (no internet, its own LAN or media) | the signing key is never on an internet-connected machine. The sign host rebuilds the selection, snapshots and transitions from the raw inputs, checks upstream signatures, refuses any extra blob, and writes the volumes itself (protocol §9.5). |
| Split, two paths | as above, plus a second fetch host on another network path | for sources without upstream signatures, both fetches must agree on every hash |
| Split, several sign hosts | independent sign hosts, possibly with different builds, each rebuilding and then co-signing | combined with a two-signer policy, no single host, build or operator can authorise a volume |
| HSM | the signing key in a hardware module on the sign host | the key can't be copied, even from a compromised sign host |

### 3.3 Transit checks

| Level | Setting | Effect |
|---|---|---|
| None | volumes go straight to import | fastest |
| Scanner | an antivirus or file-type policy station between media and import | flagged files become holes. Snapshots go live partially (protocol §7.1.1). |
| Scanner and review | the station's log is compared with `agm holes` | confirms that only the files the scanner reported are missing |

### 3.4 Offline side

- **Trust policy:** only the signer certificates, groups and quorums the site accepts (protocol §9.2). Every trust change needs a statement satisfying the current policy, with an increasing epoch, so old statements can't be replayed (protocol §9.3).
- **Revocation, not expiry:** signatures are checked at their own creation time, which the signer chooses. A stolen key must be revoked; expiry alone doesn't stop it. Keep the offline clock roughly right anyway: TLS leaf certificates issued offline depend on it.
- **Media:** mount transfer media read-only, and keep them one-way in modes 0 and 1.
- **Local CA:** generated offline and never exported. Name constraints can limit it to the mirrored domains (DESIGN §5.1).
- **Store integrity:** run `agm verify` periodically. A manual change to the store breaks the invariant and requires recovery (mode 3).

## 4. Choosing a mode

| Requirement | Recommended |
|---|---|
| No data may ever leave; long interruptions are acceptable | mode 0, with a data diode if available, split signing, a scanner |
| Nothing digital may leave, but sites need repairs or faster catch-up | mode 1, one sheet per repository, split signing, a scanner |
| Users need packages that aren't mirrored yet | mode 2, write-once outbound media, review on both sides |
| A development or lab network with low sensitivity | mode 2, default signing, single online host |

Modes are per site, chosen offline: they only decide what a site sends back. The online side runs the same way for all of them, and can't tell which mode a site uses.

## 5. Open points

None at the moment. Former open points are now specified:
- several signers: trust policy with groups and quorums (protocol §9.2–§9.3);
- sign-host verification: rebuild-and-check procedure (protocol §9.5);
- data diode: transfer profile (protocol §5.7).
