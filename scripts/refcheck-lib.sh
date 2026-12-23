# shellcheck shell=bash
# What the L3 checks of phase 3 share (F7): scratch space, a signed seed
# from a real sync, `agm serve` on loopback, and a CONNECT proxy that sends
# every host name there and counts what the client received. Sourced by
# refcheck-rustup.sh and refcheck-github-release.sh, which set NAME first.
#
# AGM_BIN overrides target/release/agm. AGM_REFCHECK_KEEP=1 keeps the
# scratch directory.

ROOT=$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
AGM_BIN=${AGM_BIN:-"$ROOT/target/release/agm"}
NOW=$(date -u +%Y-%m-%dT%H:%M:%SZ)
# shellcheck disable=SC2034  # for the scripts that source this
DATE=$(date -u +%Y-%m-%d)
PIDS=()

say() { printf '==> %s\n' "$*" >&2; }
die() { printf 'refcheck-%s: %s\n' "$NAME" "$*" >&2; exit 1; }

cleanup() {
  trap - EXIT INT TERM
  local pid
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
  if [ "${AGM_REFCHECK_KEEP:-0}" = 1 ]; then
    printf 'kept scratch directory %s\n' "$TMP" >&2
  else
    # Clients' caches, virtualenv's among them, can hold directories their
    # owner cannot write (H18).
    chmod -R u+w "$TMP" 2>/dev/null || true
    rm -rf "$TMP"
  fi
}

# start: refuse arguments, check the tools and make the scratch directory $TMP.
start() {
  local tool
  [ "$#" -eq 0 ] || die "it takes no arguments"
  [ -x "$AGM_BIN" ] || die "no executable $AGM_BIN (build it: cargo build --release --locked --bin agm, or set AGM_BIN)"
  for tool in curl python3 mktemp date du sha256sum; do
    command -v "$tool" >/dev/null 2>&1 || die "$tool is not installed"
  done
  TMP=$(mktemp -d "${TMPDIR:-/tmp}/agm-refcheck-$NAME.XXXXXX")
  trap cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  mkdir -p "$TMP/online" "$TMP/keys" "$TMP/media" "$TMP/site"
}

# bytes DIR: the bytes below DIR.
bytes() { du -sb "$1" | awk '{ print $1 }'; }

# sync_and_serve: $TMP/online/agm.toml synced from upstream, exported as a
# seed, signed, imported into $TMP/site and served; $PROXY and $CA set.
sync_and_serve() {
  say "syncing from upstream"
  "$AGM_BIN" sync --online "$TMP/online" >&2
  say "planning, exporting and signing a seed"
  "$AGM_BIN" plan --online "$TMP/online" --reference-time "$NOW" >&2
  "$AGM_BIN" keygen --user-id "refcheck <refcheck@example.org>" \
    --secret "$TMP/keys/signer.key" --certificate "$TMP/keys/signer.pgp" >&2
  "$AGM_BIN" export --online "$TMP/online" --seed --to "$TMP/media" --reference-time "$NOW" >&2
  "$AGM_BIN" sign --key "$TMP/keys/signer.key" --at "$NOW" "$TMP/media" >&2
  say "importing it into a scratch site"
  "$AGM_BIN" init --site refcheck --store "$TMP/site" >&2
  "$AGM_BIN" trust add --store "$TMP/site" --label signer --at "$NOW" "$TMP/keys/signer.pgp" >&2
  "$AGM_BIN" import --store "$TMP/site" "$TMP/media" >&2
  CA="$TMP/site/ca/ca.pem"

  local tls http
  read -r tls http PROXY_PORT < <(python3 -c '
import socket
held = [socket.create_server(("127.0.0.1", 0)) for _ in range(3)]
print(*(s.getsockname()[1] for s in held))')
  say "serving the site"
  "$AGM_BIN" serve --store "$TMP/site" --listen "127.0.0.1:$tls" \
    --listen-http "127.0.0.1:$http" >"$TMP/serve.log" 2>&1 &
  SERVE=$!
  TLS_PORT=$tls
  PIDS+=("$SERVE")
  wait_port "$tls" "$TMP/serve.log"
  cat >"$TMP/proxy.py" <<'PY'
import socket, sys, threading

listen, target, log = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
lock, total = threading.Lock(), [0, 0]


def copy(source, sink, count):
    try:
        while data := source.recv(65536):
            sink.sendall(data)
            if count:
                with lock:
                    total[1] += len(data)
    except OSError:
        pass
    try:
        sink.shutdown(socket.SHUT_WR)
    except OSError:
        pass


def handle(client):
    head = b""
    while b"\r\n\r\n" not in head:
        data = client.recv(4096)
        if not data:
            return
        head += data
    if not head.startswith(b"CONNECT "):
        client.sendall(b"HTTP/1.1 405 CONNECT only\r\nContent-Length: 0\r\n\r\n")
        client.close()
        return
    site = socket.create_connection(("127.0.0.1", target))
    client.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
    site.sendall(head.split(b"\r\n\r\n", 1)[1])
    up = threading.Thread(target=copy, args=(client, site, False), daemon=True)
    up.start()
    copy(site, client, True)
    up.join()
    with lock:
        total[0] += 1
        with open(log, "w") as out:
            print(*total, file=out)


server = socket.create_server(("127.0.0.1", listen))
while True:
    threading.Thread(target=handle, args=(server.accept()[0],), daemon=True).start()
PY
  python3 "$TMP/proxy.py" "$PROXY_PORT" "$tls" "$TMP/received" >"$TMP/proxy.log" 2>&1 &
  PIDS+=($!)
  wait_port "$PROXY_PORT" "$TMP/proxy.log"
  PROXY="http://127.0.0.1:$PROXY_PORT"
}

# serve_static NGINX: stop `agm serve` and put nginx over the static tree in
# its place, behind the same proxy.
serve_static() {
  kill "$SERVE"
  wait "$SERVE" 2>/dev/null || true
  "$AGM_BIN" static --store "$TMP/site" --to "$TMP/www" >&2
  mkdir -p "$TMP/nginx"
  "$AGM_BIN" static web-config --nginx --store "$TMP/site" --to "$TMP/www" \
    --certs "$TMP/nginx/certs" --access-log "$TMP/nginx/access.log" \
    --listen "127.0.0.1:$TLS_PORT" --no-http >"$TMP/nginx/agm.conf"
  {
    printf 'daemon off;\npid %s/pid;\nerror_log %s/error.log;\nevents {}\nhttp {\n' "$TMP/nginx" "$TMP/nginx"
    local kind
    for kind in client_body proxy fastcgi uwsgi scgi; do printf '%s_temp_path %s/%s;\n' "$kind" "$TMP/nginx" "$kind"; done
    printf 'access_log off;\ninclude %s/agm.conf;\n}\n' "$TMP/nginx"
  } >"$TMP/nginx/nginx.conf"
  "$1" -c "$TMP/nginx/nginx.conf" -e "$TMP/nginx/error.log" >&2 &
  PIDS+=($!)
  wait_port "$TLS_PORT" "$TMP/nginx/error.log"
}

# wait_port PORT LOG: until the port answers, 10 s at most.
wait_port() {
  local i
  for ((i = 0; i < 100; i++)); do
    if (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; then return 0; fi
    sleep 0.1
  done
  tail -n 20 "$2" >&2
  die "port $1 did not open"
}

# client COMMAND...: run it with an environment that reaches only the site.
client() {
  env -u http_proxy -u HTTP_PROXY -u no_proxy -u NO_PROXY \
    https_proxy="$PROXY" HTTPS_PROXY="$PROXY" all_proxy="$PROXY" ALL_PROXY="$PROXY" \
    CURL_CA_BUNDLE="$CA" SSL_CERT_FILE="$CA" SSL_CERT_DIR="$TMP/no-certificates" LC_ALL=C "$@"
}

# received: "<connections> <bytes>" the client got, TLS included.
received() {
  sleep 0.5
  cat "$TMP/received"
}

# at_most WHAT BYTES LIMIT: fail above a budget.
at_most() { [ "$2" -le "$3" ] || die "$1: $2 bytes, over the budget of $3"; }
