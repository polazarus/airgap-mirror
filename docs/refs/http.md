# HTTP fetching, for `agm`

**Status:** the `http` kind (phase 1a), and the fetch path every other kind uses (DESIGN §3.5). Last verified 2026-12-15 (§9). The choices are in DESIGN §3.5 and §11.3 ("`agm sync`"); the fetch index's format in protocol §3.3.

## 1. Official references

- [RFC 9110](https://www.rfc-editor.org/rfc/rfc9110), HTTP Semantics: validators `Last-Modified` (§8.8.2) and `ETag` (§8.8.3), strong and weak comparison (§8.8.3.2); conditional requests `If-None-Match` (§13.1.2), `If-Modified-Since` (§13.1.3), `If-Range` (§13.1.5); range requests (§14); `206 Partial Content` (§15.3.7), `304 Not Modified` (§15.4.5), `416 Range Not Satisfiable` (§15.5.17).
- [RFC 9111](https://www.rfc-editor.org/rfc/rfc9111), HTTP Caching: what a `304` updates.

## 2. What upstream hosts send

Response headers of one `HEAD` per host on 2026-12-15 (`curl -sIL`):

| URL | `ETag` | `Last-Modified` | `Accept-Ranges` |
|---|---|---|---|
| `deb.debian.org/debian/dists/trixie/InRelease` | strong | yes | `bytes` |
| `security.ubuntu.com/ubuntu/dists/resolute-security/InRelease` | strong | yes | `bytes` |
| `index.crates.io/config.json`, `index.crates.io/se/rd/serde` | strong | yes | `bytes` |
| `static.crates.io/crates/syn/syn-3.0.10.crate` | strong | yes | `bytes` |
| `static.rust-lang.org/dist/channel-rust-stable.toml` | strong | yes | `bytes` |
| `files.pythonhosted.org/packages/source/r/requests/requests-2.32.3.tar.gz` | strong | yes | `bytes` |
| a GitHub release asset (after the redirect to its storage host) | strong | yes | `bytes` |

So every host `agm` fetches from today offers a strong validator and ranges: interrupted downloads resume, and revalidation is a `304`.

## 3. What `agm` does with it

- **Revalidation:** the fetch index keeps each URL's `ETag` and `Last-Modified` and sends them back; a `304` keeps the entry (DESIGN §3.5). It is a table of the online store since R72; `agm debug fetch-index <repository>` prints it.
- **Resumption:** an interrupted download continues with `Range` and `If-Range`, using the strong `ETag` (or `Last-Modified`) of the response that started it, so a changed file starts over whole, never spliced; a `200` to a range request, or a `206` from another offset, starts over (RFC 9110 §13.1.5, §14). A download with no validator is not resumed.
- **At once:** an `http` repository's URLs are asked as one batch through the fetch engine, up to `[sync] fetch_concurrency` per host and 64 over all, each URL once (R61, DESIGN §3.5); the fetch index is written in the order of the configuration, whatever order the answers came in. Connections are kept alive per host for the whole sync.
- **Only `https://`** URLs are fetched, except where a kind decides otherwise (none today).

## 4. Other tools

Not compared: every mirror tool uses its HTTP library's behaviour.

## 5. Consequences for `agm`

Covered by §3; a host that sends no validator would make every sync download its files again, and the verification log would show it.

## 6. Checking against the real thing

- **L1:** `agm_src_http::downloads` tests (`304`, conditional headers, a resumed prefix, a `206` from another offset or a whole object refused) and `agm_online::sync` tests (`an_interrupted_download_resumes_where_it_stopped`, `a_changed_object_starts_over`, `a_download_without_a_validator_is_not_resumed`, and `many_hosts_stay_within_both_limits` for the limits) against a local HTTPS server.
- **L3:** every real sync goes through this path; the table of §2 is rerun with `curl -sIL <url> | grep -i '^etag\|^last-modified\|^accept-ranges'` on each host a new kind adds.

## 7. Watch

- A host moving to another CDN (a change of `ETag` format shows it in the fetch index); a host dropping `Accept-Ranges`.

## 8. Open points

None.

## 9. Verification log

- 2026-12-14, L3 (D4): a real sync from crates.io through this path; resumption is checked at L1 only.
- 2026-12-15: the table of §2 measured.
