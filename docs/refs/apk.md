# Alpine Linux repositories (apk), for `agm`

*Study R98 (2026-12-30), before any apk code; no phase plans it yet (DESIGN §13). It states what Alpine publishes, what apk fetches, and what `agm` would have to do. Every fact below was read from the live archive on 2026-12-30, unless it cites another source, or was checked with apk itself: `apk.static` 3.0.15 from Alpine 3.25's `apk-tools-static` package, and apk 3.0.12 inside the official 3.25.1 minirootfs.*

**Status:** studied (R98); not used by `agm`. Last verified 2026-12-30 (§9). Releases studied: **Alpine 3.25** (3.25.1, released 2026-12-15) and `edge`.

## 1. Official references

- [Apk spec](https://wiki.alpinelinux.org/wiki/Apk_spec) on the Alpine wiki: the v2 package (three gzip streams) and the index (`DESCRIPTION` and `APKINDEX`). A work in progress, by its own account; apk-tools is the canonical implementation.
- The man pages [apk-v2(5)](https://man.archlinux.org/man/apk-v2.5.en) (the v2 package, `.PKGINFO`, `datahash`) and [apk-package(5)](https://man.archlinux.org/man/apk-package.5.en) (each field: its v3 name, its v2 `.PKGINFO` name and its index letter).
- [apk-tools](https://gitlab.alpinelinux.org/alpine/apk-tools) source, at 3.0.15 (the static binary of §2.5).
- [How to setup a Alpine Linux mirror](https://wiki.alpinelinux.org/wiki/How_to_setup_a_AlpineLinux_mirror): mirrors sync the whole tree by rsync. Not read in full: only its search summary (2026-12-30).
- [mirrors.alpinelinux.org](https://mirrors.alpinelinux.org) and `https://dl-cdn.alpinelinux.org/alpine/MIRRORS.txt` (105 lines on 2026-12-30).

## 2. What upstream publishes

### 2.1 Hosts and layout

- **Tree:** `/alpine/<branch>/<repository>/<arch>/`.
  - Branches: `v3.0` … `v3.25`, `edge`, `latest-stable`.
  - Repositories: `main` and `community`; `edge` adds `testing`.
  - Architectures in 3.25: `aarch64`, `armhf`, `armv7`, `loongarch64`, `ppc64le`, `riscv64`, `s390x`, `x86`, `x86_64`.
  - Each `<arch>/` holds `APKINDEX.tar.gz`, `Packages.adb` and the packages, `<name>-<version>.apk`.
  - `releases/<arch>/latest-releases.yaml` lists the images (minirootfs, ISOs).
- **Two hosts serve the same bytes** (SHA-256 of 3.25's `main/x86_64/APKINDEX.tar.gz` compared, 2026-12-30):
  - `dl-cdn.alpinelinux.org`, under `/alpine/…`;
  - `cdn.alpinelinux.org`, under both `/<branch>/…` and `/alpine/<branch>/…`.
- **The 3.25 minirootfs names the new host:** its `/etc/apk/repositories` is `https://cdn.alpinelinux.org/v3.25/main` and `…/community` (`alpine-minirootfs-3.25.1-x86_64.tar.gz`). Older systems and most Dockerfiles name `dl-cdn.alpinelinux.org/alpine/…`.
- **HTTP:** both hosts answer HTTPS. Plain HTTP was not checked: this host cannot reach port 80.
- **Headers:** `Last-Modified` and `ETag`; `Content-Type: application/octet-stream` for the index.

### 2.2 The v2 index, `APKINDEX.tar.gz`

- **Two concatenated gzip streams:**
  - a tar segment with one file, `.SIGN.RSA.<key name>` (here `alpine-devel@lists.alpinelinux.org-6165ee59.rsa.pub`, 512 bytes);
  - a tar of `DESCRIPTION` (the aports version, `v3.25.1-142-gf38c79623bc`) and `APKINDEX`.
- **The signature:** RSA PKCS#1 v1.5 with **SHA-1**, by a 4,096-bit key, over the raw bytes of the second gzip stream. Checked with `openssl dgst -sha1 -verify <key> -signature <sig> <stream>`: `Verified OK`. The file name names the key, and apk looks for that name among its trusted keys.
- **Records:** blank-line separated, one `X:value` field per line. The letters seen in 3.25 `main` (6,102 records), with their counts:
  - in every record: `C P V A S I T U L o t c`;
  - in some: `m` (5,945), `D` (4,235), `p` (2,547), `i` (1,992), `k` (312).
  - What they mean: `P` name, `V` version, `A` arch, `S` file size, `I` installed size, `D` dependencies, `p` provides (`so:…`, `cmd:…`, `name=ver`), `i` install-if, `k` provider priority, `o` origin, `c` aports commit, `t` build time.
- **`C:` is not a hash of the file.** It is `Q1` + base64 of the SHA-1 of the package's **control** gzip stream (§2.4).
- **No expiry:** no field like apt's `Valid-Until`, so an old index never goes stale on a site by date.

### 2.3 The v3 index, `Packages.adb`

- apk v3's binary tree format, signed inside the file. `apk adbdump` shows one signature, `sig v00 h04`. apk-tools' v3 documentation says v3 signs with SHA-512 only; the signature itself was not checked here (§8).
- **Same packages, mostly:** the same fields under v3 names (`name`, `version`, `hashes`, `file-size`, `depends`, `provides`, `install-if`, …) and `pkgname-spec: x86_64/${name}-${version}.apk`.
  - `hashes` is the same SHA-1 as `C:`, in hex (`7zip`: `f446db44…` both ways).
  - On 2026-12-30 it listed 6,107 packages against the v2 index's 6,102. The five extra are `musl` 1.2.6-r8 and its subpackages, beside r9, which both list.
- **No client fetches it yet** (§3.1).

### 2.4 Packages

- **Still v2 in 3.25 and in `edge`** (the first bytes of `edge/main/x86_64/zlib-1.4-r0.apk` are gzip). The package format is v2 even though the package manager is apk 3; the man pages describe v3 packages, which no branch publishes yet.
- **A v2 `.apk` is three concatenated gzip streams:**
  - signature: `.SIGN.RSA.<key>` (and `.SIGN.RSA.sha256.<key>`), for a 4,096-bit key;
  - control: `.PKGINFO`, holding `datahash`;
  - data: the files.
  - `apk-tools-static-3.0.15-r0.apk` has streams of 721, 544 and 2,234,292 bytes.
- **The index covers the whole file except the signature stream:**
  - SHA-1 of the control stream = the index's `C:` (`Q1ZwAWcS2s5jqe722c1NNfkEwoZuw=`);
  - SHA-256 of the data stream = `.PKGINFO`'s `datahash` (`247c1c86…`);
  - its size = `S:`.
  - Checked on `apk-tools-static-3.0.15-r0.apk` (2026-12-30). The whole file's SHA-256 (`c8e69649…`) appears nowhere upstream.
- **Old versions leave the listing:** the listing shows only the versions the v2 index names. But `musl-1.2.6-r8.apk`, gone from the listing and from the v2 index, still answered `200` through the CDN. Whether and when a dropped file disappears was not checked.

### 2.5 Keys

- The `alpine-keys` package (2.6-r0, x86_64) ships 3 keys in `/etc/apk/keys/` (`4a6a0840`, `5261cecb`, `6165ee59`), the same 3 in `/usr/share/apk/keys/x86_64/`, and 18 in `/usr/share/apk/keys/`, with a directory per architecture.
- The 3.25 index and packages are signed by `alpine-devel@lists.alpinelinux.org-6165ee59.rsa.pub`.

### 2.6 Sizes (2026-12-30, the `S:` and `I:` fields of the v2 indexes)

| 3.25, x86_64 | Packages | Files | Installed |
|---|---|---|---|
| `main` | 6,102 | 7.91 GB | 22.19 GB |
| `community` | 22,543 | 61.08 GB | 146.55 GB |

- **Indexes:** `main` 539,215 bytes (`APKINDEX.tar.gz`) and 694,680 (`Packages.adb`); `community` 2,513,543 and 2,952,544.
- **Change rate:** both 3.25 indexes were rebuilt at 00:36 UTC and `edge`'s at 05:12 on 2026-12-30. Stable branches change often, with security fixes. The rate over time was not measured.

## 3. What clients fetch

### 3.1 apk 3.0.15

Recorded through a logging proxy, with `apk.static --root <dir> --arch x86_64 add --initdb busybox curl`, then `update` twice:

- **The v2 index only:** `GET <repo>/x86_64/APKINDEX.tar.gz`, never `Packages.adb`. Only the client's own architecture.
- **No conditional request:** no `If-Modified-Since` or `If-None-Match`. Every `update`, and `--force-refresh`, downloads the whole index again. It is cached as `/var/cache/apk/APKINDEX.<hash>.tar.gz`.
- **Packages:** `GET <repo>/x86_64/<name>-<version>.apk`, one per package installed. The user agent is `libfetch/2.0`.
- **Proxy:** apk honours `HTTPS_PROXY` (an unreachable proxy fails with `Network unreachable`).

### 3.2 What a missing file does

With `libpsl-0.21.5-r3.apk` answered `404` and `apk add curl` on an empty root:

- **apk installs everything else:** 13 of 14 packages, `curl` and `libcurl` included, though `libcurl` needs `libpsl`. It prints `ERROR: libpsl-0.21.5-r3: HTTP 404: Not Found`, `1 error`, and exits 1.
- **It stays broken:** every later `add` and `apk fix` exits 1 with the same error until the file comes.
- **apt is different:** it downloads every file before it installs any (`docs/refs/apt.md` §2.2). On Alpine, a hole leaves the system half-installed.

### 3.3 Trusting the site's CA

Tested inside a chroot of the 3.25.1 minirootfs (apk 3.0.12), against a TLS server with a test CA answering as `cdn.alpinelinux.org`, in a network namespace with only loopback:

- **No CA:** `TLS: server certificate not trusted`.
- **Either works:**
  - the CA in `/etc/apk/ca.pem`, which apk reads and nothing else does;
  - the CA appended to `/etc/ssl/certs/ca-certificates.crt` (`/etc/ssl/cert.pem` is a link to it).
- **`apk.static --root DIR` reads the host's trust, not DIR's:** `SSL_CERT_FILE` worked; the files under DIR did not.
- **Not checked:**
  - whether `/etc/apk/ca.pem` replaces the system bundle for apk or adds to it;
  - `update-ca-certificates`, which comes with the `ca-certificates` package, not the minirootfs.

## 4. What other tools do

- **Alpine's own mirrors** take the whole tree by rsync (§1). That is every branch, architecture and repository, with no subset.
- **Other mirror tools** were not checked. Nexus Repository and Artifactory are reported to proxy Alpine repositories, and community scripts mirror a package list (`dnephin/alpine-package-mirror` and its forks). These leads come from search results of 2026-12-30.

## 5. Consequences for `agm`

These are notes for the decision of DESIGN §13; nothing here is built.

- **A kind of its own, close to `apt`.**
  - A repository is a branch, a set of repositories (`main`, `community`) and a set of architectures.
  - Modes: `full`, or `subset` closed over the pins' dependencies. The closure needs a resolver of `D:` against `P:` and `p:` (`so:`, `cmd:`, `pc:` names, versions, `k:` priorities) and `i:` install-if.
- **No new crate:** `rsa` 0.10, `sha1` 0.11, `flate2` and `tar` are already in the tree; `ring` also verifies PKCS#1 SHA-1 signatures for legacy use.
- **Verification online, as apk does it:**
  - the index's RSA SHA-1 signature, against a configured `alpine-keys` set, like apt's `keyring`;
  - each package's size against `S:`, its control stream's SHA-1 against `C:`, and its data stream's SHA-256 against `datahash`. Then `agm` keys the file by its own SHA-256.
  - The chain rests on SHA-1 twice, in the index signature and in `C:`, as apk's own trust does. `agm` adds no weaker link; it cannot add a stronger one.
- **What would be served:**
  - Both hosts and all three path forms (§2.1): the 3.25 default names `cdn`, older systems `dl-cdn`.
  - `APKINDEX.tar.gz` unchanged.
  - `Packages.adb` too, for the clients that will fetch it. That needs its signature checked, which this study did not do (§8).
- **Holes hurt more than on apt** (§3.2): the signed index cannot be cut on the site, as I17 does for PyPI's unsigned pages. Two ways out, neither decided:
  - re-sign a filtered index with a site key, which apk accepts from `/etc/apk/keys/`, like "re-signed filtered apt indexes" in DESIGN §11.3, "When a deployment asks";
  - leave the index as it is, and let the site's hole list and a retry repair what fails.
- **Stale clients:** dropped versions leave upstream (§2.4), so apt's grace period (DESIGN, apt) would apply: serve the previous root's packages too.
- **No expiry:** nothing like `Valid-Until`. An old snapshot stays usable on a site.
- **Setup page:** an `/etc/apk/repositories` for the site's branch and repositories, and the CA as `/etc/apk/ca.pem` (§3.3). It must not touch `/etc/apk/keys`: the archive's own keys still verify.
- **Sizes:** a full 3.25 x86_64 (`main` and `community`) is about 69 GB of packages. A subset for a few images is tens to hundreds of MB.

## 6. Checking against the real thing

- **L1:** none yet. A first commit of the kind would record a small index and a few packages, with their URLs and date.
- **Live, by hand, 2026-12-30 (the commands are in §2 and §3):**
  - `curl` for the listings, indexes and hosts;
  - Python's `zlib` to split the gzip streams;
  - `openssl dgst -sha1 -verify` for the index signature;
  - `apk.static adbdump` for `Packages.adb`;
  - a logging proxy and `apk.static` for what the client fetches;
  - a chroot of the minirootfs in a network namespace for TLS trust.
- **L3, for a built kind:** `apk add` in a minirootfs chroot, in a namespace whose `/etc/hosts` points both hosts at `agm serve`, as `scripts/round-feedback.sh` does for pip.

## 7. Watch

- **The v3 formats:** apk 3 already ships (3.25 has apk-tools 3.0.15) and Alpine publishes `Packages.adb`. When clients fetch it, or when v3 packages appear, §2.3, §2.4 and §3.1 change. apk-tools' [releases](https://gitlab.alpinelinux.org/alpine/apk-tools/-/releases) and Alpine's release notes announce it.
- **The default host:** `cdn.alpinelinux.org` is new in 3.25's defaults.
- **Keys:** a new `alpine-keys` release.
- **Branches:** new stable branches (3.25.1 is dated 2026-12-15 in `latest-releases.yaml`); Alpine's cadence was not checked.

## 8. Open points

- The `Packages.adb` signature: its algorithm (`h04`), its key and the bytes it covers.
- Whether a version dropped upstream stays reachable, and for how long (§2.4).
- Plain HTTP on both hosts.
- `/etc/apk/ca.pem` beside or instead of the system bundle (§3.3).
- How often the stable indexes change, over a week.

## 9. Verification log

- **2026-12-30, live (R98):**
  - indexes, packages, signatures and hosts read as in §2, sizes as in §2.6;
  - apk 3.0.15 and 3.0.12 run as in §3;
  - no code follows yet.
