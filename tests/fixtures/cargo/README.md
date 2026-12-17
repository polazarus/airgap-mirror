# crates.io fixtures (A1)

Fetched by hand, once, on 2026-12-12, from the crates.io sparse index and
from two real `Cargo.lock` files. The tests in `agm-src-cargo` read these
files and nothing in them reaches the network.

The files are the upstream bytes: newline-delimited JSON for the index
files, TOML for the lockfiles. Do not edit or reformat them — the point of a
fixture is that it is what upstream published. To refresh, fetch the same
URLs again; the tests check the shapes below, not the versions.

| File | URL | What it is here for |
|---|---|---|
| `config.json` | <https://index.crates.io/config.json> | the index's own configuration, carried in every snapshot as a structural leaf (protocol §3.3); it must parse as CJSON and name `dl` and `api` |
| `serde.json` | <https://index.crates.io/se/rd/serde> | the common shape: yanked versions, optional and target-specific dependencies, no `features2` |
| `tokio.json` | <https://index.crates.io/to/ki/tokio> | `features2` with `dep:` entries |
| `syn.json` | <https://index.crates.io/3/s/syn> | a three-letter name (`3/s/syn`), `features2` |
| `cc.json` | <https://index.crates.io/2/cc> | a two-letter name (`2/cc`), `features2` |
| `openssl.json` | <https://index.crates.io/op/en/openssl> | renamed dependencies (`"package":"openssl-sys"`), target-specific and optional ones |
| `proc-macro2.json` | <https://index.crates.io/pr/oc/proc-macro2> | part of `syn`'s closure (A4) |
| `quote.json` | <https://index.crates.io/qu/ot/quote> | part of `syn`'s closure (A4) |
| `unicode-ident.json` | <https://index.crates.io/un/ic/unicode-ident> | part of `syn`'s closure (A4) |
| `syn-3.0.10.crate` | <https://static.crates.io/crates/syn/syn-3.0.10.crate> | the real `.crate` of `syn`'s selected version (A5), so the sync's `cksum` check is against real bytes |
| `proc-macro2-1.0.107.crate` | <https://static.crates.io/crates/proc-macro2/proc-macro2-1.0.107.crate> | the same, for `proc-macro2` |
| `quote-1.0.47.crate` | <https://static.crates.io/crates/quote/quote-1.0.47.crate> | the same, for `quote` |
| `unicode-ident-1.0.27.crate` | <https://static.crates.io/crates/unicode-ident/unicode-ident-1.0.27.crate> | the same, for `unicode-ident` |
| `db-dump.tar.gz` | a slice of <https://static.crates.io/db-dump.tar.gz>, cut by hand | the shape of the crates.io database dump for A7: one `db-dump-2026-12-13/crates.csv` with a realistic header, five rows, and a description holding a comma and escaped quotes |
| `db-dump-2026-12-17.tar.gz` | written by `make-db-dump.py`, with the members, order and headers of the real dump of 2026-12-17 | the popularity list of E1: four crates, one without a download count and one without versions, five versions (one yanked), a quoted description and readme over several lines, daily downloads on the window's first day and the day before, and members to skip |
| `Cargo.lock.v3` | <https://raw.githubusercontent.com/BurntSushi/ripgrep/13.0.0/Cargo.lock> | lockfile format 3, crates.io sources |
| `Cargo.lock.v4` | <https://raw.githubusercontent.com/BurntSushi/ripgrep/669cb4c755db20b26c3af3d923c042ae224c7496/Cargo.lock> | lockfile format 4, crates.io sources; pinned to the commit, since `master` moves |

Sizes at the fetch: about 2.1 MiB together (the index files are 76 B to
870 KiB). Every index file carries at least one yanked version, so that the
plan's rule "a yanked version only when a pin names it" (DESIGN §7.3) is
tested against real data rather than a hand-written line.

The `syn`, `proc-macro2`, `quote` and `unicode-ident` files were fetched
on 2026-12-13 for A4: together they are `syn`'s whole closure (four crates),
so the closure test needs no network and no other file. `syn` was chosen over
a larger crate because a real closure is big: following every optional
dependency (DESIGN §7.3), `tokio` 1.54 alone reaches about a hundred crates,
11 MB of index files, which is too much for this directory.

The four `.crate` files are cargo packages (binary tarballs), about 450 KB
together, fetched on 2026-12-13: they serve as the upstream of the A5 test,
which checks each download against the `cksum` the index files above give.
`db-dump.tar.gz` (555 bytes) is a hand-cut slice of the real database dump,
not a download: the real one is 2.3 GiB (DESIGN §9.5), far too large for git,
and A7's reader only needs one `crates.csv` with the real columns.
`db-dump-2026-12-17.tar.gz` (1.1 KB) is made, not cut: `make-db-dump.py`
writes it from rows chosen for the cases above, byte for byte the same each
run, and `db_dump`'s golden popularity list is worked out from them by hand.

**What is not here.** No fetched crate has its *newest* version yanked, nor
every version yanked: those are rare, and hunting one would make the fetch
depend on the day. A4's resolution rule "fall back to the newest version
that is not yanked" is therefore tested with a synthetic entry in the same
shape, beside these real files. `serde.json`'s yanked versions are old ones,
which is the common case.

A4 builds the registry and the closure from these files (the `package`,
`target`, `features2` and `dep:` fields); A3 reads the lockfiles; A6 plans
the snapshot with them; A5 serves them from the test's HTTPS server as the
upstream.
