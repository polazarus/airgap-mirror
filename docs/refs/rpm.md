# RPM repositories (dnf), for `agm`

*Study R99 (2026-12-30), before any RPM code; no phase plans it yet (DESIGN §13). It states what Fedora, EPEL, Rocky Linux and AlmaLinux publish, what dnf fetches, and what `agm` would have to do. Every fact below was read from the live repositories on 2026-12-30, unless it cites another source, or was checked with dnf5 inside the official Fedora 45 container image (`Fedora-Container-Base-Generic-45-1.4`, its SHA-256 checked against the release's `CHECKSUM` file).*

**Status:** studied (R99); not used by `agm`. Last verified 2026-12-30 (§9). Studied: **Fedora 45** (`fedora` and `updates`) with dnf5, the metadata of **EPEL 10**, **Rocky Linux 10.3** and **AlmaLinux 10.3**. Red Hat Enterprise Linux was not studied: its content needs a subscription and client certificates (§8).

## 1. Official references

- The repository format: `createrepo_c` and the `repomd`, `primary`, `filelists` and `other` schemas (namespaces `http://linux.duke.edu/metadata/repo` and `…/common`), and the zchunk format of `.zck` files. Read here from the files themselves, not from a specification.
- [MirrorManager](https://github.com/fedora-infra/mirrormanager2), which answers `mirrors.fedoraproject.org/metalink`, and the Metalink 3.0 format it writes.
- dnf5 and librepo, as shipped in the Fedora 45 container image; their behaviour below was observed, not read from source.
- The RPM file format: the lead, the signature header and the header (tags read here: 268 `RSAHEADER`, 269 `SHA1HEADER`, 273 `SHA256HEADER`, 274 `FILESIGNATURES`, 1004 `MD5`). The [RPM documentation](https://rpm-software-management.github.io/rpm/manual/) describes them.

## 2. What upstream publishes

### 2.1 Fedora: layout and hosts

- **Tree:** `dl.fedoraproject.org/pub/fedora/linux/`, with `releases/<n>/Everything/<arch>/os/` (frozen at release) and `updates/<n>/Everything/<arch>/` (changing). Releases 7 to 45 are listed; `updates/` has 46 and `testing/` too. EPEL is at `dl.fedoraproject.org/pub/epel/<n>/Everything/<arch>/`.
- **A repository** is `repodata/repomd.xml`, the metadata files it names, and `Packages/<first letter>/<name>-<version>-<release>.<arch>.rpm`.
- **Clients find repositories through a metalink:** Fedora 45's `/usr/share/dnf5/repos.d/fedora.repo` has `metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever&arch=$basearch`, and `updates` has `repo=updates-released-f$releasever`. The files moved there from `/etc/yum.repos.d/`, which is empty in the image.
- **The metalink** (`application/metalink+xml`, 20,684 bytes for `fedora-45`) is generated per request, `type="dynamic"`:
  - `repomd.xml`'s timestamp, size and its MD5, SHA-1, SHA-256 and SHA-512;
  - 118 mirror URLs chosen for the asker's country (42 `http`, 40 `https`, 36 `rsync`);
  - no alternates (earlier `repomd.xml` hashes) in this one.
- **The Cisco openh264 repository** (`fedora-cisco-openh264.repo`) is enabled by default and served from `codecs.fedoraproject.org`, a host Cisco runs.

### 2.2 Metadata

- **`repomd.xml`** lists each metadata file with its type, `location`, size and SHA-256. Fedora 45 `releases`, x86_64, 2026-12-30:

  | Type | Size |
  |---|---|
  | `primary` (`.xml.zst`) | 16,188,209 |
  | `filelists` (`.xml.zst`) | 47,103,126 |
  | `other` (`.xml.zst`) | 6,091,677 |
  | `primary_db`, `filelists_db`, `other_db` (`.sqlite.zst`) | 42.8 MB, 62.3 MB, 14.0 MB |
  | `primary_zck`, `filelists_zck`, `other_zck` (`.xml.zck`) | 37.2 MB, 58.0 MB, 18.0 MB |
  | `group` and `group_zck` (comps) | 288,412 and 501,842 |

  `updates` adds `updateinfo` (security advisories).
- **Metadata file names start with their SHA-256** (`repodata/<sha256>-primary.xml.zst`): a file never changes in place, as apt's `by-hash`. Only `repomd.xml` does.
- **Signed or not:**
  - Fedora and EPEL publish no `repomd.xml.asc`: their metadata is not signed. dnf trusts it through the metalink's hashes, fetched over HTTPS (`repo_gpgcheck=0` in Fedora's repo files).
  - Rocky Linux 10 and AlmaLinux 10 publish `repomd.xml.asc` beside `repomd.xml`.
- **No expiry in the metadata:** dnf's `metadata_expire` (`7d` for `fedora`) is the client's own refresh interval.

### 2.3 Packages

- **Fedora 45 `releases`, x86_64:** 75,855 packages, 123.1 GB. 25,142 are `x86_64`, 42,081 `noarch` and 8,632 `i686` (multilib, in the x86_64 repository).
- **`primary` gives each package's whole-file SHA-256** (`<checksum type="sha256" pkgid="YES">`), size and path. Checked: `which-2.25-2.fc45.x86_64.rpm` hashes to the `49452e8a…` that `primary` lists.
- **Each package is signed** in its signature header:
  - tag 268, an OpenPGP v4 RSA signature over the RPM header, which carries the payload's digest;
  - tags 269 and 273, SHA-1 and SHA-256 digests of the header;
  - tag 274, per-file IMA signatures.
  - Fedora's keys are in `/usr/share/pki/rpm-gpg/RPM-GPG-KEY-fedora-<n>-<arch>`, and `gpgcheck=1` makes dnf check them.

### 2.4 Rocky Linux and AlmaLinux

- **Mirrorlists,** not metalinks: plain text, one base URL per line, chosen by country. Examples: `mirrors.rockylinux.org/mirrorlist?arch=x86_64&repo=BaseOS-10` and `mirrors.almalinux.org/mirrorlist/10/baseos`. Both resolve `10` to `10.3`.
- **Signed metadata:** `repomd.xml.asc`, as §2.2 says.
- Their repositories (BaseOS, AppStream, CRB, …) were not measured.

## 3. What clients fetch

### 3.1 dnf5, Fedora 45

Recorded through a TLS relay that logged each request, inside a network namespace with only loopback. The relay rewrote each Fedora metalink to list `dl.fedoraproject.org` only, as a site's would.

- **`makecache`:**
  - one metalink per enabled repository;
  - then `repomd.xml` from the URL it names;
  - then `primary` and `updateinfo` as **zchunk** (`.xml.zck`), and comps as `.xml.zst`.
- **Ranges:** each `.zck` came in two `Range` requests: its header first (`bytes=0-597419`), then the rest. With an older copy in its cache, zchunk downloads only the chunks that changed; that was not observed (§8).
- **Not fetched by default:** `filelists`, `other` and the SQLite files.
- **Packages:** one `GET` each, at `<base>/Packages/<l>/<file>`. The user agent is `libdnf (Fedora Linux 45; container; Linux.x86_64)`.
- **An unreachable metalink is retried:** dnf asked for the openh264 one 16 times. A host it cannot resolve (`codecs.fedoraproject.org`) fails that repository; dnf goes on, since the repository is optional.

### 3.2 What a missing file does

With `oniguruma-6.9.10-5.fc45.x86_64.rpm` answered `404` and `dnf5 install jq`:

- dnf asked 4 times, then `No more mirrors to try`, `Failed to download packages`, and exit 1.
- **Nothing was installed:** dnf downloads every package before it installs any, as apt does (`docs/refs/apt.md` §2.2) and unlike apk (`docs/refs/apk.md` §3.2).

### 3.3 Trust

- The site's CA, appended to `/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem` in the image, was enough for dnf5. On a real system, the supported way is `/etc/pki/ca-trust/source/anchors/` and `update-ca-trust`, which was not run here.

## 4. What other tools do

- Fedora's mirrors take the tree by rsync, as the metalink's `rsync` URLs show; `dnf reposync` and `createrepo_c` make partial mirrors; Pulp's `pulp_rpm` and Foreman/Katello serve RPM content with filtering. These were not run here.

## 5. Consequences for `agm`

These are notes for the decision of DESIGN §13; nothing here is built.

- **A kind of its own, close to `apt`:** a repository is a set of dnf repositories (`fedora`, `updates`; BaseOS, AppStream) for some architectures, `full` or `subset`. A subset needs a resolver over `primary`'s requires and provides, rich dependencies included.
- **Integrity is easy:**
  - `repomd.xml` gives each metadata file's SHA-256 and name, and `primary` each package's whole-file SHA-256.
  - `agm` keys files by those hashes as given, as for cargo.
  - Content-addressed metadata names mean an old `primary` stays valid beside a new one.
- **Trust is where the families differ:**
  - Rocky and Alma sign `repomd.xml`: verify it against a configured key, as apt's `InRelease`.
  - Fedora and EPEL sign nothing above the packages. The online side can only trust HTTPS to Fedora's servers for `repomd.xml`, as dnf does through the metalink.
  - The package signatures (RSA v4, `rpm-gpg` keys) could be checked online too, with rPGP, which `agm` already uses. That needs reading the RPM signature header.
- **The site must answer what clients locate repositories with:**
  - Fedora's metalink, generated by the site, with its own URL and `repomd.xml`'s hashes from the live snapshot;
  - Rocky's and Alma's mirrorlists, listing the site's base URL;
  - all under the original names (`mirrors.fedoraproject.org`, `mirrors.rockylinux.org`, `mirrors.almalinux.org`).
  - This is new: no other kind generates a file a client trusts for hashes. The metalink is unsigned and trusted only through HTTPS, which the site's CA provides.
- **Ranges:**
  - `agm serve` answers one `Range` per request (`crates/agm-serve/src/http.rs`), which is what dnf5 sent here.
  - zchunk's partial updates may ask for several ranges in one request (§8). Without them, a client downloads whole `.zck` files, about 37 MB for Fedora's `primary`.
  - Alternatively, serving the plain `.zst` files would do, if dnf falls back to them (not checked).
- **Holes fail cleanly** (§3.2): no filtering of the index is needed for clients' safety.
- **Sizes:** a whole Fedora 45 `releases` for x86_64 is 123 GB, before `updates`. A subset for a few hosts is hundreds of MB to a few GB.
- **RHEL** needs entitlement certificates on `cdn.redhat.com`: out of scope unless a deployment brings a subscription.

## 6. Checking against the real thing

- **L1:** none yet.
- **Live, by hand, 2026-12-30:**
  - `curl` for the metalink, `repomd.xml`, `primary` and a package;
  - Python's `xml.etree` and `compression.zstd` (CPython 3.14) to read them;
  - a struct reader for the RPM signature header;
  - dnf5 in the Fedora 45 image, chrooted, in a network namespace with only loopback, behind a logging TLS relay whose misses are fetched upstream outside the namespace through a Unix socket.

## 7. Watch

- **RPM 6 and v6 OpenPGP signatures:** RPM 6 adds them. Fedora 45's packages still carry v4 RSA.
- **dnf5's defaults:** zchunk, no `filelists`. The repo files' location, `/usr/share/dnf5/repos.d/`.
- **A signed `repomd.xml` for Fedora,** if it ever comes.
- **New releases:** Fedora every six months (45 is current; 46 is in `updates/`), EL point releases (10.3).

## 8. Open points

- Whether zchunk asks for several ranges in one request when it updates a cached `.zck`, and whether dnf falls back to `.zst` when a `.zck` is missing.
- Whether dnf uses a metalink's alternates, and needs them on a site whose snapshot lags.
- Rocky's and Alma's signing keys and the bytes `repomd.xml.asc` covers.
- RHEL and its subscription content.
- `update-ca-trust` with a site's CA.

## 9. Verification log

- **2026-12-30, live (R99):**
  - Fedora 45's metalink, metadata and packages read as in §2;
  - dnf5 run as in §3;
  - EPEL 10, Rocky 10.3 and AlmaLinux 10.3 metadata signing and mirrorlists checked;
  - no code follows yet.
