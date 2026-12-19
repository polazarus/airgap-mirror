# Real rustup 1.100.1 fixtures

These are unmodified upstream files fetched on **2026-12-19 UTC**. They are
committed as small, offline test inputs; the URLs below are provenance, not
addresses that tests may contact.

| Local file | Exact upstream URL | Bytes | SHA-256 |
|---|---|---:|---|
| `channel-rust-1.100.1.toml` | https://static.rust-lang.org/dist/channel-rust-1.100.1.toml | 893,976 | `5b7037aed7436905b9c8ebc5af92554df9e045408a294a8f08f216ff7687d273` |
| `channel-rust-1.100.1.toml.sha256` | https://static.rust-lang.org/dist/channel-rust-1.100.1.toml.sha256 | 92 | `753fc34bc4b9e3d9aae7e75e2d6fb988b37408dd29e40e6abe854d7038f7009a` |
| `channel-rust-1.100.1.toml.asc` | https://static.rust-lang.org/dist/channel-rust-1.100.1.toml.asc | 801 | `b100f300f29edd54e4d4382497eb260f92ac4c6cc84beabceb1a6867dfa8cdca` |
| `manifests.txt` | https://static.rust-lang.org/manifests.txt | 337,516 | `6a135ac4dab49dd7c46314d58bf22e171654c20994ba8f78d01875eb7630faf6` |
| `rust-analysis-1.100.1-x86_64-unknown-linux-gnu.tar.xz` | https://static.rust-lang.org/dist/2026-11-27/rust-analysis-1.100.1-x86_64-unknown-linux-gnu.tar.xz | 16,308 | `af0ca83f2915f0cd4a75dccb9d0de3194ec6d351797da489b77befa7e045c270` |
| `release-stable.toml` | https://static.rust-lang.org/rustup/release-stable.toml | 40 | `a39f3df708a71755cc5a273d6e6403af82ff0f3194664eb7a0e39a5132da12ad` |
| `rustup-init.sha256` | https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init.sha256 | 80 | `92358821e0f13b0c0050023cf4754ba6f4e2d27da359d36990ff096850139590` |
| `rustup-init.sha256` (shared; no second copy) | https://static.rust-lang.org/rustup/archive/1.29.4/x86_64-unknown-linux-gnu/rustup-init.sha256 | 80 | `92358821e0f13b0c0050023cf4754ba6f4e2d27da359d36990ff096850139590` |
| `rustup-init.exe.sha256` (shared; no second copy) | https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe.sha256 and https://static.rust-lang.org/rustup/archive/1.29.4/x86_64-pc-windows-msvc/rustup-init.exe.sha256 | 65 | `26318d628e779ae64d0dfcbc7d52a336db83912187d1a7b024f93eb007aa2b8b` |
| `rustup-init.sh` | https://sh.rustup.rs/ | 29,915 | `ebecdaf415e016c8f33721c5f8fddcd6bfb50e35a571113ff581baa9de4283a1` |

The current and archived `rustup-init.sha256` responses are byte-identical.
The single flat file `rustup-init.sha256` therefore represents both upstream
paths, avoiding a duplicate while keeping `include_bytes!`/`include_str!`
paths simple. The current and archived Windows `rustup-init.exe.sha256`
responses are also byte-identical and contain only the 64-character binary
hash plus LF (65 bytes), without a filename; the single flat
`rustup-init.exe.sha256` represents both Windows paths. The nine copied
upstream files total 1,278,793 bytes, excluding this README.

## Verification and intentional omissions

- Every copied file was compared byte-for-byte with its downloaded source.
  The archived installer sidecar was also compared with the shared local
  sidecar.
- `sha256sum -c channel-rust-1.100.1.toml.sha256` verifies the channel
  manifest. The component's SHA-256 equals `xz_hash` in
  `pkg.rust-analysis.target.x86_64-unknown-linux-gnu`, and its bytes match the
  manifest's dated `xz_url` listed above.
- `manifests.txt` contains
  `static.rust-lang.org/dist/2026-11-27/channel-rust-1.100.1.toml`.
- The detached `.asc` signature is carried unchanged and unchecked, matching
  the rustup client's behavior. `manifests.txt`, `release-stable.toml`, and
  `rustup-init.sh` have no published hash sidecar; their hashes above record
  the fetched bytes.
- The Linux installer sidecar contains
  `dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13` for
  `rustup-init` in the named `*./` form. The Windows sidecar contains
  `0dc87b5146cae6cc2f7dd73ba0c44d5937cdbb50b3937d6a5bb3b9a8f303876b`
  as a bare hash plus LF. These are expected binary hashes, not the sidecars'
  own SHA-256; the binaries are absent, so this stage does not claim to verify
  them.

Intentionally absent:

- The 21,372,136-byte `rustup-init` binary from both
  https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init
  and
  https://static.rust-lang.org/rustup/archive/1.29.4/x86_64-unknown-linux-gnu/rustup-init.
  Only its shared sidecar is included.
- The approximately 150 MB real toolchain: no large `rustc`, `cargo`,
  `rust-std`, or other toolchain component archives and no unpacked toolchain
  are included. Only the 16,308-byte `rust-analysis` xz component above is
  included; its gzip form is also omitted.
- No generated or artificial fixtures are included in this stage.

**Tests must remain offline.** Read these files with `include_bytes!`,
`include_str!`, or relative filesystem paths. Do not fetch the provenance URLs,
require network access, or depend on `/tmp/agm-f3-probe`.
