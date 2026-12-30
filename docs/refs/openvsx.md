# Open VSX: VS Code extensions, for `agm`

*Study R101 (2026-12-30), before any code; no phase plans it yet (DESIGN §13). It states what Open VSX publishes, what its clients fetch, and what an `openvsx` kind would do. Microsoft's Visual Studio Marketplace speaks the same protocol, and is covered as a second upstream (§5). `.vsix` files published as GitHub release assets are a third source (§6).*

- **Open VSX:** read live on 2026-12-30. Its client was traced with VSCodium 1.143.17232's server build (`vscodium-reh-linux-x64`), whose SHA-256 was checked against the release's.
- **The Marketplace:** its terms of use were read. Its protocol was studied at a single user's volume: two gallery queries, and Microsoft's VS Code server 1.151.1 traced installing one extension. That build's SHA-256 was checked against Microsoft's update API.

**Status:** studied (R101); not used by `agm`. Last verified 2026-12-30 (§11).

## 1. Official references

- [Open VSX](https://open-vsx.org), run by the Eclipse Foundation, and its [server](https://github.com/eclipse-openvsx/openvsx) (EPL-2.0, with a mirror mode).
- The [Open VSX Registry FAQ](https://www.eclipse.org/legal/open-vsx-registry-faq/) and the [Publisher Agreement](https://eclipse.dev/legal/documents/eclipse-openvsx-publisher-agreement.pdf).
- [VSCodium](https://github.com/VSCodium/vscodium): its `prepare_vscode.sh` sets the gallery to Open VSX.
- For the Marketplace (§5):
  - the [Microsoft Visual Studio Marketplace and NuGet.org Terms of Use](https://aka.ms/VSMarketplace-TOU), "Last Updated December 2026", a PDF on `cdn.vsassets.io` (`M283_20261213.2`);
  - [Manage extensions in enterprise environments](https://code.visualstudio.com/docs/enterprise/extensions);
  - [Introducing the Visual Studio Code Private Marketplace](https://code.visualstudio.com/blogs/2025/11/18/privatemarketplace) (2025-11-18).

## 2. What Open VSX publishes

- **The registry:** 26,482 extensions on 2026-12-30. Each extension carries its own licence, in its metadata.
  - The Eclipse terms of use and the publisher agreement were not read in full: no clause about mirrors was found or checked.
  - The registry's own server has a mirror mode, so mirrors are an intended use of the software, if not a stated policy of `open-vsx.org`.
  - A commercial managed tier exists since 2026, and the public instance rate-limits (from Eclipse's announcements, not measured).
- **The REST API**, `GET /api/<namespace>/<name>[/<version>]`, gives an extension's metadata:
  - `version`, `preRelease`, `targetPlatform`, `engines`, `dependencies`, `bundledExtensions`, `allVersions`;
  - `files`: `download` (`.vsix`), `signature` (`.sigzip`), `sha256`, `manifest`, `readme`, `changelog`, `license`, `icon`, `vsixmanifest`.
  - This is the API a mirror would read online; clients use the gallery (§3).
- **Files redirect:** `/api/…/file/<name>` answers `302` to `openvsx.eclipsecontent.org/<namespace>/<name>/<version>/<file>`.
- **Integrity:**
  - The `.sha256` file holds the `.vsix`'s SHA-256: `redhat.vscode-yaml-2.1.2026122508.vsix`, 1,020,578 bytes, matched.
  - The `.sigzip` is a zip of `.signature.sig` (64 bytes, an Ed25519-sized signature), `.signature.manifest` (6,371 bytes) and an empty `.signature.p7s`. The registry's key is the `Microsoft.VisualStudio.Services.PublicKey` asset (§3).
- **Pre-releases:** `preRelease: true` marks them. `vscode-yaml`'s latest, 2.1.2026122508, is one, and 2.0.0 is the latest stable.
- **Sizes:** not measured; a whole mirror needs a crawl of every version.

## 3. The gallery protocol

Clients do not use the REST API. They use the gallery protocol of Microsoft's Marketplace, which Open VSX also answers under `/vscode/`.

- **The query:** `POST /vscode/gallery/extensionquery`, with `Accept: application/json;api-version=3.0-preview.1` and a JSON body.
  - The body holds filters of `criteria`: `filterType` 7 is the name, 4 the id, 8 the target (`Microsoft.VisualStudio.Code`), and 12 an exclusion bitmask. It also holds a page, a sort, and `flags`, which choose the fields returned.
  - The answer depends on the body. `GET` on the same path answers `400`.
- **An extension in the answer:** its id and versions. Each version has:
  - `version`, `targetPlatform` and `properties` (the engine, dependencies, pre-release);
  - `assetUri` and `files`, one per asset type.
  - The asset types listed for a version: `Code.Manifest`, `Content.Details`, `Content.License`, `Icons.Default`, `VSIXPackage`, `Content.Changelog`, `VsixManifest`, `VsixSignature`, `PublicKey`.
- **Assets:** `GET /vscode/asset/<namespace>/<name>/<version>/<asset type>?targetPlatform=<platform>`.
- **The control list:** a JSON file of malicious and deprecated extensions, at the client's `controlUrl`.

## 4. What clients fetch: VSCodium 1.143.17232

- **The gallery** is set in `product.json`:
  - `extensionsGallery.serviceUrl = https://open-vsx.org/vscode/gallery`;
  - `itemUrl`, and `latestUrlTemplate = …/vscode/gallery/{publisher}/{name}/latest`;
  - `controlUrl = https://raw.githubusercontent.com/EclipseFdn/publish-extensions/refs/heads/master/extension-control/extensions.json`.
- **`codium-server --install-extension redhat.vscode-yaml`** was recorded through a logging TLS relay, in a network namespace with only loopback. The site CA was given as `NODE_EXTRA_CA_CERTS`. It made these requests:
  1. `POST /vscode/gallery/extensionquery`, by name, with the target and flags: `{"filters":[{"criteria":[{"filterType":7,"value":"redhat.vscode-yaml"},{"filterType":8,"value":"Microsoft.VisualStudio.Code"},{"filterType":12,"value":"4096"}],"pageNumber":1,"pageSize":1,"sortBy":0,"sortOrder":0}],…}`;
  2. the same `POST`, by the extension's UUID (`filterType` 4);
  3. `GET /vscode/asset/redhat/vscode-yaml/2.0.0/Microsoft.VisualStudio.Code.Manifest?targetPlatform=universal`, twice;
  4. `GET` the control list on `raw.githubusercontent.com`;
  5. `GET /vscode/asset/…/Microsoft.VisualStudio.Services.VSIXPackage?redirect=true&targetPlatform=universal&install=true`.
- **It took 2.0.0, the latest stable,** not the pre-release.
- **No signature was fetched:** this build did not verify the extension.
- **No other name was asked for** during the install.
- Other Open VSX clients (code-server, Theia, Eclipse Che) were not traced.

## 5. A second upstream: Microsoft's Visual Studio Marketplace

The Marketplace serves VS Code itself, and speaks the protocol of §3 at other addresses.

### 5.1 Its terms

The terms of December 2026, §3, read on 2026-12-30:

- **No scraping:** "you may not access, search, obtain or attempt to obtain any Offerings … through any means other than directly from Microsoft's publicly supported interfaces (for example, harvesting, reverse-engineering, 'spidering' or 'scraping' …, whether automated or not, is prohibited)."
- **Scope:** "Marketplace Offerings are intended for use only with In-Scope Products and Services": Visual Studio, Visual Studio Code, GitHub Codespaces and Azure DevOps (§1). Offerings published by Microsoft or GitHub may not be used in any other product.
- **No mirror or feed**, even under the security-research exception (§3.c): "you may not use Permitted Data or any Offering to create or operate a catalog, repository, mirror or feed of Offerings. This includes using a curated catalog or repository as a source from which Visual Studio Code installs or updates extensions … Customers who want to connect a curated catalog of extensions to Visual Studio Code must use Private Marketplace."
- **Microsoft's own route, the Private Marketplace** (enterprise page, read 2026-12-30):
  - a stateless Docker container that can upstream or rehost public extensions, "including in air-gapped environments";
  - clients need VS Code 1.99 or later and "a signed-in account with an active GitHub Enterprise, GitHub Copilot Enterprise, or GitHub Copilot Business subscription";
  - "Rehosting extension files does not remove the subscription and sign-in requirements." Whether that sign-in works without a route out was not checked.
- **The owner's position (2026-12-30):** the terms bind whoever uses the service. They are not law, and they do not stop `agm` from understanding the protocol or being able to build a mirror. An operator who runs one is solely responsible for its use (DESIGN §13).
- **Offline without a marketplace:**
  - VS Code installs a `.vsix` file with `code --install-extension <file>`;
  - on Windows, it silently installs the `.vsix` files in a `bootstrap\extensions` folder at first launch.

### 5.2 Its addresses

Read on 2026-12-30 with the query of §4 and one count query:

- **The gallery:** `POST https://marketplace.visualstudio.com/_apis/public/gallery/extensionquery`.
  - The answer is `Cache-Control: no-cache, no-store, must-revalidate`.
  - 133,541 extensions answer the target filter; `ms-python.python` is first by installs.
  - A version's `targetPlatform` is absent for universal.
  - A version's properties include `Microsoft.VisualStudio.Services.VsixSha256`, the package's SHA-256.
  - With `flags` 950, it lists only the newest version per target platform: for `ms-vscode.cpptools`, 1.36.0, a pre-release, on nine platforms.
- **Assets are on per-publisher hosts:**
  - `https://<publisher>.gallerycdn.vsassets.io/extensions/<publisher>/<name>/<version>/<timestamp>/<asset type>` (the CDN, `assetUri`);
  - `https://<publisher>.gallery.vsassets.io/_apis/public/gallery/publisher/<publisher>/extension/<name>/<version>/assetbyname/<asset type>` (`fallbackAssetUri`).
  - A site would answer a name per publisher: a wildcard under both domains.
- **Other hosts in VS Code's `product.json` (1.151.1):**
  - `www.vscode-unpkg.net` and `<publisher>.vscode-unpkg.net` (`nlsBaseUrl`, `resourceUrlTemplate`, `extensionUrlTemplate`);
  - `main.vscode-cdn.net` (`controlUrl`, the control list; `mcpUrl`);
  - `accessSKUs` lists the Copilot seats that open the Private Marketplace.

### 5.3 What VS Code 1.151.1 fetches

`code-server --install-extension redhat.vscode-yaml` (Microsoft's server build) ran in the same lab, with each Marketplace name pointed at the relay. It made these requests:

1. `POST /_apis/public/gallery/extensionquery`, by name, with the body of §4 plus `"assetTypes":[],"flags":950`;
2. the same `POST` again;
3. `GET` the manifest on `redhat.gallerycdn.vsassets.io/…/2.0.0/1792115195409/Microsoft.VisualStudio.Code.Manifest`, twice;
4. `GET main.vscode-cdn.net/extensions/marketplace.json`, the control list;
5. `GET` the package on the fallback host, `…/assetbyname/Microsoft.VisualStudio.Services.VSIXPackage?redirect=true&install=true`;
6. `GET …/Microsoft.VisualStudio.Services.VsixSignature`.

- It took 2.0.0, the latest stable, and installed it.
- **The signature is checked offline:** `vsce-sign` ships in VS Code (`node_modules/@vscode/vsce-sign`), and no request followed the signature's.
- **The signature is required:** answered with `404`, the install failed (exit 1, an unzip error on the empty answer). A mirror must carry each version's `VsixSignature`.

## 6. A third source: `.vsix` files from GitHub releases

Some extensions are not on Open VSX but publish their `.vsix` as GitHub release assets. `ms-vscode.cpptools` is one: Open VSX answers `404` for it, and Microsoft publishes it at `github.com/microsoft/vscode-cpptools/releases`. Its release `v1.35.6` (2026-11-02, the latest not marked pre-release) was read on 2026-12-30.

- **Each platform has three assets:** `cpptools-<platform>.vsix`, `cpptools-<platform>.manifest` and `cpptools-<platform>.signature.p7s`.
  - The GitHub API gives each asset a `digest` (`sha256:…`). The three linux-x64 files matched theirs.
  - **The same file as the Marketplace:** for 1.36.0 linux-x64, GitHub's digest equals the Marketplace's `VsixSha256`.
  - **The signature's halves:** the `.manifest` is byte for byte the `.signature.manifest` inside the Marketplace's `VsixSignature` for 1.35.6 linux-x64. The Marketplace's `.signature.p7s` is larger: 19,606 bytes against 10,678.
- **What the signature is,** from `vsce-sign verify --verbose` (`@vscode/vsce-sign` 2.1.1, shipped in VS Code):
  - The `.signature.manifest` holds the whole package's SHA-256 and one digest per zip entry.
  - The `.p7s` is the publisher's primary signature over it, with a timestamp.
  - The Marketplace's copy adds a "repository countersignature". `vsce-sign`'s policy accepts it as `NotPresent`.
  - A `VsixSignature` asset is a zip of `.signature.manifest` and `.signature.p7s`.
- **Tested with a stand-in gallery**, built from the GitHub `.vsix` alone (a script in the lab, not `agm`). It answered `extensionquery` on `marketplace.visualstudio.com` with metadata read from the package's `extension.vsixmanifest` and `package.json`, served the assets from the package, and served an empty control list on `main.vscode-cdn.net`. VS Code server 1.151.1 ran `--install-extension ms-vscode.cpptools` in a namespace with only loopback. The runs:

  | Run | Signature listed | Result |
  |---|---|---|
  | A | none | refused: `SignatureVerificationFailed`, `NotSigned` |
  | B | the zip of GitHub's `.manifest` and `.signature.p7s` | installed 1.35.6, verified |
  | C | the Marketplace's own `VsixSignature` (control) | installed |
  | E | B with one digit of the manifest's package hash changed | refused: `PackageIntegrityCheckFailed` |
  | A″ | none, `"extensions.verifySignature": false` in the server's settings (`data/Machine` and `data/User`) | installed, unverified |

  - Two flipped bytes in GitHub's `.p7s` landed in the timestamp. `vsce-sign` then reported the timestamp as `NotPresent` and still passed, so the timestamp is optional.
- **Why A is refused:** VS Code builds its gallery manifest from `product.json`'s `extensionsGallery` with `signing.allPublicRepositorySigned: true` (`out/server-main.js`). It then refuses `NotSigned` unless `extensions.verifySignature` is `false`. The setting was not read from `data/Machine` alone; which of the two files took it was not isolated.
- **VSCodium** fetched no signature for an Open VSX extension (§4), so an unsigned `.vsix` would presumably install there; this was not tried.
- **Other projects:** whether they publish signature halves like Microsoft's was not surveyed. Most probably publish only the `.vsix`.

### 6.1 Files fetched at first start: CodeLLDB

Some extensions download more files when they first start. CodeLLDB (`vadimcn.vscode-lldb`) is one, read on 2026-12-30:

- **The registries hold a bootstrap.**
  - Open VSX and the Marketplace both list 1.12.3 only as universal. The Marketplace's last version for a platform is 1.11.0 (linux-x64).
  - Open VSX's package (93,774 bytes, its `.sha256` checked) is byte for byte the release's `codelldb-bootstrap.vsix`.
  - It holds `extension.js`, `package.json` and documentation, but no debugger.
- **The GitHub release `v1.12.3`** (2026-08-23) also has one package per platform, 45–56 MB each, with GitHub digests but no signature halves: `codelldb-{linux-x64,linux-arm64,linux-armhf,darwin-x64,darwin-arm64,win32-x64}.vsix`.
  - `codelldb-linux-x64.vsix` (digest checked) is the complete extension: the same id and version, `TargetPlatform="linux-x64"`, 988 entries with `adapter/`, `lldb/` and `extension/platform.ok`.
- **What the bootstrap does,** from its `extension.js`:
  - **When:** it activates on `onStartupFinished` and returns if `platform.ok` exists in its directory.
  - **The URL:** `package.json`'s `config.platformPackages` gives `https://github.com/vadimcn/codelldb/releases/download/v${version}/${platformPackage}`, with a file per `<os>-<arch>` (`win32-ia32` takes the x64 one). No setting changes it.
  - **The download:** Node's `https`, following up to ten redirects. It refuses any `Content-Type` but `application/octet-stream`, and checks no hash.
  - **The install:** it installs the file with `workbench.extensions.command.installFromVSIX`, replacing itself.
  - **On failure:** it tells the user to download the package by hand and use "Install from VSIX…".
- **What a site can do:**
  1. **Serve the URL.** The registry's bootstrap is served with its signature, and a `github-release` repository of `vadimcn/codelldb` carries the platform packages for the bootstrap's version. `agm serve` answers `github.com/…/releases/download/…` with the bytes directly, and as `application/octet-stream`, since `.vsix` is not in its type table (`crates/agm-serve/src/lib.rs`, `CONTENT_TYPES`).
     - The bootstrap needs no change.
     - `agm` checks GitHub's digest online, which the bootstrap itself does not.
     - The platform package is installed as a local file. Whether VS Code checks a signature on that path was not tested.
  2. **List the platform packages in the gallery** as the platform versions of `vadimcn.vscode-lldb`, from the release (§6). The client then installs the complete extension at once, and `platform.ok` stops the bootstrap.
     - The packages have no signature, so VS Code refuses them unless `extensions.verifySignature` is off (§6, runs A and A″).
     - Whether VS Code prefers a platform version over a universal one of the same version, when both are listed, was not tested.
  - Either way, the bootstrap's version and the release's tag must match: the kind would take both for the same version.
- **Not traced:** activating an extension needs a running editor window, which the lab does not have. This section rests on reading the code and the packages.
- **Other extensions** that download at first start were not surveyed. The cases to expect:
  - downloads declared in `package.json` (`runtimeDependencies`, with URLs and hashes, readable online);
  - GitHub releases (clangd), served by the `github-release` kind;
  - package managers (Go's `go install`, Python's `pip`, Maven, npm), covered only where `agm` has a kind;
  - the VS Code Server that Remote-SSH, WSL and Dev Containers fetch per commit from `update.code.visualstudio.com`;
  - settings pointing at a local binary, as a last resort.
  The site's wishlist catches misses on mirrored hosts only.

## 7. What other tools do

- **For Open VSX:** `openvsx-server` in mirror mode; Coder's `code-marketplace` (for code-server and VSCodium); Red Hat OpenShift Dev Spaces's embedded Open VSX; Posit Package Manager's offline downloader. These come from their documentation, found by search on 2026-12-30; none was run.
- **For the Marketplace:** Microsoft's Private Marketplace (§5.1).

## 8. Consequences for `agm`

These are notes for the decision of DESIGN §13; nothing here is built.

- **An `openvsx` kind**, for VSCodium, code-server, Theia, Eclipse Che and other editors that use Open VSX:
  - **Selection:** extension ids pinned, each with its dependencies and extension packs. For each, the latest stable version compatible with the clients' `engines.vscode`, per target platform (`universal`, `linux-x64`, `win32-x64`, …).
  - **Integrity:** the published `.sha256`, and the registry's signature, checked online against its public key.
  - **Serving is new:** the gallery is a `POST` query API whose answer depends on the request body. `agm serve` answers only files today. It would need a small gallery responder computing answers from the snapshot's metadata, and would serve the asset URLs as files. The static tree could not answer the query.
  - **The control list** (`raw.githubusercontent.com`) is a file, which the `git` kind's raw serving or an `http` repository could carry.
  - **Licences:** each extension has its own, and some are not free. The selection should say which it carries.
  - **Holes:** an install is one `.vsix` plus its dependencies, and a missing one fails that install.
- **`.vsix` files from GitHub releases** as a third source of the same gallery (§6):
  - **Configuration:** the operator names the repository, the asset per target platform, and a tag or the newest release not marked pre-release.
  - **The gallery entry** is built from the package's own `extension.vsixmanifest` and `package.json`.
  - **Integrity:** GitHub's `digest`, checked online. Trust rests in the repository's owner.
  - **Signatures:** where the release publishes the signature's two halves, the site zips them into the `VsixSignature` asset, and VS Code verifies it as it does the Marketplace's (§6, run B). Without them, VS Code refuses the install unless each client sets `extensions.verifySignature` to `false` (runs A and A″).
  - **First-start downloads** (§6.1): a release that an extension downloads from is carried by the `github-release` kind at its URL; an extension's platform packages can instead be listed in the gallery.
  - **Names:** the id in `package.json` is only a claim. An id that another source of the same site also offers is refused unless the configuration says which source wins.
- **The Marketplace as a second upstream** of the same kind, sharing the gallery responder:
  - **The site answers** the gallery on `marketplace.visualstudio.com`, the assets on the two per-publisher domains (the CDN path keeps upstream's timestamp), and the control list on `main.vscode-cdn.net`.
  - **Integrity:** the answer's `VsixSha256`, checked online. VS Code itself checks each package against its `VsixSignature`, offline, and the mirror carries both unchanged.
  - **Its terms** (§5.1) forbid this use. The operator who runs it answers for that, as the owner decided (DESIGN §13), and the docs say so where the upstream is configured.

## 9. Checking against the real thing

- **L1:** none yet.
- **By hand, 2026-12-30:**
  - Open VSX's API, files, `.sha256` and `.sigzip` read with `curl`, and its gallery `POST` sent once by hand;
  - `codium-server --install-extension` run behind the logging TLS relay of `docs/refs/rpm.md` §6, extended to relay `POST`;
  - Microsoft's terms (the PDF, its text extracted with `pypdf`) and enterprise page read;
  - the Marketplace's gallery queried by hand twice (one extension, one count);
  - Microsoft's VS Code server 1.151.1 traced installing one extension, then again with its signature missing;
  - `ms-vscode.cpptools` 1.35.6 from its GitHub release: digests checked, the Marketplace's signature for it fetched once to compare, `vsce-sign verify` run on the signature and four tampered ones, and VS Code 1.151.1 run against a stand-in gallery five times (§6);
  - CodeLLDB 1.12.3 from Open VSX, the Marketplace's answer and its GitHub release: the bootstrap's `extension.js` and `package.json` read, the linux-x64 package listed (§6.1).

## 10. Watch and open points

- **Open VSX:**
  - Its terms of use, read in full, for a mirror of chosen extensions.
  - Its rate limits and managed tier.
  - The `.sigzip` scheme: what `.signature.sig` signs, and with which key.
  - Which editors verify Open VSX signatures.
- **Release files:** which projects publish signature halves with their `.vsix`; whether VSCodium installs an unsigned `.vsix` from a site gallery.
- **First-start downloads:** a survey of the most-installed extensions; a trace of CodeLLDB's bootstrap against a site, in a real editor window; whether VS Code checks a signature on `installFromVSIX`, and whether it prefers a platform version to a universal one.
- **Clients:**
  - How often a client re-queries for updates, and what a site's gallery must answer for search.
  - VSCodium's `product.json` gallery settings.
- **The Marketplace:**
  - Its terms (dated) and the Private Marketplace's requirements.
  - Whether the Private Marketplace's sign-in can work on a network with no route out.

## 11. Verification log

- **2026-12-30, by hand (R101):**
  - Open VSX read live, and VSCodium's server build traced installing `redhat.vscode-yaml`;
  - `ms-vscode.cpptools` served from its GitHub release through a stand-in gallery to VS Code 1.151.1: verified with the release's signature halves, refused unsigned;
  - CodeLLDB 1.12.3's bootstrap and linux-x64 package read: the first-start download from GitHub (§6.1);
  - the Marketplace's terms read, its protocol read, and VS Code 1.151.1 traced, at a single user's volume;
  - no code follows yet.
