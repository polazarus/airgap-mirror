# Proposal: documents that scale

*Status: proposed and accepted 2026-12-18 as recommended, with the owner's change to Part A: fields in the order each format declares, not sorted (DESIGN §12, decision 43; protocol §1). The tasks are R70–R77. The text below is the proposal as accepted; where the owner's change replaced it, it says so. It comes from the owner's challenge of the same day: should large documents be more linear (JSON Lines or the like), and should CJSON be a real serde serialisation? And from what E11 and E12 measured. Parts A and B change no format that crosses the gap; Part C changes the protocol and is the owner's call. §9 is the review of this proposal.*

## 1. Why

A full cargo mirror (decision 36) has about 4.1 million versions. E8 to E12 run it on a 1-in-10 sample (409,032 versions); the whole registry is about ten times each figure.

| Document | Bytes at 1 in 10 | At full size | Measured cost |
|---|---|---|---|
| `fetch-index/1`, online | 86 MB (190 B a URL) | 0.9 GB | its text whole when read; each URL kept twice until E11 |
| `cargo-selection/2`, online | 58 MB (141 B a version) | 0.6 GB | read as a JSON tree: about 540 MiB (plan, before E12) |
| `cargo-ages/1`, online | 22 MB | 0.2 GB | written through a JSON tree: 160 MiB (before E12) |
| `volume/1`, signed, crosses the gap | 66 MB (160 B a file) | 0.7 GB per volume | 158 MiB to read and parse at import; read with no bound |
| a history's transition record, store | about the volume's `files` | 0.6 GB a release | written whole (export, 250 MiB peak at 1 in 10) |

Some of the cost is not in the documents. In E12, export held the bytes of every structural blob, about 1 GB. Import builds the site's overlay, 1.65 GB. E12 handles both.

The document costs come from three habits:
- every document is parsed into a `serde_json::Value` tree, then read field by field;
- most documents are read or written whole;
- some state that changes a little at a time is one file, rewritten whole.

The line syntax is not the problem. JSON and JSON Lines parse at the same speed. What costs is the tree, and the whole-document read.

## 2. Three questions, kept apart

1. **Canonical bytes.** Protocol §1 requires CJSON "wherever bytes are hashed": roots, `volume.json` (signed), a transition (its `tid`), a trust statement's body. This rule is sound and stays. It does not require a tree. A canonical writer can sort each object's keys and stream every array: E11 does this by hand for the selection and the fetch index.
2. **Shape.** Is a document one object, a stream of records, or rows in the store? This depends on how the document is used: whether it is hashed, how it grows, and whether it changes a little at a time. It does not depend on the syntax.
3. **Implementation.** `agm_core::cjson` writes and parses `serde_json::Value` with its own code. Each format then checks its own fields: unknown keys, types, ranges, required fields. About 190 such field reads sit across 15 files (`.get("…")`, `as_str()`, `as_u64()`…), from 29 in `agm-online/src/cargo.rs` to 1 in `static_tree.rs`. It is long, easy to get wrong (E12 had to rewrite `selected_entry` to stream it), and every reader builds the whole tree first. DESIGN §11.1 chose this so that no document is ever hashed in a non-canonical form. That aim is right, and a serde serialiser keeps it (Part A).

## 3. The documents

Twenty-one tags exist today (`grep FORMAT`). The proposal treats them by use:

| Group | Tags | Hashed or signed | Crosses the gap | Grows with | Proposal |
|---|---|---|---|---|---|
| Small and signed or hashed | `snapshot/1`, `snapshot/2`, `trust-statement/1`, `trust/1` | yes | yes | nothing | A: derive, CJSON writer |
| The volume manifest | `volume/1` | signed; `tid` per transition | yes | files per volume | A, then C |
| Reports from sites | `report/1` | no | offline → online, parsed strictly as a security control (protocol §11) | a site's holes and wishlist | A |
| Operator configuration | `trust-groups/1`, `trust-policy/1` | no | sign host | nothing | A; whitespace stays allowed on input |
| Histories | `history/1` (snapshots; the store's `histories` table), transition records (one row each, `transitions` table) | records name a `tid` | no | releases × files | A; B for the records' `files` |
| Online state, large | `fetch-index/1`, `cargo-selection/2`, `apt-selection/2`, `cargo-ages/1` | no | no | URLs, versions | A (streamed); B for the fetch index |
| Online state, small | `cargo-names/1`, `releases/1`, `retired/1`, `trust-statements/1` | no | no | little | A |
| Site state | `state/1`, `static-tree/1` | no | no | holes, generations | A |
| Planning input, line format already | `cargo-popularity/1` | its blob hash | to a sign host | crates, versions | unchanged |
| Upstream JSON | cargo index lines, PyPI, uv, GitHub releases | upstream's | no | upstream | §7: not CJSON |

## 4. Part A: CJSON through serde

**Writing.** Documents become `#[derive(Serialize)]` types. They are written with `serde_json::Serializer::with_formatter(writer, CjsonFormatter)`, where `CjsonFormatter` is agm-core's own `serde_json::ser::Formatter`:
- no whitespace;
- `write_f32`/`write_f64` fail, a negative `write_i*` fails, and `write_u64` above 2^53 − 1 fails;
- it writes the escapes itself, as JCS specifies.

*As proposed,* fields were to stay sorted, declared in sorted order and checked by the formatter, since a formatter cannot reorder keys. *As decided* (the owner's change): a format declares its fields' order, which is the serde type's declaration order, small fields first and long lists last, so a streaming reader knows what a list belongs to before it begins. A map, an object whose keys are data, is a `BTreeMap<String, _>` and comes out in byte order; no document type holds a `HashMap` or a `HashSet` (clippy's `disallowed-types`). The formatter checks no key order; the golden tests pin each format's bytes, so a field moved by a refactor fails a test. serde_json's string escapes already match JCS (`\b \t \n \f \r`, other control characters as `\u00xx` in lower-case hex, nothing else escaped; `ser.rs` of 1.0.157). The writer takes any `io::Write`:
- a file, through `fsio::write_atomic_with` (E11);
- a hasher, so a `tid` or a bundle id is computed without the bytes;
- a `Vec` for small documents.

Arrays stream whatever their length, because serde calls `serialize_element` per item from an iterator. A list need not be a `Vec`: it can be a type whose `Serialize` walks the store.

**Reading.** `#[derive(Deserialize)]` with `#[serde(deny_unknown_fields)]`, through `serde_json::Deserializer`, from a slice when the document is small and from a bounded reader (`Read::take`) when it comes from transfer media or is large. serde already gives:
- unknown fields and duplicate struct fields refused;
- wrong types refused, including a float where an integer is expected;
- nesting limited to 128 levels, which is `cjson::MAX_DEPTH` today.

Five things still need code:
- **Duplicate keys in maps.** A `BTreeMap` keeps the last silently. Every map field takes a `deserialize_with` that refuses a key seen twice.
- **Integers in range.** A newtype `Int53(u64)` refuses values ≥ 2^53. Every integer field in a hashed document uses it.
- **Semantic checks.** Formats, hashes, timestamps, patterns and "one of" are checked in each type's `TryFrom`, or after the parse, as now. They are the readable half of today's code and stay.
- **Error text.** serde says "unknown field `x`, expected one of …" with line and column. Tests that assert today's wording change with each format.
- **Streaming large arrays.** A `DeserializeSeed` hands each element of a chosen array to a callback, as `ItemSink` does now. It does this from a reader, so neither the text nor the tree is ever whole.

**What canonical input means.** Today's parser accepts non-canonical input (whitespace, any key order): a hash or signature is always over the bytes as received, never over a re-serialisation. That stays true. Only the writer must be canonical.

**What goes away.** `cjson::Value` as the documents' model, `to_cjson_with`, `from_cjson_with`, `ItemSink`, and the hand-written field reading. `cjson.rs` keeps the formatter, `Int53`, the map-key check, and `to_cjson(&Value)` for the few places that really hold a free-form value, if any remain.

**Cost and order.** No new crate: serde and serde_json are in the workspace. The golden tests pin every format's bytes, so formats move one at a time, each a task that keeps its bytes and its tests:
1. the formatter, `Int53` and the map check, with tests against today's `to_cjson` on random values;
2. the large online documents (fetch index, selections, ages);
3. `volume/1` and the transition record, with streamed `files`;
4. the rest.

## 5. Part B: state that changes a little at a time goes into the store

**The fetch index into the online store.** Today it is one document per upstream, read whole at the start of a sync and written whole after each phase. At full size it is about 0.9 GB of text, and a few hundred bytes per URL in memory. As a redb table keyed by `(upstream, URL)`, with the entry as a small value:
- a sync reads the entries it asks about, and writes the ones that changed;
- a `.crate` file and its fetch-index entry go in one transaction. Today a crash between the two leaves an unlisted blob, which GC removes; the change is harmless either way, but now simpler;
- GC and `verify` walk the table in order;
- the format tag becomes the store's format version (`FORMAT_VERSION` 3), with a migration that reads the old file once.

It costs the ability to read the index with `jq`. `agm debug fetch-index <upstream>` could print it as CJSON lines.

**A transition record's `files` as rows.** Records are already one row each (the `transitions` table), but each row holds its whole `files` list: about 0.6 GB per full cargo release, written in one value and read whole to answer one repair line. Proposal: keep the record's head (bases, result, `keep`, `tid`) as its row, and add a `transition_files` table keyed by `(repository, tid, index)`. Then:
- a repair line reads the files it names;
- the export writes the rows as it writes the volume;
- the `tid` is still `H(CJSON of the transition object)`, computed by streaming that object, with the files from the rows, into a hasher (Part A).

**What stays as files.** The selections and the ages are each written once per sync or plan, read once by the next step, and inspected by operators (`--explain`). They stay files, written and read as streams (Part A). The popularity blob is already a line format and stays.

## 6. Part C: `volume.json` at scale

At full size, a seed of a full cargo mirror lists about 4.1 million files: about 0.7 GB of `volume.json`, signed whole. Today the importer reads it with `fs::read`, with no bound (protocol §1 and AGENTS.md ask for a bound on every read from transfer media), checks the signatures over those bytes, then parses them.

**C1, no protocol change (recommended).**
1. Copy `volume.json` from the medium into the site's staging directory, bounded by a limit. The medium may change between two reads; agm's own copy does not.
2. Check each signature over the copy with rPGP's `Signature::verify(key, impl Read)`, which streams (rPGP 0.22, `packet/signature/types.rs`): one pass per signature.
3. Parse the copy as a stream (Part A): the head fields, then each transition with its `files`, handed to the import one entry at a time.

The import then holds what it needs: the payload files by hash, as now (`payload_files`), about 40 bytes each. The limit is `agm import --max-manifest`, with a default of 4 GiB (R77; the site has no settings file, so a flag, as `--pending-retention`): about 25 million files at 160 bytes each, six times a full cargo seed. A limit relative to the volume's size does not work: a manifest costs about 160 bytes per file whatever the file's size, so a volume of 1 KB files needs about 16 % of its size, and one of `.crate` files (222 KB on average) less than 0.1 %.

**C2, `volume/2` (only if C1 is not enough).** Each transition's `files` moves to a file of its own, `files/<tid-hex>.jsonl`: one CJSON object per line, in index order, so a line number is the repair index. `volume.json` names each list by its SHA-256 and line count; the signature covers the names, the hashes cover the lists. Gains over C1:
- the signed manifest stays small, so `sqv` and the operator see it quickly;
- a list can be checked line by line while it is used.

Costs:
- a new major version, with the old one read for a deployment's lifetime;
- the `tid` definition changes;
- the protocol, the golden vectors and `agm check` change;
- a third party verifies two steps instead of one.

C1 gives the same memory bound without these, so C2 waits for a reason C1 cannot meet.

## 7. Where JSON Lines fits

- **Yes, where records are appended or streamed and never hashed as a whole:** an operator-readable dump of a store table (`agm debug …`), a log, and the files lists of C2 if it is ever chosen. Each line is a CJSON object, and lines sorted strictly where order means identity, so duplicates and order are checked in constant memory.
- **No, for small signed or hashed documents.** One canonical object is simpler to sign, hash, specify and check with third-party tools.
- **No, as a fix for memory.** Streaming JSON (Part A) gives the same bound without a second convention.
- **Upstream JSON is not CJSON.** The cargo index is already JSON Lines, read a line at a time. PyPI, uv and GitHub release JSON are parsed today with `cjson::from_cjson`, which refuses floats and integers above 2^53 that upstream is free to publish, and builds a tree. These should be typed serde structs over plain `serde_json`, keeping unknown upstream fields as the kind's reference allows (`docs/refs/`). This also lets a cargo index line be read straight into `CrateEntry`, without a tree per line.

## 8. What the owner decides

1. **Part A:** CJSON documents as serde types, written through a checking formatter and read with derived strict parsing. Recommended.
2. **Part B:** the fetch index and the transitions' `files` as store tables (store format 3). Recommended.
3. **Part C:** C1 now; C2 only if C1 proves insufficient. Recommended.
4. **Upstream JSON:** typed serde over plain `serde_json` (§7). Recommended.

The tasks are:
- R70: the CJSON formatter, `Int53`, the map-key check;
- R71: the large online documents on serde;
- R72: the fetch index as a store table;
- R73: transition `files` as rows;
- R74: `volume/1` read bounded and streamed (C1);
- R75: the remaining formats;
- R76: upstream JSON as typed serde;
- R77: `volume.json` read with a bound now, before R74 (§9, finding 2).

E12 stays as it is (export's structural bytes, the import's overlay). Its hand-written streaming of the selection and the ages is replaced by R71.

## 9. Review

*A review of the draft above, the same day, by its author reading it against the code and the protocol. Each finding says what changed in the draft, or why nothing did.*

1. **The history claim was wrong at first.** The draft said every history is rewritten whole with each record. The code keeps records one row each (`TRANSITIONS_TABLE`, `put_transition`). The real cost is one row holding a whole `files` list. §3 and §5 were corrected.
2. **An unbounded read from transfer media.** `agm-site/src/import.rs` reads `volume.json` with `fs::read`, against protocol §1 and AGENTS.md ("Bound every read from transfer media"). This is a defect today, whatever is decided here. It should be its own task before R74, with a limit chosen now (C1's rule, or a fixed 1 GiB until then).
3. **Double reads of the medium (C1).** Checking a signature in one pass and parsing in another reads the medium twice, and a changed medium or a swapped file could pass the first and feed the second. The draft's first version read the medium twice. C1 now copies into staging first and reads only the copy.
4. **A formatter cannot sort.** Relying on field declaration order is fragile: a refactor that reorders fields would change the bytes. The draft's answer was a per-depth key check in the formatter, with a sorting serializer as the fallback. The owner's change made the declared order the rule itself, so neither is needed; the golden tests pin each format's bytes, so a reordered field fails one.
5. **serde_json's escapes may not stay JCS.** They match today (1.0.157), but serde_json does not promise JCS. Part A's first task tests the formatter against today's `to_cjson` on random strings, including every control character and astral characters. If serde_json's escapes ever differ, the formatter can override `write_char_escape` and `write_string_fragment`, which serde_json lets a formatter do.
6. **JCS key order is UTF-16, not bytes.** They agree for ASCII keys only. The draft's check was to compare in UTF-16 order. With the owner's change a map's keys sort by UTF-8 bytes, which is what a `BTreeMap<String, _>` gives, so there is no order to compute.
7. **Moving the fetch index into the store puts it at the store's risk.** Today the index is a file beside the store. `verify --online` re-fetches a damaged blob by its URL from the index, and that still works with the index in a table: damage to one blob does not touch the table. If the store is lost whole, the histories go with it whatever happens to the index, and the online side has no backup command (`agm backup` is the site's). So the move loses nothing that is not lost already. The draft first named `agm backup` as the cover, which was wrong. Online backup is a gap of its own, outside this proposal.
8. **Is Part B needed once Part A streams?** Streaming bounds the memory of a whole-file read. It does not stop a sync that changes ten URLs from rewriting 0.9 GB. It does not let a repair line read three files without reading 4 million. Part B stays.
9. **Scope.** The draft is about the documents. It says plainly (§1) that the largest single costs E12 found were elsewhere, so the decision is not read as the fix for the full mirror's memory.
10. **Not checked here.** Two things are measured in their tasks, with E8's sample, before they close: the time a migration to store format 3 takes on a large online store, and the memory of writing 4 million small rows per release in one redb transaction. E12's probes show the import's one transaction of 409,032 blobs adds 3 MiB at its commit, which is encouraging but not the same table.
11. **The manifest limit.** The draft first bounded `volume.json` at one byte per thousand bytes of volume. That rule fails for repositories of small files (`http` mirrors, index-heavy kinds): their manifest is a large share of the volume. C1 now uses a fixed, configurable limit (§6).
12. **The count of field reads.** The draft said about 200; the count is 189 sites in 15 files (now "about 190" in §2), including the four upstream parsers (`agm-src-cargo`, `-pypi`, `-uv`, `-ghrel`), which §7 moves to plain serde, not CJSON. Of the 189, 78 are in those four.
