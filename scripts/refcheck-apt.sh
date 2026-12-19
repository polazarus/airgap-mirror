#!/usr/bin/env bash
# R54, R79: the L3 check of the apt reference (docs/refs/apt.md §10, §12).
#
# Syncs a small real subset of Debian trixie and trixie-security from
# today's archive into a scratch online directory, plans, exports and signs
# a channel release, imports it into a scratch site, serves it with
# `agm serve`, and runs an unprivileged apt against it on plain HTTP through
# a local relay: `apt-get update`, then `apt-get install --simulate curl`.
# Then it moves the site to a second snapshot that drops `hello`'s `.deb`
# and, with the stale lists of snapshot 1 and without `apt-get update`, runs
# `apt-get install --download-only hello`, which takes it from the kept root
# of snapshot 1 (B27, R79).
#
# It needs the network, apt-get, python3 and the Debian archive keyring, so
# it is run by hand, never in CI. Progress goes to stderr; the two-line L3
# entry for the reference's verification log goes to stdout, printed only
# after every check passes.
# AGM_REFCHECK_KEEP=1 keeps the scratch directory for inspection.
#
# Usage: scripts/refcheck-apt.sh
# AGM_BIN overrides target/release/agm; DEBIAN_ARCHIVE_KEYRING overrides
# /usr/share/keyrings/debian-archive-keyring.pgp.

set -euo pipefail

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
AGM_BIN=${AGM_BIN:-"$ROOT/target/release/agm"}
KEYRING=${DEBIAN_ARCHIVE_KEYRING:-/usr/share/keyrings/debian-archive-keyring.pgp}

say() { printf '==> %s\n' "$*" >&2; }
die() { printf 'refcheck-apt: %s\n' "$*" >&2; exit 1; }

[ -x "$AGM_BIN" ] || die "no executable $AGM_BIN (build it: cargo build --release --locked --bin agm, or set AGM_BIN)"
[ -r "$KEYRING" ] || die "no Debian archive keyring at $KEYRING (set DEBIAN_ARCHIVE_KEYRING)"
for tool in apt-get python3 mktemp date du; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool is not installed"
done
[ "$(id -u)" -ne 0 ] || die "run as a non-root user: the check uses an unprivileged apt"

TMP=$(mktemp -d "${TMPDIR:-/tmp}/agm-refcheck-apt.XXXXXX")
SERVE_PID=
PROXY_PID=
stop_serve() {
  if [ -n "$SERVE_PID" ]; then
    kill "$SERVE_PID" 2>/dev/null || true
    wait "$SERVE_PID" 2>/dev/null || true
    SERVE_PID=
  fi
}
cleanup() {
  trap - EXIT INT TERM
  if [ -n "$PROXY_PID" ]; then kill "$PROXY_PID" 2>/dev/null || true; fi
  stop_serve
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
  local port=$1 pid=$2 log=$3 i=0 state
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

NOW=$(date -u +%Y-%m-%dT%H:%M:%SZ)
DATE=$(date -u +%Y-%m-%d)
mkdir -p "$TMP/online" "$TMP/keys" "$TMP/media-1" "$TMP/media-2" "$TMP/site" \
  "$TMP/apt/etc/apt.conf.d" "$TMP/apt/etc/sources.list.d" \
  "$TMP/apt/etc/preferences.d" "$TMP/apt/etc/trusted.gpg.d" \
  "$TMP/apt/lists/partial" "$TMP/apt/cache/archives/partial" "$TMP/apt/log"

write_config() {
  pins=$1
  cat > "$TMP/online/agm.toml" <<EOF
[upstream.debian]
kind       = "apt"
releases   = ["trixie"]
archives   = [
  { url = "https://deb.debian.org/debian", suites = ["{release}"] },
  { url = "https://deb.debian.org/debian-security", suites = ["{release}-security"],
    also = ["https://security.debian.org/debian-security"] },
]
components = ["main"]
arch       = ["amd64"]
languages  = ["en"]
keyring    = "$KEYRING"

[repository.debian-13]
from = "debian"
mode = "subset"
pins = $pins

[channel.weekly]
cadence = "weekly"
overlap = 2
seed    = "quarterly"
EOF
}

pool_files() {
  if [[ $1 =~ ([0-9]+)[[:space:]]+pool[[:space:]]+files\) ]]; then
    printf '%s\n' "${BASH_REMATCH[1]}"
  fi
}

write_config '["curl", "hello"]'
say "syncing Debian trixie and trixie-security from deb.debian.org"
"$AGM_BIN" sync --online "$TMP/online" >&2
say "planning snapshot 1 (pins curl and hello)"
PLAN1=$("$AGM_BIN" plan --online "$TMP/online" --reference-time "$NOW")
printf '%s\n' "$PLAN1" >&2
grep -q '^debian-13: #1 ' <<<"$PLAN1" || die "snapshot 1 was not planned"
POOL1=$(pool_files "$PLAN1")
[ -n "$POOL1" ] || die "snapshot 1's plan names no pool files"
say "exporting and signing channel release 1"
"$AGM_BIN" keygen --user-id "R54 refcheck <r54@example.org>" \
  --secret "$TMP/keys/signer.key" --certificate "$TMP/keys/signer.pgp" >&2
"$AGM_BIN" export --online "$TMP/online" --channel weekly --to "$TMP/media-1" \
  --reference-time "$NOW" >&2
"$AGM_BIN" sign --key "$TMP/keys/signer.key" --at "$NOW" "$TMP/media-1" >&2
say "creating a scratch site and importing release 1"
"$AGM_BIN" init --site r54 --store "$TMP/site" >&2
"$AGM_BIN" trust add --store "$TMP/site" --label signer --at "$NOW" \
  "$TMP/keys/signer.pgp" >&2
"$AGM_BIN" import --store "$TMP/site" "$TMP/media-1" >&2

TLS_PORT=$(free_port)
HTTP_PORT=$(free_port)
while [ "$HTTP_PORT" = "$TLS_PORT" ]; do HTTP_PORT=$(free_port); done
PROXY_PORT=$(free_port)
while [ "$PROXY_PORT" = "$TLS_PORT" ] || [ "$PROXY_PORT" = "$HTTP_PORT" ]; do
  PROXY_PORT=$(free_port)
done
say "serving the site with agm serve"
"$AGM_BIN" serve --store "$TMP/site" --listen "127.0.0.1:$TLS_PORT" \
  --listen-http "127.0.0.1:$HTTP_PORT" >"$TMP/serve.log" 2>&1 &
SERVE_PID=$!
wait_port "$HTTP_PORT" "$SERVE_PID" "$TMP/serve.log"

cat > "$TMP/relay.py" <<'PY'
import socket, sys, threading

listen_port, target_port, log_path = (
    int(sys.argv[1]),
    int(sys.argv[2]),
    sys.argv[3],
)

def handle(client):
    try:
        upstream = socket.create_connection(("127.0.0.1", target_port))
    except OSError:
        client.close()
        return

    def copy(src, dst, log=None):
        try:
            while True:
                data = src.recv(65536)
                if not data:
                    break
                if log:
                    with open(log, "ab") as file:
                        file.write(data)
                dst.sendall(data)
        except OSError:
            pass
        finally:
            try:
                dst.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    thread = threading.Thread(
        target=copy, args=(client, upstream, log_path), daemon=True
    )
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
say "starting a local plain-HTTP relay to agm serve"
python3 "$TMP/relay.py" "$PROXY_PORT" "$HTTP_PORT" "$TMP/relay.log" >"$TMP/proxy.log" 2>&1 &
PROXY_PID=$!
wait_port "$PROXY_PORT" "$PROXY_PID" "$TMP/proxy.log"

APT_ROOT="$TMP/apt"
: > "$APT_ROOT/etc/sources.list"
: > "$APT_ROOT/status"
: > "$APT_ROOT/extended_states"
cat > "$APT_ROOT/apt.conf" <<EOF
Dir::Etc "$APT_ROOT/etc";
Dir::Etc::Parts "$APT_ROOT/etc/apt.conf.d";
Dir::Etc::SourceList "$APT_ROOT/etc/sources.list";
Dir::Etc::SourceParts "$APT_ROOT/etc/sources.list.d";
Dir::Etc::Preferences "$APT_ROOT/etc/preferences";
Dir::Etc::PreferencesParts "$APT_ROOT/etc/preferences.d";
Dir::Etc::Trusted "$APT_ROOT/etc/trusted.gpg";
Dir::Etc::TrustedParts "$APT_ROOT/etc/trusted.gpg.d";
Dir::State "$APT_ROOT";
Dir::State::Lists "$APT_ROOT/lists";
Dir::State::status "$APT_ROOT/status";
Dir::State::extended_states "$APT_ROOT/extended_states";
Dir::Cache "$APT_ROOT/cache";
Dir::Log "$APT_ROOT/log";
Debug::NoLocking "true";
APT::Architecture "amd64";
APT::Architectures { "amd64"; };
Acquire::Languages { "en"; };
Acquire::Retries "0";
Acquire::http::Proxy "http://127.0.0.1:$PROXY_PORT";
Acquire::https::Proxy "http://127.0.0.1:$PROXY_PORT";
EOF
cat > "$APT_ROOT/etc/sources.list.d/site.sources" <<EOF
Types: deb
URIs: http://deb.debian.org/debian
Suites: trixie
Components: main
Signed-By: $KEYRING

Types: deb
URIs: http://deb.debian.org/debian-security
Suites: trixie-security
Components: main
Signed-By: $KEYRING
EOF

apt_get() {
  env -u http_proxy -u https_proxy -u HTTP_PROXY -u HTTPS_PROXY \
    -u all_proxy -u ALL_PROXY -u no_proxy -u NO_PROXY \
    APT_CONFIG="$APT_ROOT/apt.conf" LC_ALL=C apt-get "$@"
}

say "apt-get update against the site"
if ! apt_get update >"$TMP/update.log" 2>&1; then
  cat "$TMP/update.log" >&2
  die "apt-get update failed"
fi
cat "$TMP/update.log" >&2
if grep -qE '^(W|E): ' "$TMP/update.log"; then
  die "apt-get update reported warnings or errors"
fi

say "apt-get install --simulate curl against the site"
if ! apt_get install --simulate curl >"$TMP/simulate.log" 2>&1; then
  cat "$TMP/simulate.log" >&2
  die "apt-get install --simulate curl failed"
fi
cat "$TMP/simulate.log" >&2
if grep -qE '^(W|E): ' "$TMP/simulate.log"; then
  die "apt-get install --simulate reported warnings or errors"
fi
[ -s "$TMP/relay.log" ] || die "apt made no requests through the relay"
grep -q 'by-hash/SHA256/' "$TMP/relay.log" ||
  die "apt never asked for a by-hash path through the relay"
PLANNED=$(grep -c '^Inst ' "$TMP/simulate.log" || true)
[ "$PLANNED" -gt 0 ] || die "apt-get install --simulate curl planned no packages"
CURL_VERSION=$(awk '/^Inst curl / { sub(/^Inst curl \(/, ""); sub(/ .*/, ""); print; exit }' "$TMP/simulate.log")
[ -n "$CURL_VERSION" ] || die "apt-get install --simulate curl did not plan curl"

say "apt-get install --simulate hello against snapshot 1"
if ! apt_get install --simulate hello >"$TMP/simulate-hello.log" 2>&1; then
  cat "$TMP/simulate-hello.log" >&2
  die "apt-get install --simulate hello failed"
fi
cat "$TMP/simulate-hello.log" >&2
if grep -qE '^(W|E): ' "$TMP/simulate-hello.log"; then
  die "apt-get install --simulate hello reported warnings or errors"
fi
grep -q '^Inst hello ' "$TMP/simulate-hello.log" ||
  die "apt-get install --simulate hello did not plan hello"

stop_serve
say "changing the pins to curl only and syncing snapshot 2"
write_config '["curl"]'
"$AGM_BIN" sync --online "$TMP/online" >&2
say "planning snapshot 2 (pins curl only)"
PLAN2=$("$AGM_BIN" plan --online "$TMP/online" --reference-time "$NOW")
printf '%s\n' "$PLAN2" >&2
grep -q '^debian-13: #2 ' <<<"$PLAN2" || die "snapshot 2 was not planned"
POOL2=$(pool_files "$PLAN2")
[ -n "$POOL2" ] || die "snapshot 2's plan names no pool files"
[ "$POOL2" -lt "$POOL1" ] ||
  die "snapshot 2 did not drop pool files ($POOL1 -> $POOL2)"
say "exporting and signing channel release 2"
"$AGM_BIN" export --online "$TMP/online" --channel weekly --to "$TMP/media-2" \
  --reference-time "$NOW" >&2
"$AGM_BIN" sign --key "$TMP/keys/signer.key" --at "$NOW" "$TMP/media-2" >&2
say "importing release 2 into the same site"
"$AGM_BIN" import --store "$TMP/site" "$TMP/media-2" >&2
STATUS=$("$AGM_BIN" status --store "$TMP/site")
printf '%s\n' "$STATUS" >&2
grep -q '^debian-13 seq=2 ' <<<"$STATUS" ||
  die "site did not move to snapshot 2"

say "serving the site again with snapshot 2"
"$AGM_BIN" serve --store "$TMP/site" --listen "127.0.0.1:$TLS_PORT" \
  --listen-http "127.0.0.1:$HTTP_PORT" >"$TMP/serve-2.log" 2>&1 &
SERVE_PID=$!
wait_port "$HTTP_PORT" "$SERVE_PID" "$TMP/serve-2.log"

say "apt-get install --download-only hello with the stale lists of snapshot 1"
: > "$TMP/relay.log"
if ! apt_get install --download-only --yes hello >"$TMP/stale.log" 2>&1; then
  cat "$TMP/stale.log" >&2
  die "apt-get install --download-only hello with stale lists failed"
fi
cat "$TMP/stale.log" >&2
if grep -qE '^(W|E): ' "$TMP/stale.log"; then
  die "apt-get install --download-only hello reported warnings or errors"
fi
shopt -s nullglob
HELLO_DEBS=("$APT_ROOT/cache/archives"/hello_*.deb)
shopt -u nullglob
[ "${#HELLO_DEBS[@]}" -gt 0 ] || die "apt did not download hello's .deb"
HELLO_DEB=${HELLO_DEBS[0]##*/}
HELLO_VERSION=${HELLO_DEB#hello_}
HELLO_VERSION=${HELLO_VERSION%%_*}
[ -n "$HELLO_VERSION" ] || die "cannot read hello's version from $HELLO_DEB"
grep -q "pool/main/h/hello/hello_${HELLO_VERSION}_amd64.deb" "$TMP/relay.log" ||
  die "the stale client did not fetch hello $HELLO_VERSION through the relay"
if grep -q '/dists/' "$TMP/relay.log"; then
  die "the stale client fetched an index without apt-get update"
fi
APT_VERSION=$(apt-get --version | awk 'NR == 1 { print $2 }')
APT_SCRATCH_BYTES=$(du -sb "$APT_ROOT" | awk '{ print $1 }')
HELLO_BYTES=$(wc -c < "${HELLO_DEBS[0]}" | tr -d ' ')
printf 'refcheck-apt: actual apt scratch=%s bytes; stale hello .deb=%s bytes. The relay log does not give a reliable total HTTP request count.\n' \
  "$APT_SCRATCH_BYTES" "$HELLO_BYTES" >&2

printf '%s, L3 (R54, scripts/refcheck-apt.sh): Debian trixie and trixie-security synced from deb.debian.org and served by agm serve on plain HTTP; unprivileged apt %s updated from the site with no warnings and install --simulate curl planned %s packages, curl %s.\n' \
  "$DATE" "$APT_VERSION" "$PLANNED" "$CURL_VERSION"
printf '%s, L3 (R79, scripts/refcheck-apt.sh): after a site moved from snapshot 1 (pins curl and hello) to snapshot 2 (pins curl only), unprivileged apt %s with the stale lists of snapshot 1 ran install --download-only hello without apt-get update, fetched no index, and downloaded hello %s from the kept root of snapshot 1.\n' \
  "$DATE" "$APT_VERSION" "$HELLO_VERSION"
