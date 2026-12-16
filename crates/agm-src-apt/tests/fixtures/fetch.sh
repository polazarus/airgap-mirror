#!/bin/sh
# Fetch one suite's complete metadata, pinned to a date, for the apt tests
# that need it (task B3; docs/refs/apt.md §1.2, §4.3). Tests read the cache that
# AGM_APT_FIXTURES names and skip without it.
#
#   fetch.sh <cache-dir> [debian|ubuntu|all]
#
# For each suite: dists/<suite>/InRelease, then, for main and amd64 (with
# `all`), one variant of every index InRelease lists — the first of xz, gz,
# bz2, else the uncompressed one — each checked against the size and SHA-256
# that InRelease gives. Nothing is decompressed; `pool/` is not fetched.
# InRelease's signature is not checked here: that is agm's job, and its
# tests do it.
#
# Needs curl, awk and sha256sum. Re-running skips files already correct.
set -eu

DATE=20261214T000000Z

cache=${1:?usage: fetch.sh <cache-dir> [debian|ubuntu|all]}
which=${2:-all}

# fetch <base-url> <suite> <dir-name>
fetch_suite() {
    base=$1 suite=$2 dir=$cache/$3/dists/$suite
    mkdir -p "$dir"
    curl -fsSL --retry 3 -o "$dir/InRelease" "$base/dists/$suite/InRelease"
    # The SHA256 section, then the paths this test set keeps, then one
    # variant per index: the first of xz, gz, bz2, else the plain file.
    awk '
        /^SHA256:/ { in_sha = 1; next }
        /^[^ ]/    { in_sha = 0 }
        in_sha && NF == 3 { print $1, $2, $3 }
    ' "$dir/InRelease" |
    awk '
        # main only (Ubuntu also lists Contents at the top of the suite)
        $3 !~ /^main\// && $3 !~ /^Contents-/ { next }
        $3 ~ /[.]diff\/|\/by-hash\// { next }
        # every architecture a path names must be amd64 or all; this also
        # leaves out Debian's Contents-source (95 MB for main, B21), so the
        # sync test runs Debian without `contents`
        {
            rest = $3; keep = 1
            while (match(rest, /(binary|Contents|Components|Commands|installer)-(udeb-)?[a-z0-9]+/)) {
                token = substr(rest, RSTART, RLENGTH); rest = substr(rest, RSTART + RLENGTH)
                arch = token; sub(/.*-/, "", arch)
                if (arch != "amd64" && arch != "all") keep = 0
            }
            if (!keep) next
            base = $3; ext = ""
            if (base ~ /[.](xz|gz|bz2)$/) { ext = base; sub(/.*[.]/, "", ext); sub(/[.](xz|gz|bz2)$/, "", base) }
            rank = (ext == "xz") ? 1 : (ext == "gz") ? 2 : (ext == "bz2") ? 3 : 4
            if (!(base in best) || rank < best[base]) { best[base] = rank; line[base] = $0 }
        }
        END { for (b in line) print line[b] }
    ' | sort -k3 |
    while read -r sha size path; do
        file=$dir/$path
        if [ -f "$file" ] && [ "$(wc -c < "$file")" -eq "$size" ] &&
            [ "$(sha256sum "$file" | cut -d' ' -f1)" = "$sha" ]; then
            continue
        fi
        mkdir -p "$(dirname "$file")"
        curl -fsSL --retry 3 -o "$file" "$base/dists/$suite/$path"
        if [ "$(wc -c < "$file")" -ne "$size" ] ||
            [ "$(sha256sum "$file" | cut -d' ' -f1)" != "$sha" ]; then
            echo "fetch.sh: $suite/$path does not match InRelease" >&2
            exit 1
        fi
    done
}

case $which in
debian | all)
    fetch_suite "https://snapshot.debian.org/archive/debian/$DATE" trixie debian
    fetch_suite "https://snapshot.debian.org/archive/debian-security/$DATE" trixie-security debian-security
    ;;
esac
case $which in
ubuntu | all)
    fetch_suite "https://snapshot.ubuntu.com/ubuntu/$DATE" resolute ubuntu
    fetch_suite "https://snapshot.ubuntu.com/ubuntu/$DATE" resolute-security ubuntu
    ;;
esac
echo "$DATE" > "$cache/DATE"
