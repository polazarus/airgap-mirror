#!/usr/bin/env bash
# R54: the L3 check of the apt reference (docs/refs/apt.md §10, §12).
#
# Syncs a small real subset of Debian trixie and trixie-security from
# today's archive into a scratch online directory, plans, exports and signs
# a seed, imports it into a scratch site, serves it with `agm serve`, and
# runs an unprivileged apt against it on plain HTTP through a local relay:
# `apt-get update`, then `apt-get install --simulate curl`.
#
# It needs the network, apt-get, python3 and the Debian archive keyring, so
# it is run by hand, never in CI. Progress goes to stderr; the one-line L3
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
for tool in apt-get python3 mktemp date; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool is not installed"
done
[ "$(id -u)" -ne 0 ] || die "run as a non-root user: the check uses an unprivileged apt"

TMP=$(mktemp -d "${TMPDIR:-/tmp}/agm-refcheck-apt.XXXXXX")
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

NOW=$(date -u +%Y-%m-%dT%H:%M:%SZ)
DATE=$(date -u +%Y-%m-%d)
mkdir -p "$TMP/online" "$TMP/keys" "$TMP/media" "$TMP/site" \
  "$TMP/apt/etc/apt.conf.d" "$TMP/apt/etc/sources.list.d" \
  "$TMP/apt/etc/preferences.d" "$TMP/apt/etc/trusted.gpg.d" \
  "$TMP/apt/lists/partial" "$TMP/apt/cache/archives/partial" "$TMP/apt/log"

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
pins = ["curl"]

[channel.weekly]
cadence = "weekly"
overlap = 2
seed    = "quarterly"
EOF

say "syncing Debian trixie and trixie-security from deb.debian.org"
"$AGM_BIN" sync --online "$TMP/online" >&2
say "planning the subset"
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
APT_VERSION=$(apt-get --version | awk 'NR == 1 { print $2 }')

printf '%s, L3 (R54, scripts/refcheck-apt.sh): Debian trixie and trixie-security synced from deb.debian.org and served by agm serve on plain HTTP; unprivileged apt %s updated from the site with no warnings and install --simulate curl planned %s packages, curl %s.\n' \
  "$DATE" "$APT_VERSION" "$PLANNED" "$CURL_VERSION"
