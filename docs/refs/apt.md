# The Debian and Ubuntu archives, for `agm`

*Study B1 (2026-12-14), before any apt code. It states what the archives publish, what apt and its companions fetch, what other mirror tools carry, and what `agm` does about it. Every claim cites its source: the archive as fetched on 2026-12-14, apt 3.0.4's code and documentation (the Debian 13 version, read from `apt_3.0.4.tar.xz` in the Debian archive, SHA-256 `e853aec4…752443c6`), the configuration files of the packages that add index targets, the mirror tools' code, and bug reports.*

**Status:** used by phase 2b (B4–B16) and the setup page (R52). Last verified 2026-12-18 (§12), L3 by `scripts/refcheck-apt.sh` (including the stale-lists grace check, R79); apt 3.0.4, Debian 13.8, Ubuntu 26.04. The template of [`README.md`](README.md) is followed with B1's numbering kept, since DESIGN and the code cite it: references, checks, watch and log are §9–§12.

Releases studied: **Debian 13 "trixie"** (13.8) with `trixie-updates`, `trixie-security` and `trixie-backports`; **Ubuntu 26.04 LTS "resolute"** with `resolute-updates`, `resolute-security` and `resolute-backports`; `ports.ubuntu.com`. Ubuntu 24.04 "noble" is cited where it differs.

## 1. What the archive publishes

### 1.1 The `Release` file

Each suite has `dists/<suite>/InRelease` (signed inline), and `Release` with the detached `Release.gpg`; all three are served (`200` on `deb.debian.org/debian/dists/trixie/` and `archive.ubuntu.com/ubuntu/dists/resolute/`).

| Field | Debian 13 | Ubuntu 26.04 |
|---|---|---|
| Hash sections | `MD5Sum`, `SHA256` | `MD5Sum`, `SHA1`, `SHA256` |
| `Acquire-By-Hash: yes` | every suite | every suite |
| `Valid-Until` | `-updates`, `-backports`, `-security`: `Date` + 7 days; none on `trixie` | none, on any pocket |
| `No-Support-for-Architecture-all: Packages` | every suite but `-security` | absent |
| `NotAutomatic`, `ButAutomaticUpgrades` | `-backports` | `-backports` |
| Architectures | all amd64 arm64 armel armhf i386 ppc64el riscv64 s390x | amd64 **amd64v3** arm64 armhf i386 ppc64el riscv64 s390x |
| Components | main contrib non-free-firmware non-free (security: `updates/main` …) | main restricted universe multiverse |
| Signed by | the automatic key (RSA 4096) and, on `trixie`, the stable release key (Ed25519) | RSA 4096 keys |

Sources: the `InRelease` files of the nine suites, fetched 2026-12-14; the keyrings `debian-archive-trixie-{stable,automatic,security-automatic}.pgp` (Debian 13 image) and `ubuntu-archive-keyring.gpg` (Ubuntu 26.04 image), read with `gpg --show-keys`.

**`Release` lists files that are not served.** Every index is listed uncompressed and compressed, so apt can check what it decompresses, but the uncompressed file is `404` (`trixie/main/binary-amd64/Packages`, `resolute/main/binary-amd64/Packages`, `resolute/Contents-amd64`). A mirror cannot treat "listed in `Release`" as "served upstream". `i18n/Index`, which older tools read, is no longer published (`404` on both). `by-hash/` paths are served (`trixie/main/binary-amd64/by-hash/SHA256/<hash>` is `200`) but never listed.

### 1.2 Index kinds

Per suite, for amd64 and `all`, the smallest compressed variant of each index (the one a client downloads) and the compressions offered (`release_kinds.py` over each `InRelease`):

| Kind | Path | Debian `trixie` | Ubuntu `resolute` | Compressions |
|---|---|---|---|---|
| `Packages` | `<comp>/binary-<arch>/Packages` | 14.4 MB | 17.9 MB | xz, gz (Debian `-updates`/`-security`: xz only) |
| `Translation-<lang>` | `<comp>/i18n/` | 29.7 MB, 39 languages in main | 7.0 MB, English only | Debian: `en` xz only, the other languages bz2 only; Ubuntu: xz, gz |
| `Sources` | `<comp>/source/Sources` | 10.7 MB | 14.6 MB | xz, gz |
| `Contents-<arch>` | Debian `<comp>/Contents-<arch>`, Ubuntu `Contents-<arch>` at the suite's top | 52.2 MB | 56.9 MB | gz |
| DEP-11 `Components-<arch>.yml` | `<comp>/dep11/` | 5.2 MB | 5.0 MB | xz, gz |
| DEP-11 icon tarballs | `<comp>/dep11/icons-*.tar` | 22.9 MB | 24.2 MB | gz |
| command-not-found `Commands-<arch>` | `<comp>/cnf/` | — | 0.4 MB | xz |
| installer | `<comp>/debian-installer/`, `<comp>/installer-<arch>/` | 0.5 MB of indexes | indexes only | xz, gz |
| pdiffs | `<index>.diff/Index` | `-updates`, `-backports` | — | — |

The update pockets are small: `trixie-security` 0.5 MB of `Packages`, `resolute-updates` 2.2 MB, against 35.4 MB of `Contents` for `resolute-updates`, so `Contents` dominates a pocket's metadata.

**The pool.** `trixie` main amd64 lists 68,829 `.deb` files, 120.0 GB (`Filename` and `Size` summed from `Packages`, arch `all` included); `resolute` main amd64 6,487 files, 9.6 GB, and universe 66,741 files, 139.3 GB.

### 1.3 Hosts

- **Debian:** `deb.debian.org/debian` and `deb.debian.org/debian-security`; `security.debian.org/debian-security` serves the same security suite. The Debian 13 image's `/etc/apt/sources.list.d/debian.sources` uses `http://deb.debian.org/debian` for `trixie trixie-updates` and `http://deb.debian.org/debian-security` for `trixie-security`, `Components: main`.
- **Ubuntu:** `archive.ubuntu.com/ubuntu` and `security.ubuntu.com/ubuntu`. The Ubuntu 26.04 image's `ubuntu.sources` uses `http://archive.ubuntu.com/ubuntu/` for `resolute resolute-updates resolute-backports` and `http://security.ubuntu.com/ubuntu/` for `resolute-security`, all four components.
- **Both defaults are plain `http://`.** apt's integrity comes from `InRelease`, not the transport.
- **arm64 moved from ports to the archive with 26.04.** `archive.ubuntu.com` serves `resolute/main/binary-arm64/Packages.xz` and arm64 `.deb` files (`200`); for `noble` both are `404` there and live on `ports.ubuntu.com/ubuntu-ports` only. `ports.ubuntu.com` still serves `resolute` arm64, with an `InRelease` byte-identical to `archive.ubuntu.com`'s, but not amd64 (`404`). Canonical: [Ubuntu on ARM: summer '26 update](https://discourse.ubuntu.com/t/ubuntu-on-arm-summer-26-update/84872), [LP #2147101](https://lists.snapcraft.io/archives/foundations-bugs/2026-April/548012.html), which also says the move is being backported to 24.04. So which host serves an architecture is a fact of the suite, not of the distribution.

## 2. What clients fetch

### 2.1 Targets

- **By default** apt fetches `Packages` (`Optional "no"`) and `Translation-<lang>` for every `deb` source, and `Sources` for `deb-src` (`apt-config dump`, `Acquire::IndexTargets`; `doc/acquire-additional-files.md`). Languages come from `Acquire::Languages`, `environment,en` by default (`doc/examples/configure-index`): a machine with `LANG=de_DE` asks for `Translation-de`.
- **Packages add targets** through `/etc/apt/apt.conf.d/`:
  - `appstream` (`50appstream`): `<comp>/dep11/Components-$(NATIVE_ARCHITECTURE).yml`, and five icon tarballs, all `DefaultEnabled "false"`;
  - `apt-file` (`50apt-file.conf`): `<comp>/Contents-$(ARCHITECTURE)`, with `Contents-$(ARCHITECTURE)` at the suite's top as `Fallback-Of` (Ubuntu's layout); `Contents-udeb` and `Contents-source` off by default;
  - `command-not-found` (`50command-not-found`, Ubuntu): `<comp>/cnf/Commands-$(NATIVE_ARCHITECTURE)`.
- **Who has them:** on Ubuntu, `appstream` is in the `server`, `cloud-image` and every desktop task, and `command-not-found` is `Priority: standard` (`resolute` main `Packages`), so a default Ubuntu machine asks for DEP-11 and cnf on every update. On Debian both `appstream` and `apt-file` are `Priority: optional`: desktops pull in `appstream`.
- **A client may turn a target off per source:** `Targets-Remove: Contents-deb` (or a `Targets` list) in a `.sources` stanza, or `[Contents-deb=no]` on a one-line `deb` entry (`sources.list(5)`, `Targets`). With apt 3.0.4, `Contents-deb: no` in a `.sources` stanza is ignored: the target-named option works in the one-line format only (B10).

### 2.2 What a missing file does

- **A target `Release` does not list is skipped** when it is optional, which is the default (`acquire-item.cc`, `QueueIndexes`: "optional targets that we do not have in the Release file are skipped"). A required one (`Packages`, `Sources`) that is missing fails. A target is looked up by its uncompressed name (`main/binary-amd64/Packages`), and the compressed forms are its variants: with a `Release` that lists only `Packages.xz`, apt 3.0.4's `apt update` fetched no `Packages`, passed, and printed nothing, although `Packages` is not optional (B10). Upstream always lists the uncompressed form, unserved, and a mirror that serves upstream's `Release` keeps it.
- **A target `Release` lists must be served.** "Failures while downloading (e.g. 404 or hash verification errors) are failures, regardless of this setting" (`doc/acquire-additional-files.md`, `Optional`). On failure apt tries the next compression `Release` lists (`pkgAcqIndex::CommonFailed`); when none is left, it aborts the transaction (`pkgAcqIndex::Failed`), and `apt update` keeps the old lists of that source and reports an error. So **a mirror that serves the upstream `InRelease` must serve every listed index its clients ask for**, in at least one listed compression.
- **Compression order:** `Acquire::CompressionTypes` lists xz, bz2, lzma, gz, lz4, zst (`apt-config dump`), filtered to what `Release` lists (`acquire-item.cc` around line 1706); the uncompressed file comes last. Any one listed compressed variant is enough, because apt falls through the others.
- **`by-hash`:** with `Acquire-By-Hash: yes`, apt asks for `…/by-hash/SHA256/<hash>` first and the plain path as "our last resort" (`pkgAcqIndex` alternatives, `acquire-item.cc` around line 440). Serving either works.
- **pdiffs:** if `<index>.diff/Index` or a patch fails, apt fetches the whole index instead (`pkgAcqDiffIndex::Failed`, `pkgAcqIndexDiffs::Failed`: "Falling back to normal index file acquire"). A mirror can leave pdiffs out.

### 2.3 Time checks

- **`Valid-Until`:** past it, `apt update` fails for that source ("expired"). The Debian pockets expire 7 days after signing (§1.1). An offline site serves a snapshot that is typically older than that.
- **The fix offline:** `Valid-Until-Min` (`valid-until-min`) per source "can be used to increase the valid time on seldom updated (local) mirrors of a more frequently updated but less accessible archive … instead of disabling the check entirely" (`sources.list(5)`); apt takes `max(Valid-Until, Date + Min)` (`debmetaindex.cc`, `MinAge`). `Check-Valid-Until: no` turns the check off. `Acquire::Min-ValidTime` sets it globally (`apt.conf(5)`).
- **`Date`:** a `Release` dated more than 10 s in the future is refused (`Acquire::Max-FutureTime`, `apt.conf(5)`), so a site whose clients' clocks run slow sees "not valid yet". `Check-Date: no` disables all time checks.

### 2.4 Other client behaviour

- **Signed-By:** both default sources name their keyring (`/usr/share/keyrings/debian-archive-keyring.pgp`, `/usr/share/keyrings/ubuntu-archive-keyring.gpg`). Served under the original names, unchanged `InRelease` files verify with the keyring the client already has.
- **Phased updates** (Ubuntu's `Phased-Update-Percentage`): a machine not in the phase keeps the version from another pocket ("the version is pinned to 1, and thus held back", `apt_preferences(5)`). Nothing to do for a mirror beyond mirroring the release and `-security` pockets too. `resolute-updates` main amd64 had no phased package on 2026-12-14.
- **`amd64v3`** is listed by Ubuntu 26.04; which clients fetch it is for B4 to settle with apt 3.1, which Debian 13's apt 3.0 cannot show.

## 3. What other tools do

| Tool | How | Carries | Misses | Source |
|---|---|---|---|---|
| **apt-mirror** 0.5.4 (2017, last release) | copies upstream files unchanged | `Packages`, `Sources`, `Contents`, `dep11` (icons included), `Translation-*.bz2` | `cnf` (fixed only in Ubuntu's 0.5.4-2), `by-hash`, pdiffs, and every translation not in `.bz2`: with no `i18n/Index` upstream it falls back to a `.bz2`-only rule, so it misses Debian's `Translation-en` (xz only) and all of Ubuntu's | `apt-mirror/apt-mirror` lines 435–715 (`process_translation_index`, `find_translation_files_in_release`); [LP #1825755](https://launchpad.net/bugs/1825755): `apt update` failed on `cnf/Commands-amd64` `404` |
| **debmirror** 2.50 | copies upstream (rsync or HTTP) | `Packages`, `Sources`, `dep11`, `cnf`, pdiffs (`--diff=use`); `--i18n` (English by default) and `--getcontents` optional | `by-hash`; translations other than English unless asked | `debmirror` POD (`--i18n`, `--getcontents`, `--diff`), `dep11_from_release`, `cnf_from_release`; [LP #1821251](https://answers.launchpad.net/bugs/1821251): cnf added after the same `404`s |
| **aptly** 1.6.2 | mirrors, then **publishes and signs its own** `Release` | `Packages`, `Sources`, installer and udebs on request, `Contents` it generates, optional `by-hash` | `Translation`, `dep11`, `cnf`, `Valid-Until`: absent from its `Release`, so clients skip them | `deb/publish.go` (`AcquireByHash`, Release fields); no `dep11`, `cnf` or `Translation` in `deb/` |
| **reprepro** 5.5.1 | builds and signs its own repository | `Packages`, `Sources`, `Contents` (optional), `Valid-Until` (`ValidFor`) | `Translation`, `dep11` except through by-hand hooks | `docs/reprepro.1` (`DebIndices`, `Contents`, `ValidFor`) |
| **ftpsync** | rsync of the whole archive, Debian's official mirror tool | everything, all architectures unless `ARCH_EXCLUDE`/`ARCH_INCLUDE` | nothing; needs the full disk | [ftpsync.conf(5)](https://manpages.ubuntu.com/manpages/resolute/man5/ftpsync.conf.5.html), [Setting up a Debian archive mirror](https://www.debian.org/mirror/ftpmirror) |
| **apt-cacher-ng** | caching proxy | what clients ask for | not offline: a miss needs upstream | — |

Two families. Tools that **copy upstream** keep its signature and must carry every index kind clients ask for; each of apt-mirror and debmirror broke `apt update` for years on a kind they did not know (`cnf`). Tools that **re-sign** choose what to publish and clients skip the rest, at the cost of a key every client must trust and of the archive's own signature end to end.

## 4. Consequences for `agm`

1. **Keep the upstream `InRelease`** (DESIGN §7.2, decision 3): end-to-end verification with the keyring clients already have. Re-signed indexes stay "when a deployment asks" (decision 26).
2. **So carry every index kind the site's clients ask for.** Configuration field `indexes`, with these defaults:
   - always: `InRelease`, `Release`, `Release.gpg`, `Packages` for each configured architecture (and `all` where `Release` lists it and `No-Support-for-Architecture-all` does not say `Packages`);
   - **on by default:** `Translation-*` for every language `Release` lists in the configured components (Debian main: 39 languages, 30 MB a suite; Ubuntu: English only); DEP-11 `Components-<arch>.yml` (default Ubuntu installs and Debian desktops ask for it); `cnf` where listed (default Ubuntu installs ask for it);
   - **off by default, each a value of `indexes`:** `sources` (no default source has `deb-src`), `contents` (apt-file only; about 55 MB a suite and arch, the largest kind), `icons` (DEP-11 icons are `DefaultEnabled "false"`), `installer` (`debian-installer`, `installer-<arch>`); and `<component>/Contents-source`, apt-file's `Contents-dsc` target for `deb-src` lines (off by default in apt-file), carried when both `contents` and `sources` are kept (B21): Debian lists it per component, 95.5 MB for `trixie` main gzipped, more than any `Contents-<arch>`; Ubuntu lists none. On the blocked log its kind is `contents,sources`;
   - **never:** pdiffs (apt falls back to the whole index), the uncompressed variants (not served upstream).

   A client that asks for a kind left out fails `apt update` for that source: the guide says which kinds to turn off on such clients (`Targets-Remove: Contents-deb` in a `.sources` stanza, B10), and `agm serve` logs those requests to the blocked log as `not-carried <kind>` (B28, protocol §7.1.1), the kind read from the snapshot's `Release`, so an operator sees which kind to add.
3. **One variant per index:** the first of xz, gz, bz2 that `Release` lists, which is always the smallest listed (§1.2: xz is 25–35% smaller than gz); the uncompressed file only when `Release` lists nothing else. Each compression is needed somewhere: Debian's `Contents` and the icon tarballs are gz only, its translations other than `en` bz2 only (38 languages in main). Neither archive lists zstd or lz4. Unlisted variants are never fetched; if the chosen variant is `404` upstream, the next listed one is tried, as apt does (§2.2), and only when none is served is it an error. A variant already in the store under the SHA-256 `Release` lists is taken without asking (B19), so a listed variant upstream does not serve is asked again on each sync, in case it came.
4. **`by-hash`:** the snapshot serves `…/by-hash/SHA256/<hex>` beside every index it carries, from the same blob, so no extra space (B7). apt asks `by-hash/SHA256/<hash>` (§2.4, from apt 3.0.4's code), and no archive of §1 or §6 lists a stronger hash, so the SHA1 and MD5Sum names Ubuntu also lists are not made; L3 (R54) is the check. A snapshot switch is atomic, so `by-hash` is not needed for consistency, but clients ask for it first.
5. **Plain HTTP.** Both distributions' default sources use `http://`. Serving apt hosts on HTTPS only means editing every client's sources and trusting the site CA in apt; serving them on port 80 keeps clients on their default configuration (DESIGN §1). So `agm serve` answers the apt hosts on plain HTTP as well, apt's integrity coming from `InRelease`; the static tree's nginx configuration does the same (DESIGN decision 33, B13). Plain HTTP answers the apt repositories' views alone, with their grace views, and only `GET` and `HEAD` (`405` otherwise); a host it does not serve gets `404`. `agm static` lists the apt hosts in `.agm/http-hosts.txt` for `web-config`.
6. **`Valid-Until` offline:** the site's apt sources set `Valid-Until-Min` to the release cadence times the overlap window, plus the media's transit (e.g. `Valid-Until-Min: 2678400`, 31 days, for a weekly channel with `overlap = 4` and three days in transit), never `Check-Valid-Until: no`. `agm status` shows, per suite, the `Date` and `Valid-Until` of the live `InRelease`, and for a suite past its `Valid-Until`, a warning with the least `Valid-Until-Min`, in whole days, that its clients need at the site's time (B14, `src/validity.rs`); the guide gives the client lines (`docs/operator.md` §5, cadence times overlap plus transit). A site whose clock runs behind upstream's `Date` sees "not valid yet": the guide says to keep clocks right.
7. **Archives, not hosts.** A dist set is a list of archive base URLs with their suites, and each archive may be served under several names: `deb.debian.org/debian-security` is also `security.debian.org/debian-security`; Ubuntu's `-security` pocket is served by `security.ubuntu.com/ubuntu` and `archive.ubuntu.com/ubuntu`. Which host serves arm64 is configured, not assumed (§1.3). A suite configured on two archives asks each for its `InRelease`, `Release` and `Release.gpg`, which publish no hash in advance, and downloads each index once, the second archive's from the store (B19). The indexes of every suite are asked at once, up to `[sync] fetch_concurrency` per host, one URL per published hash (B25). Two upstreams may name one suite; it costs no second download. An apt root lists its suites as `<archive>/dists/<suite>` URLs, under every name it serves them, so a site refuses two repositories that serve one suite, whatever their upstreams (protocol §3.1, §6.3; B20, B24).
8. **Subset mode** serves upstream's `Packages` unchanged, so clients see every package; one not carried fails at download (`404`), as protocol §7.1.1 says. Contents and DEP-11 also list packages not carried: harmless, since they only describe. Popcon ranking is not built yet. With `sources`, a subset also carries the source package of each selected binary and of its `Built-Using`, in the components it carries; what no `Sources` lists is reported (B22, DESIGN §7.3). With `build_deps = true`, it also carries `build-essential` and the build dependencies of those sources for a native build with no profile, so `apt-get build-dep` works on the site (B29). **Newest mode** (`versions = N`, B16) serves upstream's `Packages` unchanged too and carries the newest N versions of each package, for the vendors of §6 that keep every version.
9. **Budgets:** a suite's metadata with the default kinds is about 50 MB (Debian `trixie`, amd64) and 30 MB (Ubuntu `resolute`, amd64), 75–80 MB more with `contents` and `icons`; a full pool is 120 GB (Debian main amd64) to 150 GB (Ubuntu main and universe amd64). Measured from the L2 indexes (pinned 2026-12-14; B6): `trixie` with `trixie-security`, main, amd64 and `all`, lists 71,531 `.deb` files, 147.9 GB once each by SHA-256; `resolute` with `resolute-security`, main only, 10,773 files, 53.4 GB. The subset for `curl` is 166 files (64 MB) and 201 (72 MB). With `sources` (B26), from the same L2 `Sources`: Debian lists 38,344 source packages, 116,118 files and 107.0 GB once each by SHA-256 (117,844 files, 113.9 GB counted per suite), so a full Debian view with `sources` fetches 186,468 files, 254.8 GB; Ubuntu main lists 2,729 source packages, 7,593 files and 12.5 GB once each (7,904 and 20.4 GB per suite), 18,366 files and 65.9 GB in all. Update pockets are a few MB of metadata a week, `Contents` excepted.
10. **`pool/` files** (B6): fetched in the data phase (B23), the subset views' first, at `<archive>/<Filename>`: whatever path `Filename` gives, below the archive's base (§6, Docker). Only those the store lacks by their `Packages` SHA-256, one URL per hash, many at once (B25); a body that does not hash to it is refused and never stored. They stay out of the fetch index: the selection names each by its hash. A `404` fails the view as "upstream moved". A full view that keeps `sources` also lists every file of every stanza of its `Sources` (B26): `Checksums-Sha256` gives each file's SHA-256, size and name, `Directory` the path below the archive's base (`pool/main/c/curl`), and they are fetched and checked the same way. `Files` (MD5) is not read. A subset carries the sources of its closure only with B22.
11. **Signatures:** Debian's automatic keys and Ubuntu's keys are RSA 4096, and Debian 13's stable key is Ed25519, so rPGP must verify RSA. Check C4 (B2) passed: `agm_sign::upstream` verifies all of them, and the vendors' keys of §6, against the keyrings clients ship, with `sqv`'s policy (DESIGN §11.3, phase 2b).
12. **Grace period** (B27, protocol §12): a client that has not run `apt update` since the site moved to a new snapshot asks for the `Filename`s of its old lists. `pool/` paths are also answered from the repository's other kept roots, newest first, while `keep` retains them (the previous snapshot, until the next transition); `dists/` only ever from the live snapshot, so a client never mixes an old index with the new `InRelease`. L3 (R79, §12) checks it with a real apt whose lists are stale.

## 6. Third-party repositories

Checked 2026-12-14: a Launchpad PPA (`ppa.launchpadcontent.net/deadsnakes/ppa/ubuntu`, `noble`), Docker (`download.docker.com/linux/debian`, `trixie`), VS Code (`packages.microsoft.com/repos/code`, `stable`), Microsoft's Debian 13 repository (`packages.microsoft.com/debian/13/prod`), VirtualBox (`download.virtualbox.org/virtualbox/debian`, `trixie`), Chrome (`dl.google.com/linux/chrome/deb`, `stable`), NodeSource (`deb.nodesource.com/node_22.x`, `nodistro`) and PostgreSQL (`apt.postgresql.org/pub/repos/apt`, `trixie-pgdg`). Source: each one's `InRelease`, `binary-amd64/Packages` and the status of its variants, fetched that day.

**Like the main archives:** a signed `InRelease` (with `Release` and `Release.gpg`), `Packages` per architecture and `.deb` files, so the same mechanism carries them.

**Different:**

| | What we saw | Consequence |
|---|---|---|
| **Old versions kept** | `Packages` (amd64) lists every release ever made: VS Code 368 `.deb`, 63.5 GB; Microsoft 686, 31.3 GB; Docker 327, 4.4 GB; PostgreSQL 6,240, 4.4 GB; NodeSource 71, 2.6 GB; the PPA 184, 1.0 GB; Chrome 5, 0.6 GB; VirtualBox 2, 0.2 GB | "full" is the wrong default. apt installs the newest version unless pinned, so a **newest-N** mode (the newest N versions of each package; the upstream `Packages` unchanged, an older version a `404`) carries what clients use: VS Code at N = 3 is about 0.5 GB. Done in B16: `mode = "newest"`, `versions = N` |
| **Fields** | VirtualBox has no `Suite`, Docker no `Codename`; only `Origin`, `Label`, `Date`, `Architectures`, `Components` and `SHA256` are in all eight | the `Release` parser needs one of `Suite` and `Codename`, not both (apt needs one): so it does since B15, and a `Release` with neither is refused |
| **Pool** | Docker's `Filename` is `dists/trixie/pool/stable/amd64/…` | a `.deb` path is whatever `Filename` says, below the archive's base URL, not necessarily `pool/`: the plan already did so; B15 checks it on Docker's real files |
| **Compressions** | gz on all, bz2 on four, xz only on the PPA; the uncompressed `Packages` is served by all but the PPA | the rule of §4.3 holds (the first of xz, gz, bz2 listed) |
| **`by-hash`** | declared by the PPA, VS Code and Microsoft only | served when declared, as §4.4 |
| **Other kinds** | `Contents` on Docker, NodeSource, VirtualBox and PostgreSQL; `Sources` on Microsoft, VS Code, the PPA and PostgreSQL; translations and installer indexes on the PPA | the defaults of §4.2 |
| **`Valid-Until`** | none | nothing to do |
| **Keys** | RSA on all, 2048 bits (VS Code, NodeSource) to 4096; SHA-256 or SHA-512 | check C4 covers them |
| **Transport** | `https://` in every vendor's instructions | served on HTTPS with the site CA, like cargo; plain HTTP (§4.5) does not concern them |
| **Client setup** | the user downloads the vendor's key and writes a sources entry from the vendor's web page; `add-apt-repository ppa:…` asks Launchpad for the key | offline, neither works: the site must hand out the key and the sources entry itself (§7) |

## 7. Setting clients up

A fresh install has the distribution's own sources, perhaps not the release's pockets the site carries, never a vendor's, and not the site CA. The vendor's and Launchpad's pages are out of reach. So the server publishes what a client needs (DESIGN decision 34, R52):

- the site CA and its fingerprint (`trust-setup.txt`);
- for each apt repository: a deb822 `.sources` file with its archives, suites, components, `Signed-By` and, for suites with `Valid-Until`, `Valid-Until-Min` (§4.6), and the keyring it was verified against, so vendor and PPA keys reach clients from the same snapshot;
- for the other sources, what clients need, if anything (cargo, rustup and git need nothing but names and the CA).

## 8. Open points

- *Settled (B4):* `amd64v3` (Ubuntu 26.04) is an architecture of its own in `Release` (`binary-amd64v3/Packages`, `Contents-amd64v3`), and the `ubuntu:26.04` image configures no architecture variant, so a default client never asks for it. A site that enables the variant adds `"amd64v3"` to `arch`; its `.deb` files are whatever its `Packages` names.
- `Contents` of the pockets: Ubuntu's is one file per suite for every component (`resolute-security` 34.8 MB on 2026-12-14, `resolute-updates` 35 MB), so `contents` on a `main`-only mirror carries all components' in every pocket; whether `contents` should apply per suite (B4).
- Ubuntu's `signed/` and `dist-upgrader-all/` directories are not listed in `Release` and are out of scope until a deployment asks.

## 9. Official references

- **Repository format:** [DebianRepository/Format](https://wiki.debian.org/DebianRepository/Format) (Debian wiki): `Release` fields, index paths, `Acquire-By-Hash`, `No-Support-for-Architecture-all`. Not normative; apt's code is, where they differ.
- **apt:** [source](https://salsa.debian.org/apt-team/apt), read at **3.0.4** (`apt_3.0.4.tar.xz`, SHA-256 `e853aec4…752443c6`): `apt-pkg/acquire-item.cc` (index fetching, compressions, by-hash, pdiffs), `apt-pkg/deb/debmetaindex.cc` (`Valid-Until`, `MinAge`), `doc/acquire-additional-files.md` (targets, `Optional`), `doc/examples/configure-index` (defaults).
- **Man pages:** [sources.list(5)](https://manpages.debian.org/trixie/apt/sources.list.5.en.html) (`Targets`, `valid-until-min`, `Signed-By`), [apt.conf(5)](https://manpages.debian.org/trixie/apt/apt.conf.5.en.html) (`Acquire::Max-FutureTime`, `Min-ValidTime`), `apt_preferences(5)` (phased updates).
- **Package names:** [Debian Policy](https://www.debian.org/doc/debian-policy/) §5.6.7 (`Package`: the name syntax), §7 (relationships), used by the closure (B5); version order: `deb-version(7)`.
- **The index targets packages add:** `/etc/apt/apt.conf.d/50appstream`, `50apt-file.conf`, `50command-not-found` as the packages of §2.1 install them.
- **Mirror tools** (§3): [apt-mirror](https://github.com/apt-mirror/apt-mirror), [debmirror](https://salsa.debian.org/debian/debmirror), [aptly](https://github.com/aptly-dev/aptly), reprepro, ftpsync, as cited there.
- **Dated archives:** [snapshot.debian.org](https://snapshot.debian.org/) and [snapshot.ubuntu.com](https://snapshot.ubuntu.com/), the sources of L2.
- **Signatures:** [`openpgp.md`](openpgp.md).

## 10. Checking against the real thing

- **L1, in the repository** ([`crates/agm-src-apt/tests/fixtures/README.md`](../../crates/agm-src-apt/tests/fixtures/README.md)): the real `InRelease` of Debian `trixie` and Ubuntu `resolute`, verified against the real keyrings and parsed; excerpts of each index kind of §1.2; what apt installs for `curl` (§12, B5). The signature fixtures of check C4 are in `crates/agm-sign/tests/fixtures/upstream/` ([`openpgp.md`](openpgp.md)).
- **L2, pinned at 2026-12-14T00:00:00Z:** `crates/agm-src-apt/tests/fixtures/fetch.sh <cache>` fetches the complete metadata of `trixie`, `trixie-security`, `resolute` and `resolute-security` (main, amd64 and `all`) from the snapshot services, each file checked against `InRelease`. `AGM_APT_FIXTURES=<cache> cargo test --workspace` then runs `real_metadata.rs` (every index parses; the closure of `curl` holds what apt installs) and `agm_online::apt::tests::the_real_suites_sync` (a subset sync of both distributions).
- **Against apt itself:** the lists `apt-install-curl.txt` come from apt-get run on the L2 cache with nothing of the host's (the command is in the fixtures README); to check the closure against a newer apt, rerun it and compare.
- **Facts read live** (§1, §6): `curl -sI` of the paths named (`200`/`404`), `gpg --show-keys` on the keyrings, the `InRelease` fields; the dates are in the text. Rerun them before relying on a fact older than a quarter.
- **L3, today's upstream (`scripts/refcheck-apt.sh`, R54, R79):** syncs a subset of Debian `trixie` and `trixie-security` into a scratch directory, serves it with `agm serve` on plain HTTP, and runs an unprivileged `apt-get update` and `apt-get install --simulate curl` and `hello` through a local relay; then moves the site from snapshot 1 (pins `curl` and `hello`) to snapshot 2 (pins `curl` only) and, without `apt-get update`, runs `apt-get install --download-only hello` with the stale lists of snapshot 1, taking `hello`'s `.deb` from the kept root of snapshot 1 and fetching no index; run by hand, never in CI, and prints the lines for §12.

## 11. Watch

- **Releases:** [Debian releases](https://www.debian.org/releases/) and [debian-devel-announce](https://lists.debian.org/debian-devel-announce/) (new suites, archive changes, key rotations: each release has its own stable and automatic keys, as `debian-archive-trixie-{stable,automatic,security-automatic}.pgp` show, §1.1); Ubuntu's [Foundations](https://discourse.ubuntu.com/c/project/foundations/) category on Discourse (archive layout, ports, architecture variants).
- **apt:** its `debian/changelog` and NEWS on [salsa](https://salsa.debian.org/apt-team/apt): new targets, compressions, verification policy.
- **Moving facts:**
  - arm64 moving from `ports.ubuntu.com` to `archive.ubuntu.com`, being backported to 24.04 (§1.3);
  - `amd64v3` and other architecture variants (§8);
  - the `Valid-Until` windows of the Debian pockets (§1.1);
  - `sqv`'s policy, which apt applies (`openpgp.md`);
  - compressions: neither archive lists zstd today (§4.3).

## 12. Verification log

- 2026-12-14, live (B1): the archives of §1 and §6 read, apt 3.0.4's code read; this study.
- 2026-12-14, L1 (B2, check C4): every `InRelease` of §1 and §6 verifies against the keyrings clients ship, with `sqv`'s policy.
- 2026-12-14, L1 and L2 (B3): fixtures and `fetch.sh`, 110 files, 63 s.
- 2026-12-14, B4: `amd64v3` is an architecture of its own in `resolute`'s `InRelease`, and the `ubuntu:26.04` image asks for none (§8).
- 2026-12-14, L2 with apt 3.0.4 (B5): the closure of `curl` holds every package apt installs, 66 on Debian and 68 on Ubuntu (commit `3d02e5c`).
- 2026-12-15, L2 (B6): the full pools of §4.9, from the `Packages` of the L2 cache, by the metadata phase alone (`the_real_suites_sync`, `--nocapture`); no `pool/` file fetched.
- 2026-12-15, L1 and L2 (B26): every stanza of the four `Sources` of the L2 cache parses (`the_complete_sources_parse_and_add_up`, `--nocapture`), and `curl`'s stanzas in the L1 excerpts give exactly their files; the source sizes of §4.9 from them and from `the_real_suites_sync`. No source file fetched.
- 2026-12-15, L1 (B7): an apt view plans a snapshot of its selection, served under every archive name with `by-hash/SHA256` names and `pool/`; the real `trixie` `InRelease` and `Packages` excerpt build the same root in any suite order (`an_apt_snapshot_is_byte_identical_across_runs`).
- 2026-12-15, L1 (B27): a site moved from snapshot 1 to 2, where 2 drops a `.deb`, serves it from `agm serve` and from the static tree, never an index of 1, and no longer once 3 arrives (`an_apt_site_serves_a_dropped_deb_while_the_root_that_had_it_is_kept`). L3 with a client whose lists are stale passed on 2026-12-18 (R79, §12).
- 2026-12-16, L1 (B28): the `Release` text a site reads out of the real Debian `trixie` and Ubuntu `resolute` `InRelease` without the keyring equals what verification returns, byte for byte; on those `Release` files, `main/Contents-amd64.gz` and its `by-hash` name are `contents`, `Contents-udeb-amd64.gz` `installer`, Ubuntu's top-level `Contents-amd64.gz` `contents`, and pdiffs and per-component `Release` files are no kind (`the_cleartext_body_is_the_verified_text`, `a_listed_path_is_classified_by_its_real_release`).
- 2026-12-16, L1 (B21): the real `trixie` `Release` with `contents` and `sources` selects `main/Contents-source.gz` (95,541,742 bytes), and with either alone does not; Ubuntu `resolute` lists no `Contents-source` (`the_real_suites_select_the_kinds_of_the_study`).
- 2026-12-16, L1 and L2 (B22): `PackageEntry::source` and `built_using` read `Source` and `Built-Using` strictly; with `sources`, the subset of `curl` over the pinned metadata carries every file of `curl`'s source package, 345 source files and 565,301,781 bytes on Debian, 357 and 438,009,816 on Ubuntu, none missing. Over all of `main`: Debian 106,254 binaries find their 37,703 source packages, and every `Built-Using` version, 1,717 references through the 408 `Extra-Source-Only` stanzas (the 412 `.dsc` URLs of those stanzas answered `200` on 2026-12-16, HEAD requests); Ubuntu 10,773 binaries leave 1,958 without their source version (1,944 an older version beside a newer source, kernels mostly; 14 a source outside `main`) and 300 `Built-Using` versions no `Sources` lists (`every_binary_finds_its_source_and_stale_built_using_is_reported`). The task's earlier figure of 285 stale `Built-Using` references on Debian was not reproduced.
- 2026-12-16, L1 (B8): `agm holes --affected` on a site whose snapshot serves a suite under two archive names lists the removed `.deb` once and the package that depends on it, not one that reaches it only through a second alternative (`affected_lists_the_removed_packages_and_what_needs_them`); first alternatives, providers and newest versions in `what_needs_a_hole_is_affected_through_first_alternatives_and_providers`. Real clients against a partial snapshot are B10.
- 2026-12-16, L2 (B9): the shrunk suite of Debian `trixie` + `trixie-security` main amd64 (DESIGN §11.3, phase 2b) keeps the real 71,531 packages and 61 indexes, each `.deb` replaced by a minimal one `dpkg-deb` reads (`dpkg_deb_reads_a_minimal_deb`, `the_shrunk_suites_sync_at_the_real_count`, run in release).
- 2026-12-16, L2 with apt 3.0.4 and `sqv` 1.3.0 (B10, `tests/e2e/apt_clients.rs`): unprivileged apt, through a CONNECT proxy to `agm serve`, against a subset of `curl` built from the L2 cache with the real `.deb` files of its closure: `apt update` passes with no warning, DEP-11 included, and `apt install --download-only curl` takes exactly the 66 (Debian) and 68 (Ubuntu) packages of B5, each checked by apt against the real `Packages`; a package left out fails at download with `404`. With apt-file's targets (`50apt-file.conf`) and no `contents`, `apt update` fails on `Contents-amd64` `404`, `agm serve` logs `not-carried contents`, and `Targets-Remove: Contents-deb` in the `.sources` stanza turns the target off, where `Contents-deb: no` does not (§2.1). Against a full view of the shrunk `trixie-security` signed by a v6 Ed25519 key and past its `Valid-Until`, `apt update` fails ("expired"), passes with `Valid-Until-Min`, and `apt upgrade --download-only` on a machine with every `trixie` package installed takes 1,808 updates, each the minimal `.deb` `Packages` names. Found on the way: apt looks a target up in `Release` by its uncompressed name and skips it, silently, when only compressed forms are listed (§2.2); the shrunk suite now lists both, as upstream does.
- 2026-12-16, L2 (B11): the shrunk `trixie` + `trixie-security` through sync, plan, export, import, lookups, GC and verify, at the real count of 71,531 pool files (`shrunk_suite_pipeline`, release); figures in DESIGN §11.3.
- 2026-12-16, L2 with apt 3.0.4 and nginx (B13, `default_sources_work_on_plain_http` in `tests/e2e/apt_clients.rs`): the default `debian.sources` and `ubuntu.sources`, `http://`, with only the keyring path changed, update and install `curl` from a subset served by `agm serve` on plain HTTP, then by nginx with the configuration `web-config --nginx` writes, through a plain-HTTP proxy; the `-security` suites past their `Valid-Until` are taken with `Acquire::Check-Valid-Until "false"` set globally, not in the sources.
- 2026-12-16, L2 with apt 3.0.4 (B14, `real_apt_upgrades_from_a_full_shrunk_security_suite`): for the shrunk `trixie-security` dated 1 January 2026 and valid to 8 January, `agm status`'s lines warn that it expired and name `Valid-Until-Min` in whole days from its `Date` to now; apt, with exactly that value in its sources, updates and upgrades.
- 2026-12-16, L1 (B15, `crates/agm-src-apt/tests/third_party.rs`, fixtures fetched that day): the `InRelease` of Docker (`trixie`, no `Codename`), VirtualBox (`trixie`, no `Suite`) and the deadsnakes PPA (`noble`) verify against their vendors' keys, parse, and their amd64 `Packages` plan: 328 packages and 331 files for Docker, every `.deb` under `dists/trixie/pool/`; 2 and 5 for VirtualBox; 184 and 187 for the PPA.
- 2026-12-16, L1 (B16, `a_newest_view_plans_the_newest_versions_and_its_keyring` in `crates/agm-online/src/apt.rs`): a synthetic suite shaped like VS Code's, 301 versions of `code` and 2 of `code-insiders` in one `Packages`, with `versions = 3`: the sync fetches 5 `.deb` files, the plan serves the `Packages` unchanged and those 5, `1.299.0~rc1` among them as the third newest, and the keyring at the archive's base, structural.
- 2026-12-16, L2 with apt 3.0.4 (B29, `real_apt_build_dep_downloads_from_a_subset_with_build_deps`, release, `--ignored`): the shrunk `trixie` main, its `Sources` shrunk too (each source file a line naming its path), as a subset of `curl` with `sources` and `build_deps`; a client with `deb` and `deb-src` and nothing installed runs `apt-get build-dep --download-only curl` and downloads 261 packages, every one the site's. `Build-Depends` of the real `Sources` excerpts parse with their architecture and profile restrictions (`[!ppc64el]`, `<!nocheck>`, `<!pkg.curl.noldap>`).
- 2026-12-18, L3 (R54, scripts/refcheck-apt.sh): Debian trixie and trixie-security synced from deb.debian.org and served by agm serve on plain HTTP; unprivileged apt 3.0.4 updated from the site with no warnings and install --simulate curl planned 66 packages, curl 8.14.1-2+deb13u7.
- 2026-12-18, L3 (R79, scripts/refcheck-apt.sh): after a site moved from snapshot 1 (pins curl and hello) to snapshot 2 (pins curl only), unprivileged apt 3.0.4 with the stale lists of snapshot 1 ran install --download-only hello without apt-get update, fetched no index, and downloaded hello 2.10-5 from the kept root of snapshot 1.
