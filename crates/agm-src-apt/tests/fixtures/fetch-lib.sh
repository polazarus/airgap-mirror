#!/bin/sh
# Shared fetch helpers for fetch.sh and its offline loopback tests.
# The caller sets log, max_bytes and max_requests. This file is sourced, not
# executed on its own. Log rows are: reported bytes, curl calls + redirects,
# curl status, URL. Retries are disabled; these are curl's reported metadata,
# not a packet-level wire accounting.

# fetch <destination> <url>
# Record metadata even when curl fails. Byte/request guards are AFTER-THE-FACT
# TRIPWIRES, not hard caps: the current response/redirect chain has finished
# and may already have crossed either limit before this function returns 1.
fetch() {
    destination=$1 url=$2
    mkdir -p "$(dirname "$destination")"
    if meta=$(curl -fsSL --retry 0 -o "$destination" \
        -w '%{size_download} %{num_redirects}' "$url"); then
        status=0
    else
        status=$?
    fi
    [ -n "$meta" ] || meta='0 0'
    bytes=${meta%% *}
    requests=$((${meta##* } + 1))
    printf '%s %s %s %s\n' "$bytes" "$requests" "$status" "$url" >> "$log"
    totals=$(awk '{ bytes += $1; requests += $2 } END { print bytes + 0, requests + 0 }' "$log")
    total_bytes=${totals% *}
    total_requests=${totals#* }
    tripwire=0
    if [ "$total_bytes" -gt "$max_bytes" ] || [ "$total_requests" -gt "$max_requests" ]; then
        printf 'fetch.sh: AFTER-THE-FACT TRIPWIRE: %s/%s reported bytes, %s/%s curl calls + redirects; one response/redirect chain may cross a limit\n' \
            "$total_bytes" "$max_bytes" "$total_requests" "$max_requests" >&2
        tripwire=1
    fi
    if [ "$status" -ne 0 ]; then
        printf 'fetch.sh: curl status %s after %s reported bytes/%s calls + redirects; metadata recorded for %s\n' \
            "$status" "$bytes" "$requests" "$url" >&2
        return "$status"
    fi
    [ "$tripwire" -eq 0 ] || return 1
}

# fetch_if_current <destination> <url> <expected-size> <expected-sha256>
# A warm local file with both expected properties is a skip: no curl call and
# no log row. Otherwise fetch it; the caller still verifies the new bytes.
fetch_if_current() {
    destination=$1 url=$2 size=$3 sha=$4
    if [ -f "$destination" ] && [ "$(wc -c < "$destination")" -eq "$size" ] &&
        [ "$(sha256sum "$destination" | cut -d' ' -f1)" = "$sha" ]; then
        return 0
    fi
    fetch "$destination" "$url"
}
