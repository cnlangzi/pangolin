#!/bin/sh
# Reproducible local load-test baseline for the data plane (issue #324).
#
# One command starts an isolated backend, gateway, and tun in a temporary
# directory, runs eight fixed scenarios, and prints a copy-pasteable summary.
# Every process and file it creates is cleaned up on exit, including on
# failure or Ctrl-C. It never touches the repository's ngx.yml or pangolin.db,
# and it needs neither root nor changes to /etc/hosts.

set -eu

CONCURRENCY=${CONCURRENCY-50}
DURATION=${DURATION-10s}
BENCH_TUN_TRANSPORT=${BENCH_TUN_TRANSPORT-quic}

TMP_DIR=""
BACKEND_PID=""
GATEWAY_PID=""
TUN_PID=""
GATEWAY_TOOL_LOG=""

log_msg() {
    printf 'bench: %s\n' "$1" >&2
}

dump_logs() {
    [ -n "${TMP_DIR:-}" ] || return 0
    for dl_file in \
        "$TMP_DIR/logs/check.log" \
        "$TMP_DIR/logs/openssl.log" \
        "$TMP_DIR/logs/gateway.log" \
        "$TMP_DIR/logs/tun.log" \
        "$TMP_DIR/logs/backend.log" \
        "${GATEWAY_TOOL_LOG:-}"; do
        [ -n "$dl_file" ] || continue
        if [ -s "$dl_file" ]; then
            printf '\n--- tail %s ---\n' "$dl_file" >&2
            tail -n 40 "$dl_file" >&2 || true
        fi
    done
}

fail() {
    printf 'bench: error: %s\n' "$1" >&2
    dump_logs
    exit 1
}

pid_is_alive() {
    pa_pid=$1
    kill -0 "$pa_pid" 2>/dev/null || return 1
    pa_state=$(ps -o stat= -p "$pa_pid" 2>/dev/null || true)
    case "$pa_state" in
        ""|Z*) return 1 ;;
        *) return 0 ;;
    esac
}

list_tree_pids() {
    lt_root=$1
    [ -n "$lt_root" ] || return 0
    lt_all=$lt_root
    lt_i=0
    while [ "$lt_i" -lt 12 ]; do
        lt_added=""
        lt_ps=$(ps -eo pid=,ppid= 2>/dev/null || true)
        while read -r lt_pid lt_ppid; do
            [ -n "${lt_pid:-}" ] || continue
            [ -n "${lt_ppid:-}" ] || continue
            case " $lt_all " in
                *" $lt_ppid "*)
                    case " $lt_all " in
                        *" $lt_pid "*) ;;
                        *)
                            lt_all="$lt_all $lt_pid"
                            lt_added="$lt_added $lt_pid"
                            ;;
                    esac
                    ;;
            esac
        done <<EOF
$lt_ps
EOF
        [ -n "$lt_added" ] || break
        lt_i=$((lt_i + 1))
    done
    printf '%s\n' "$lt_all"
}

kill_tree() {
    kt_root=$1
    [ -n "$kt_root" ] || return 0
    kt_pids=$(list_tree_pids "$kt_root")
    for kt_pid in $kt_pids; do
        kill -TERM "$kt_pid" 2>/dev/null || true
    done
    kt_wait=0
    kt_alive=""
    while [ "$kt_wait" -lt 10 ]; do
        kt_alive=""
        for kt_pid in $kt_pids; do
            if pid_is_alive "$kt_pid"; then
                kt_alive="$kt_alive $kt_pid"
            fi
        done
        [ -n "$kt_alive" ] || break
        sleep 0.1
        kt_wait=$((kt_wait + 1))
    done
    for kt_pid in $kt_pids; do
        kill -KILL "$kt_pid" 2>/dev/null || true
    done
}

cleanup() {
    rc=$?
    trap - EXIT INT TERM HUP
    if [ -n "${TMP_DIR:-}" ] && [ -d "$TMP_DIR" ]; then
        kill_tree "$TUN_PID"
        kill_tree "$BACKEND_PID"
        kill_tree "$GATEWAY_PID"
        [ -n "$TUN_PID" ] && wait "$TUN_PID" 2>/dev/null || true
        [ -n "$BACKEND_PID" ] && wait "$BACKEND_PID" 2>/dev/null || true
        [ -n "$GATEWAY_PID" ] && wait "$GATEWAY_PID" 2>/dev/null || true
        rm -rf "$TMP_DIR"
    fi
    exit "$rc"
}

trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

# ── Validate inputs before touching the host or starting anything ──────────
case "$CONCURRENCY" in
    ''|*[!0-9]*)
        printf 'bench: error: CONCURRENCY must be a positive integer (got %s)\n' "$CONCURRENCY" >&2
        exit 1
        ;;
esac
if [ "$CONCURRENCY" -le 0 ]; then
    printf 'bench: error: CONCURRENCY must be a positive integer (got %s)\n' "$CONCURRENCY" >&2
    exit 1
fi

case "$DURATION" in
    *s) ;;
    *)
        printf 'bench: error: DURATION must be a positive integer duration in seconds, e.g. 10s (got %s)\n' "$DURATION" >&2
        exit 1
        ;;
esac
DURATION_NUM=${DURATION%s}
case "$DURATION_NUM" in
    ''|*[!0-9]*)
        printf 'bench: error: DURATION must be a positive integer duration in seconds, e.g. 10s (got %s)\n' "$DURATION" >&2
        exit 1
        ;;
esac
if [ "$DURATION_NUM" -le 0 ]; then
    printf 'bench: error: DURATION must be a positive integer duration in seconds, e.g. 10s (got %s)\n' "$DURATION" >&2
    exit 1
fi

case "$BENCH_TUN_TRANSPORT" in
    quic|tcp|auto) BENCH_TRANSPORT=$BENCH_TUN_TRANSPORT ;;
    *)
        printf 'bench: error: BENCH_TUN_TRANSPORT must be quic, tcp or auto (got %s)\n' "$BENCH_TUN_TRANSPORT" >&2
        exit 1
        ;;
esac

# ── Host tools ─────────────────────────────────────────────────────────────
for tool in python3 openssl git make ps; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        printf 'bench: error: required tool "%s" not found on PATH\n' "$tool" >&2
        printf 'bench: install %s and re-run\n' "$tool" >&2
        exit 1
    fi
done

if command -v oha >/dev/null 2>&1; then
    BENCH_TOOL=oha
elif command -v wrk >/dev/null 2>&1; then
    BENCH_TOOL=wrk
else
    printf 'bench: error: neither "oha" nor "wrk" found on PATH\n' >&2
    printf 'bench: install one, for example: cargo install oha (or apt-get install wrk)\n' >&2
    exit 1
fi

# Figment applies NGX_* and TUN_* environment variables after the YAML
# files, and `make` exports `.env` into the recipe. Drop those overrides
# so the temporary configurations always win.
if ! ENV_VARS=$(python3 - <<'PY'
import os

names = sorted(
    name for name in os.environ if name.startswith(("NGX_", "TUN_"))
)
print("\n".join(names))
PY
); then
    printf 'bench: error: could not inspect the environment\n' >&2
    exit 1
fi
for env_var in $ENV_VARS; do
    unset "$env_var"
done

if [ "$BENCH_TOOL" = "oha" ]; then
    OHA_HELP=$(oha --help 2>&1 || true)
    case "$OHA_HELP" in
        *--output-format*) OHA_JSON_MODE=output-format ;;
        *--json*) OHA_JSON_MODE=json ;;
        *)
            printf 'bench: error: unsupported oha version (neither --output-format nor --json in --help)\n' >&2
            exit 1
            ;;
    esac
    OHA_NO_TUI=""
    case "$OHA_HELP" in
        *--no-tui*) OHA_NO_TUI=--no-tui ;;
    esac
fi

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
cd "$REPO_ROOT"
COMMIT=$(git rev-parse HEAD)

NGX_BIN="$REPO_ROOT/bin/pangolin-ngx"
TUN_BIN="$REPO_ROOT/bin/pangolin-tun"
if [ ! -f "$NGX_BIN" ] || [ ! -f "$TUN_BIN" ]; then
    log_msg "bin/pangolin-ngx or bin/pangolin-tun missing — running make build"
    if ! (cd "$REPO_ROOT" && make build >&2); then
        fail "make build failed"
    fi
fi

if ! TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/pangolin-bench.XXXXXX"); then
    printf 'bench: error: mktemp -d failed\n' >&2
    exit 1
fi
mkdir -p "$TMP_DIR/certs" "$TMP_DIR/logs/bots/cache" "$TMP_DIR/logs/referers" "$TMP_DIR/cache" "$TMP_DIR/tun-lock"
GATEWAY_TOOL_LOG="$TMP_DIR/logs/bench-tool.log"
RESULTS_FILE="$TMP_DIR/results.txt"
: > "$RESULTS_FILE"

log_msg "workspace: $TMP_DIR (tool: $BENCH_TOOL, transport: $BENCH_TRANSPORT)"

# ── TLS certificate: key first, then cert, in the gateway's blob layout ────
if ! openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "$TMP_DIR/tls-key.pem" \
    -out "$TMP_DIR/tls-cert.pem" \
    -days 1 -subj "/CN=localhost" \
    -addext "subjectAltName=DNS:localhost" \
    >"$TMP_DIR/logs/openssl.log" 2>&1; then
    fail "openssl failed to generate the localhost certificate"
fi
cat "$TMP_DIR/tls-key.pem" "$TMP_DIR/tls-cert.pem" > "$TMP_DIR/certs/localhost"

# ── Dynamically allocate loopback ports ────────────────────────────────────
if ! PORTS=$(python3 - <<'PY'
import socket

held = []

def tcp_socket():
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.bind(("127.0.0.1", 0))
    held.append(sock)
    return sock

http = tcp_socket().getsockname()[1]
https = tcp_socket().getsockname()[1]
admin = tcp_socket().getsockname()[1]

tunnel = None
for _ in range(100):
    candidate = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    candidate.bind(("127.0.0.1", 0))
    port = candidate.getsockname()[1]
    udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        udp.bind(("127.0.0.1", port))
    except OSError:
        candidate.close()
        udp.close()
        continue
    held.extend([candidate, udp])
    tunnel = port
    break
if tunnel is None:
    raise SystemExit("could not allocate a free TCP+UDP tunnel port")

for sock in held:
    sock.close()

print(f"{http} {https} {tunnel} {admin}")
PY
); then
    fail "could not allocate local ports"
fi
set -- $PORTS
HTTP_PORT=$1
HTTPS_PORT=$2
TUNNEL_PORT=$3
ADMIN_PORT=$4

# ── Gateway and tun configuration ──────────────────────────────────────────
cat > "$TMP_DIR/ngx.yml" <<EOF
addr:
  http: "127.0.0.1:${HTTP_PORT}"
  https: "127.0.0.1:${HTTPS_PORT}"
tunnel:
  addr: "127.0.0.1:${TUNNEL_PORT}"
admin:
  addr: "127.0.0.1:${ADMIN_PORT}"
  username: admin
  password: admin
cache:
  enabled: true
  dir: "${TMP_DIR}/cache"
  min_uses: 1
  ttl: 3600
  # The memory tier's limits are written out, so the scenarios do not
  # depend on the defaults: the 1 MiB asset of the cache-hit-big
  # scenario has to stay in the memory tier for the scenario to
  # measure what it says it measures.
  memory_size: 67108864
  memory_max_object_size: 2097152
acme:
  cert_dir: "${TMP_DIR}/certs"
log:
  level: info
  file: ""
  bot:
    dir: "${TMP_DIR}/logs/bots"
    cache_dir: "${TMP_DIR}/logs/bots/cache"
  referer:
    dir: "${TMP_DIR}/logs/referers"
reload:
  ready_timeout_secs: 10
  drain_timeout_secs: 1
pid:
  pid_file: "${TMP_DIR}/ngx.pid"
EOF

cat > "$TMP_DIR/tun.yml" <<EOF
gateways:
  - server: "127.0.0.1:${TUNNEL_PORT}"
    token: "bench-token"
    name: bench
    transport: ${BENCH_TRANSPORT}
    pin_path: "${TMP_DIR}/tun.pins"
    quic_failure_path: "${TMP_DIR}/tun.quic-fail"
lock_dir: "${TMP_DIR}/tun-lock"
log:
  level: info
  file: ""
EOF

# ── Migrate the database and reconcile the cert dir ────────────────────────
if ! (cd "$TMP_DIR" && "$NGX_BIN" --config "$TMP_DIR/ngx.yml" --check) \
    >"$TMP_DIR/logs/check.log" 2>&1; then
    fail "gateway configuration check failed"
fi

# ── Embedded Python HTTP/1.1 backend ───────────────────────────────────────
cat > "$TMP_DIR/backend.py" <<'PY'
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PLAIN_BODY = b"ok\n"
CSS_BODY = b"body { margin: 0; }\n"
# The big asset is exactly 1 MiB: the cache-hit-big scenario measures
# what a hit costs when the body is worth copying.
BIG_BODY_SIZE = 1024 * 1024
BIG_CSS_BODY = (b".x{color:red}\n" * (BIG_BODY_SIZE // 14 + 1))[:BIG_BODY_SIZE]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        path = self.path.split("?", 1)[0]
        if path == "/plain":
            body = PLAIN_BODY
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
        elif path == "/asset.css":
            body = CSS_BODY
            self.send_response(200)
            self.send_header("Content-Type", "text/css")
            self.send_header("Cache-Control", "public, max-age=3600")
        elif path == "/asset-big.css":
            body = BIG_CSS_BODY
            self.send_response(200)
            self.send_header("Content-Type", "text/css")
            self.send_header("Cache-Control", "public, max-age=3600")
        elif path == "/revalidate.css":
            # Stored, but stale from the moment it lands: every read
            # revalidates the entry with a conditional request, and
            # the origin answers "not modified". The body is never
            # sent again — only the headers are. A 304 carries no
            # body, so it carries no Content-Length either.
            if self.headers.get("If-None-Match") == '"v1"':
                self.send_response(304)
                self.send_header("ETag", '"v1"')
                self.end_headers()
                return
            body = CSS_BODY
            self.send_response(200)
            self.send_header("Content-Type", "text/css")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("ETag", '"v1"')
        else:
            body = b"not found\n"
            self.send_response(404)
            self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def log_message(self, fmt, *args):
        pass


class Server(ThreadingHTTPServer):
    daemon_threads = True


def main():
    port_file = sys.argv[1]
    server = Server(("127.0.0.1", 0), Handler)
    with open(port_file, "w", encoding="utf-8") as handle:
        handle.write(str(server.server_address[1]))
        handle.flush()
    server.serve_forever()


if __name__ == "__main__":
    main()
PY

python3 "$TMP_DIR/backend.py" "$TMP_DIR/backend.port" \
    >"$TMP_DIR/logs/backend.log" 2>&1 &
BACKEND_PID=$!

backend_wait=0
while [ ! -s "$TMP_DIR/backend.port" ]; do
    if ! pid_is_alive "$BACKEND_PID"; then
        fail "backend exited before it published its port"
    fi
    backend_wait=$((backend_wait + 1))
    if [ "$backend_wait" -gt 100 ]; then
        fail "timed out waiting for the backend port"
    fi
    sleep 0.1
done
BACKEND_PORT=$(cat "$TMP_DIR/backend.port")

# ── Seed sites, domains, tun credential, and disable badbots ───────────────
if ! python3 - "$TMP_DIR/pangolin.db" "$BACKEND_PORT" <<'PY'
import hashlib
import sqlite3
import sys

db_path, backend_port = sys.argv[1], sys.argv[2]
backend = f"http://127.0.0.1:{backend_port}"

conn = sqlite3.connect(db_path)
try:
    sites = [
        ("direct", backend),
        ("tun", f"bench:{backend}"),
        ("cache", backend),
        ("tls", backend),
        ("rl-off", backend),
        ("rl-on", backend),
    ]
    for name, target in sites:
        conn.execute(
            "INSERT INTO sites (name, backend, enabled, host_mode) VALUES (?, ?, 1, 'passthrough')",
            (name, target),
        )

    domains = [
        ("direct.bench.test", "direct"),
        ("tun.bench.test", "tun"),
        ("cache.bench.test", "cache"),
        ("localhost", "tls"),
        ("rl-off.bench.test", "rl-off"),
        ("rl-on.bench.test", "rl-on"),
    ]
    for domain, site_name in domains:
        conn.execute(
            "INSERT INTO domains (domain, site_name, enabled, auto_issue) VALUES (?, ?, 1, 0)",
            (domain, site_name),
        )

    # The rate-limit pair (issue #330): "rl-off" has no policy row at
    # all — the default policy, limits off — and "rl-on" has one with
    # the limits enabled.
    #
    # The request limit is the largest a u32 can hold, so the run
    # cannot reach it: the scenario must measure the counting path,
    # never the rejection path. A limit a fast machine could reach
    # would turn the row into a measurement of the 429 path — and a
    # rejection is cheaper than a proxied 200, so the corrupted row
    # would look *better*. The page dimension is off, so the counting
    # path is the request dimension alone.
    conn.execute(
        "INSERT INTO site_rate_limits (site_name, enabled, req_limit, req_window_secs, "
        "page_limit, page_window_secs, ip_capacity, throttle_capacity, throttle_secs) "
        "VALUES ('rl-on', 1, 4294967295, 60, 0, 3600, 16384, 65536, 600)"
    )

    token = "bench-token"
    token_hash = hashlib.sha256(token.encode("utf-8")).hexdigest()
    conn.execute(
        "INSERT INTO tun (name, token, token_hash, enabled, online) VALUES (?, ?, ?, 1, 0)",
        ("bench", token, token_hash),
    )

    conn.execute("UPDATE badbots_config SET enabled = 0 WHERE id = 1")
    conn.commit()
finally:
    conn.close()
PY
then
    fail "failed to seed the temporary database"
fi

# ── Start the gateway with its cwd inside the temporary directory ──────────
(cd "$TMP_DIR" && exec "$NGX_BIN" --config "$TMP_DIR/ngx.yml") \
    >"$TMP_DIR/logs/gateway.log" 2>&1 &
GATEWAY_PID=$!

http_probe() {
    python3 - "$1" "$2" "$3" <<'PY'
import ssl
import sys
import urllib.request

url, host, insecure = sys.argv[1], sys.argv[2], sys.argv[3] == "1"
request = urllib.request.Request(
    url,
    headers={
        "Host": host,
        "User-Agent": "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
        "Connection": "close",
    },
)
context = ssl._create_unverified_context() if insecure else None
try:
    with urllib.request.urlopen(request, timeout=2, context=context) as response:
        sys.exit(0 if response.status == 200 else 1)
except Exception:
    sys.exit(1)
PY
}

wait_for_http() {
    wf_label=$1
    wf_url=$2
    wf_host=$3
    wf_insecure=$4
    wf_pid=$5
    wf_attempts=150
    wf_i=0
    while [ "$wf_i" -lt "$wf_attempts" ]; do
        if http_probe "$wf_url" "$wf_host" "$wf_insecure"; then
            return 0
        fi
        if [ -n "$wf_pid" ] && ! pid_is_alive "$wf_pid"; then
            fail "$wf_label process exited before becoming ready"
        fi
        wf_i=$((wf_i + 1))
        sleep 0.2
    done
    fail "timed out waiting for $wf_label at $wf_url"
}

wait_for_http "gateway (direct HTTP)" "http://127.0.0.1:${HTTP_PORT}/plain" "direct.bench.test" "0" "$GATEWAY_PID"
log_msg "gateway ready on 127.0.0.1:${HTTP_PORT}"

# ── Start the tun and verify the tunnel path with a non-cacheable route ────
(cd "$TMP_DIR" && exec "$TUN_BIN" --config "$TMP_DIR/tun.yml") \
    >"$TMP_DIR/logs/tun.log" 2>&1 &
TUN_PID=$!

wait_for_http "tun backend" "http://127.0.0.1:${HTTP_PORT}/plain" "tun.bench.test" "0" "$TUN_PID"
log_msg "tun backend ready"

# Warm the cache-hit assets before timing any scenario: the scenarios
# measure hits, not the first request that fills the cache.
for warm_path in /asset.css /asset-big.css /revalidate.css; do
    warm_i=0
    while [ "$warm_i" -lt 3 ]; do
        if ! http_probe "http://127.0.0.1:${HTTP_PORT}${warm_path}" "cache.bench.test" "0"; then
            fail "cache warm-up request failed"
        fi
        warm_i=$((warm_i + 1))
    done
done

# Warm the revalidation asset too: it is stored, but it is stale from
# the moment it lands, so every read of it is a revalidation.
warm_i=0
while [ "$warm_i" -lt 3 ]; do
    if ! http_probe "http://127.0.0.1:${HTTP_PORT}/revalidate.css" "cache.bench.test" "0"; then
        fail "cache revalidation warm-up request failed"
    fi
    warm_i=$((warm_i + 1))
done

# ── Gateway CPU sampling and result parsing ────────────────────────────────
cpu_sample() {
    python3 - "$1" <<'PY'
import os
import subprocess
import sys
import time

root = int(sys.argv[1])
try:
    ps_out = subprocess.check_output(
        ["ps", "-eo", "pid=,ppid="], text=True, stderr=subprocess.DEVNULL
    )
except Exception:
    ps_out = ""

parents = {}
for line in ps_out.splitlines():
    parts = line.split()
    if len(parts) != 2:
        continue
    try:
        pid, ppid = int(parts[0]), int(parts[1])
    except ValueError:
        continue
    parents[pid] = ppid

pids = {root}
for _ in range(16):
    added = False
    for pid, ppid in parents.items():
        if pid not in pids and ppid in pids:
            pids.add(pid)
            added = True
    if not added:
        break

hz = os.sysconf("SC_CLK_TCK")
ticks = 0
for pid in pids:
    try:
        with open(f"/proc/{pid}/stat", "r", encoding="utf-8") as handle:
            data = handle.read()
        fields = data.rsplit(")", 1)[1].split()
        ticks += int(fields[11]) + int(fields[12])
    except Exception:
        pass

print(f"{time.monotonic():.6f} {ticks / hz:.6f}")
PY
}

parse_result() {
    python3 - "$1" "$2" "$3" "$4" "$5" <<'PY'
import json
import re
import sys

tool, path, before, after, scenario = sys.argv[1:6]


def as_number(value):
    if isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        return float(value)
    if isinstance(value, str):
        try:
            return float(value.strip())
        except ValueError:
            return None
    return None


def nested(obj, *keys):
    cur = obj
    for key in keys:
        if not isinstance(cur, dict) or key not in cur:
            return None
        cur = cur[key]
    return cur



if tool == "oha":
    with open(path, "r", encoding="utf-8") as handle:
        data = json.load(handle)
    rps = as_number(nested(data, "summary", "requestsPerSec"))
    metrics = nested(data, "metrics", "latency_ms")
    p50 = as_number(nested(metrics, "p50")) if isinstance(metrics, dict) else None
    p99 = as_number(nested(metrics, "p99")) if isinstance(metrics, dict) else None
    percentiles = nested(data, "latencyPercentiles")
    if not isinstance(percentiles, dict):
        percentiles = {}
    if p50 is None:
        value = as_number(percentiles.get("p50"))
        p50 = value * 1000.0 if value is not None else None
    if p99 is None:
        value = as_number(percentiles.get("p99"))
        p99 = value * 1000.0 if value is not None else None
elif tool == "wrk":
    with open(path, "r", encoding="utf-8") as handle:
        text = handle.read()
    match = re.search(r"Requests/sec:\s*([0-9]+(?:\.[0-9]+)?)", text)
    rps = float(match.group(1)) if match else None

    def wrk_latency(percentile):
        match = re.search(
            rf"(?m)^\s*{percentile}(?:\.0+)?%\s+([0-9]+(?:\.[0-9]+)?)\s*(ns|us|µs|μs|ms|s)\b",
            text,
        )
        if not match:
            return None
        factor = {
            "ns": 1e-6,
            "us": 1e-3,
            "µs": 1e-3,
            "μs": 1e-3,
            "ms": 1.0,
            "s": 1000.0,
        }[match.group(2)]
        return float(match.group(1)) * factor

    p50 = wrk_latency(50)
    p99 = wrk_latency(99)
else:
    raise SystemExit(f"unknown benchmark tool {tool!r}")

if rps is None or p50 is None or p99 is None:
    print(f"could not parse {tool} output: rps={rps} p50={p50} p99={p99}", file=sys.stderr)
    sys.exit(1)

t0, c0 = map(float, before.split())
t1, c1 = map(float, after.split())
wall = t1 - t0
cpu = ((c1 - c0) / wall * 100.0) if wall > 0 else 0.0
if cpu < 0:
    cpu = 0.0
print(f"{scenario} | {rps:.2f} | {p50:.2f} | {p99:.2f} | {cpu:.2f}")
PY
}

run_scenario() {
    rs_name=$1
    rs_url=$2
    rs_host=$3
    rs_tls=$4
    rs_raw="$TMP_DIR/result-$rs_name.out"
    : > "$GATEWAY_TOOL_LOG"
    log_msg "running $rs_name"

    if ! rs_before=$(cpu_sample "$GATEWAY_PID"); then
        fail "could not sample gateway CPU before $rs_name"
    fi

    if [ "$BENCH_TOOL" = "oha" ]; then
        set -- oha -z "$DURATION" -c "$CONCURRENCY"
        if [ -n "$OHA_NO_TUI" ]; then
            set -- "$@" "$OHA_NO_TUI"
        fi
        if [ "$OHA_JSON_MODE" = "output-format" ]; then
            set -- "$@" --output-format json
        else
            set -- "$@" --json
        fi
        if [ "$rs_tls" = "1" ]; then
            set -- "$@" --insecure --disable-keepalive
        fi
        set -- "$@" -H "Host: $rs_host" "$rs_url"
        if ! "$@" >"$rs_raw" 2>"$GATEWAY_TOOL_LOG"; then
            fail "oha failed for $rs_name"
        fi
    else
        set -- wrk -t 1 -c "$CONCURRENCY" -d "$DURATION" --latency -H "Host: $rs_host"
        if [ "$rs_tls" = "1" ]; then
            set -- "$@" -H "Connection: close"
        fi
        set -- "$@" "$rs_url"
        if ! "$@" >"$rs_raw" 2>"$GATEWAY_TOOL_LOG"; then
            fail "wrk failed for $rs_name"
        fi
    fi

    if ! rs_after=$(cpu_sample "$GATEWAY_PID"); then
        fail "could not sample gateway CPU after $rs_name"
    fi

    if ! rs_row=$(parse_result "$BENCH_TOOL" "$rs_raw" "$rs_before" "$rs_after" "$rs_name"); then
        fail "failed to parse $BENCH_TOOL output for $rs_name"
    fi
    printf '%s\n' "$rs_row" >> "$RESULTS_FILE"
}

run_scenario "direct-http" "http://127.0.0.1:${HTTP_PORT}/plain" "direct.bench.test" "0"
run_scenario "tun-backend" "http://127.0.0.1:${HTTP_PORT}/plain" "tun.bench.test" "0"
run_scenario "cache-hit" "http://127.0.0.1:${HTTP_PORT}/asset.css" "cache.bench.test" "0"
run_scenario "cache-hit-big" "http://127.0.0.1:${HTTP_PORT}/asset-big.css" "cache.bench.test" "0"
run_scenario "cache-revalidate" "http://127.0.0.1:${HTTP_PORT}/revalidate.css" "cache.bench.test" "0"
run_scenario "tls-new-connection" "https://localhost:${HTTPS_PORT}/plain" "localhost" "1"
run_scenario "rl-off" "http://127.0.0.1:${HTTP_PORT}/plain" "rl-off.bench.test" "0"
run_scenario "rl-on" "http://127.0.0.1:${HTTP_PORT}/plain" "rl-on.bench.test" "0"

printf 'commit: %s\n' "$COMMIT"
printf 'tool: %s\n' "$BENCH_TOOL"
printf 'concurrency: %s\n' "$CONCURRENCY"
printf 'duration: %s\n' "$DURATION"
printf 'tun transport: %s\n' "$BENCH_TRANSPORT"
printf 'Scenario | RPS | p50(ms) | p99(ms) | Gateway CPU (%%)\n'
cat "$RESULTS_FILE"
