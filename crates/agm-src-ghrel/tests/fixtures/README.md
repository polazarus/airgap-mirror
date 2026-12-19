# Recorded GitHub release fixtures (L1)

Recorded from the F1 study on 2026-12-18 (shell clock 2026-12-19 UTC), with
`curl` 8.14.1, without a token. These bytes are reused from `/tmp/study-gh`;
F2 spent **zero** additional GitHub API calls. Automated tests read them
offline and never contact GitHub or any other network host.

| File | Original URL | Bytes | SHA-256 |
|---|---|---:|---|
| `ripgrep-16.0.0.json` | `https://api.github.com/repos/BurntSushi/ripgrep/releases/tags/16.0.0` | 77,500 | `e5f43802618dd3efa129396a21c4846e3be9f163ff13237021d64a65eac67296` |
| `ripgrep-11.0.0.json` | `https://api.github.com/repos/BurntSushi/ripgrep/releases/tags/11.0.0` | 25,984 | `0116fd735bf6201514cb0be49ae8ff5b7f40fc1cef74479d09e6be5837d4017e` |
| `ripgrep-16.0.0-aarch64-apple-darwin.tar.gz.sha256` | `https://github.com/BurntSushi/ripgrep/releases/download/16.0.0/ripgrep-16.0.0-aarch64-apple-darwin.tar.gz.sha256` (followed the HTTPS redirect) | 109 | `608bc0984b8eccd5093eebaf38ca3407a3447d829f19e0278141bc9b51c13e27` |

The 16.0.0 response has 34 assets with SHA-256 digests; 11.0.0 has 9 assets
with null digests. The end-to-end configuration selects only the recorded
109-byte asset. Total fixture size, including this README, is below 3 MiB.
