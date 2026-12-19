#!/usr/bin/env bash
# R54, R81: HEAVY, explicit-opt-in L3 check of the cargo reference
# (docs/refs/cargo.md §6, §9). The crates.io names db-dump is about 2.5 GB
# (2,534,933,760 bytes measured on 2026-12-17), before other sync/client
# traffic and scratch space. It is never run in normal or heavyweight CI.
# Set AGM_ALLOW_HEAVY_REFCHECK=1 to acknowledge that download and run it by
# hand; without that exact opt-in this script exits before creating scratch
# files or making any network request.
#
# Generates a real Cargo.lock for a small project from crates.io, syncs that
# lockfile from today's crates.io into a scratch online directory, plans,
# exports and signs a seed, imports it into a scratch site, serves it with
# `agm serve`, and runs the real `cargo fetch --locked` against it with
# source replacement, a local CONNECT proxy and the site's CA.
#
# It needs the network, cargo and python3, so it is run by hand, never in
# CI. Progress goes to stderr; the one-line L3 entry for the reference's
# verification log goes to stdout, printed only after every check passes.
#
# Usage: AGM_ALLOW_HEAVY_REFCHECK=1 scripts/refcheck-cargo.sh
# AGM_BIN overrides target/release/agm.

set -euo pipefail

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
AGM_BIN=${AGM_BIN:-"$ROOT/target/release/agm"}

say() { printf '==> %s\n' "$*" >&2; }
die() { printf 'refcheck-cargo: %s\n' "$*" >&2; exit 1; }

[ "${AGM_ALLOW_HEAVY_REFCHECK:-0}" = 1 ] ||
  die "HEAVY live check: about 2.5 GB names dump plus other traffic; rerun by hand with AGM_ALLOW_HEAVY_REFCHECK=1 (never in CI)"
[ -x "$AGM_BIN" ] || die "no executable $AGM_BIN (build it: cargo build --release --locked --bin agm, or set AGM_BIN)"
for tool in cargo python3 mktemp date du; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool is not installed"
done

TMP=$(mktemp -d "${TMPDIR:-/tmp}/agm-refcheck-cargo.XXXXXX")
SERVE_PID=
PROXY_PID=
cleanup() {
  trap - EXIT INT TERM
  if [ -n "$PROXY_PID" ]; then kill "$PROXY_PID" 2>/dev/null || true; fi
  if [ -n "$SERVE_PID" ]; then kill "$SERVE_PID" 2>/dev/null || true; fi
  wait 2>/dev/null || true
  if [ "${AGM_REFCHECK_KEEP:-0}" = 1 ]; then
    printf 'kept scratch directory %s\n' "$TMP" >&2
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

free_port() {
  python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

wait_port() {
  port=$1
  pid=$2
  log=$3
  i=0
  while [ "$i" -lt 100 ]; do
    if python3 -c 'import socket,sys; s=socket.socket(); s.settimeout(0.2); raise SystemExit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1])))==0 else 1)' "$port"; then
      return 0
    fi
    state=$(ps -p "$pid" -o stat= 2>/dev/null || true)
    case "$state" in
    "" | *Z*)
      [ ! -s "$log" ] || tail -n 20 "$log" >&2
      die "process $pid exited before port $port opened"
      ;;
    esac
    i=$((i + 1))
    sleep 0.1
  done
  [ ! -s "$log" ] || tail -n 20 "$log" >&2
  die "timed out waiting for port $port"
}

# Cargo overrides must not reach either side; the host's proxies may reach
# the upstream side, and the client side strips them for its local proxy.
UPSTREAM_UNSET=(
  -u CARGO_HTTP_PROXY -u CARGO_HTTP_CAINFO -u CARGO_NET_OFFLINE
  -u RUSTFLAGS -u CARGO_REGISTRIES_CRATES_IO_PROTOCOL
)
CARGO_UNSET=(
  -u http_proxy -u https_proxy -u HTTP_PROXY -u HTTPS_PROXY
  -u all_proxy -u ALL_PROXY -u no_proxy -u NO_PROXY
  "${UPSTREAM_UNSET[@]}"
)

NOW=$(date -u +%Y-%m-%dT%H:%M:%SZ)
DATE=$(date -u +%Y-%m-%d)
mkdir -p "$TMP/project/src" "$TMP/gen-home" "$TMP/online/inputs/project" \
  "$TMP/keys" "$TMP/media" "$TMP/site" "$TMP/client/src" "$TMP/client-home"

cat > "$TMP/project/Cargo.toml" <<'EOF'
[package]
name = "refcheck"
version = "0.1.0"
edition = "2021"

[dependencies]
serde = { version = "1", features = ["derive"] }
EOF
: > "$TMP/project/src/lib.rs"

say "generating a Cargo.lock for a serde project from crates.io"
(cd "$TMP/project" && env "${UPSTREAM_UNSET[@]}" CARGO_HOME="$TMP/gen-home" LC_ALL=C cargo generate-lockfile) >&2
[ -s "$TMP/project/Cargo.lock" ] || die "cargo generate-lockfile wrote no Cargo.lock"
cp "$TMP/project/Cargo.lock" "$TMP/online/inputs/project/Cargo.lock"

cat > "$TMP/online/agm.toml" <<'EOF'
[repository.crates-io]
kind      = "cargo"
lockfiles = ["inputs/project/Cargo.lock"]

[channel.weekly]
cadence = "weekly"
overlap = 2
seed    = "quarterly"
EOF

say "syncing the lockfile from crates.io (the db-dump for names streams, about 2.5 GB)"
"$AGM_BIN" sync --online "$TMP/online" >&2
say "planning the snapshot"
"$AGM_BIN" plan --online "$TMP/online" --reference-time "$NOW" >&2
say "exporting and signing a seed"
"$AGM_BIN" keygen --user-id "R54 refcheck <r54@example.org>" \
  --secret "$TMP/keys/signer.key" --certificate "$TMP/keys/signer.pgp" >&2
"$AGM_BIN" export --online "$TMP/online" --seed --to "$TMP/media" \
  --reference-time "$NOW" >&2
"$AGM_BIN" sign --key "$TMP/keys/signer.key" --at "$NOW" "$TMP/media" >&2
say "creating a scratch site and importing the seed"
"$AGM_BIN" init --site r54 --store "$TMP/site" >&2
"$AGM_BIN" trust add --store "$TMP/site" --label signer --at "$NOW" \
  "$TMP/keys/signer.pgp" >&2
"$AGM_BIN" import --store "$TMP/site" "$TMP/media" >&2

TLS_PORT=$(free_port)
HTTP_PORT=$(free_port)
PROXY_PORT=$(free_port)
say "serving the site with agm serve"
"$AGM_BIN" serve --store "$TMP/site" --listen "127.0.0.1:$TLS_PORT" \
  --listen-http "127.0.0.1:$HTTP_PORT" >"$TMP/serve.log" 2>&1 &
SERVE_PID=$!
wait_port "$TLS_PORT" "$SERVE_PID" "$TMP/serve.log"

cat > "$TMP/connect.py" <<'PY'
import socket, sys, threading

listen_port, target_port = int(sys.argv[1]), int(sys.argv[2])

def handle(client):
    head = b""
    try:
        while b"\r\n\r\n" not in head:
            chunk = client.recv(4096)
            if not chunk:
                break
            head += chunk
        request, rest = (head.split(b"\r\n\r\n", 1) + [b""])[:2]
        first = request.split(b"\r\n", 1)[0].decode("latin1")
        if not first.startswith("CONNECT "):
            client.sendall(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n")
            client.close()
            return
        upstream = socket.create_connection(("127.0.0.1", target_port))
        client.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        if rest:
            upstream.sendall(rest)
    except OSError:
        client.close()
        return

    def copy(src, dst):
        try:
            while True:
                data = src.recv(65536)
                if not data:
                    break
                dst.sendall(data)
        except OSError:
            pass
        finally:
            try:
                dst.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    thread = threading.Thread(target=copy, args=(client, upstream), daemon=True)
    thread.start()
    copy(upstream, client)
    thread.join(timeout=1)
    client.close()
    upstream.close()

listener = socket.socket()
listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
listener.bind(("127.0.0.1", listen_port))
listener.listen(128)
while True:
    connection, _ = listener.accept()
    threading.Thread(target=handle, args=(connection,), daemon=True).start()
PY
say "starting a local CONNECT proxy to agm serve"
python3 "$TMP/connect.py" "$PROXY_PORT" "$TLS_PORT" >"$TMP/proxy.log" 2>&1 &
PROXY_PID=$!
wait_port "$PROXY_PORT" "$PROXY_PID" "$TMP/proxy.log"

cp "$TMP/project/Cargo.toml" "$TMP/client/Cargo.toml"
cp "$TMP/project/Cargo.lock" "$TMP/client/Cargo.lock"
: > "$TMP/client/src/lib.rs"
# Cargo refuses a source replacement whose URL is its built-in crates.io
# sparse URL byte for byte (`sparse+https://index.crates.io/`); the explicit
# default port names the same host and is accepted as a source of its own.
cat > "$TMP/client-home/config.toml" <<EOF
[http]
proxy = "http://127.0.0.1:$PROXY_PORT"
cainfo = "$TMP/site/ca/ca.pem"

[source.crates-io]
replace-with = "agm"

[source.agm]
registry = "sparse+https://index.crates.io:443/"
EOF

say "cargo fetch --locked with source replacement against the site"
if ! (cd "$TMP/client" && env "${CARGO_UNSET[@]}" CARGO_HOME="$TMP/client-home" LC_ALL=C cargo fetch --locked) >"$TMP/fetch.log" 2>&1; then
  cat "$TMP/fetch.log" >&2
  die "cargo fetch failed"
fi
cat "$TMP/fetch.log" >&2

PACKAGES=$(grep -c '^source = "registry+' "$TMP/client/Cargo.lock" || true)
[ "$PACKAGES" -gt 0 ] || die "the lockfile names no registry packages"
DOWNLOADED=$(grep -c 'Downloaded .* (registry .agm.)' "$TMP/fetch.log" || true)
SAW_DOWNLOAD=$(grep -c 'Downloaded ' "$TMP/fetch.log" || true)
[ "$SAW_DOWNLOAD" -eq 0 ] || [ "$DOWNLOADED" -gt 0 ] ||
  die "cargo printed downloads in a format this check does not read"
[ "$DOWNLOADED" -eq "$PACKAGES" ] || die "cargo downloaded $DOWNLOADED of $PACKAGES crates from the site"
[ -d "$TMP/client-home/registry/cache" ] || die "cargo created no registry cache"
CACHED=$(find "$TMP/client-home/registry/cache" -type f -name '*.crate' | wc -l | tr -d ' ')
[ "$CACHED" -eq "$PACKAGES" ] || die "cargo cached $CACHED of $PACKAGES crates"
CRATES=$(sed -n 's/.*Downloaded \([^ ]*\) v\([^ ]*\) .*/\1 \2/p' "$TMP/fetch.log" | sort | paste -sd ',' - | sed 's/,/, /g')
[ -n "$CRATES" ] || die "cargo fetch reported no downloaded crates"
CARGO_VERSION=$(cargo --version | awk '{ print $2 }')
ONLINE_BYTES=$(du -sb "$TMP/online" | awk '{ print $1 }')
SITE_BYTES=$(du -sb "$TMP/site" | awk '{ print $1 }')
printf 'refcheck-cargo: actual scratch online=%s bytes site=%s bytes; cargo reported %s crate downloads. agm does not expose its upstream HTTP request count.\n' \
  "$ONLINE_BYTES" "$SITE_BYTES" "$DOWNLOADED" >&2

printf '%s, L3 (R54, scripts/refcheck-cargo.sh): crates.io synced for a serde lockfile and served by agm serve over HTTPS; cargo %s fetched %s crates with source replacement through the site: %s.\n' \
  "$DATE" "$CARGO_VERSION" "$DOWNLOADED" "$CRATES"
