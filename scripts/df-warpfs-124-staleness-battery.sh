#!/usr/bin/env bash
# DF-WARPFS-124 live battery — honest listing-staleness disclosure.
#
# Proves, against a LIVE caching S3 endpoint (rclone serve s3 with
# --dir-cache-time), the exact RED scenario from the board row:
#
#   arm 1 (annotation): a warm pull, then a key written to the store
#     BYPASSING the serve endpoint, then a repeat --pull. The repeat pull
#     transfers nothing (the serve's directory-listing cache hides the new
#     key), and it MUST NOT be silent about that: the plan output names the
#     staleness (`note: remote listing may be cache-bound …`).
#
#   arm 2 (TTL honesty): the same setup with a short --dir-cache-time. After
#     the TTL expires the key IS discovered and pulled — proving the cache is
#     what hid it, i.e. the note's TTL claim is true and not an excuse.
#
#   arm 3 (native engine): `hilo workspace sync --pull` against the same
#     endpoint prints the same note (the workspace engine enumerates through
#     plain ListObjectsV2 too).
#
#   arm 4 (push-only): `hilo backend sync --push` prints NO note — push keeps
#     the cached listing deliberately (local state is truth; a stale listing
#     under-deletes, which is safe).
#
# The conflict-ledger half of the row (conflicts.jsonl rows carry
# PRE-transfer decision mtimes) is proven by the always-on, real-filesystem
# test hilo-backends/tests/planner_conflict_ledger_live.rs — run it with:
#     cargo test -p hilo_backends --test planner_conflict_ledger_live
#
# Requirements: rclone (v1.76+), curl, and a built hilo binary
# (HILO_BIN=target/debug/hilo by default; `cargo build -p hilo-cli`).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# Honours a shared CARGO_TARGET_DIR (fleet builds redirect the target dir).
HILO_BIN="${HILO_BIN:-${CARGO_TARGET_DIR:-$REPO_ROOT/target}/debug/hilo}"
RCLONE_BIN="${RCLONE_BIN:-$(command -v rclone || echo /home/kara/.local/bin/rclone)}"
# Ephemeral S3 credentials for the scratch serve — generated per run, never
# literals in the tree. The same pair is handed to rclone serve and to every
# client invocation below.
rand_hex() { od -An -tx1 -N"$1" /dev/urandom | tr -d ' \n'; }
ACCESS_KEY="AKIA$(rand_hex 8 | tr 'a-f' 'A-F')"
SECRET_KEY="$(rand_hex 20)"

fail() { echo "FAIL: $*" >&2; exit 1; }

[ -x "$HILO_BIN" ] || fail "hilo binary not found at $HILO_BIN (cargo build -p hilo-cli, or set HILO_BIN)"
[ -x "$RCLONE_BIN" ] || fail "rclone not found (set RCLONE_BIN)"

S="$(mktemp -d "${TMPDIR:-/tmp}/dfw124-battery.XXXXXX")"
SERVE_PID=""
cleanup() {
  [ -n "$SERVE_PID" ] && kill "$SERVE_PID" 2>/dev/null || true
  [ -n "$SERVE_PID" ] && wait "$SERVE_PID" 2>/dev/null || true
  rm -rf "$S"
}
trap cleanup EXIT

free_port() {
  python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

# start_serve <data-dir> <ttl> -> sets PORT, SERVE_PID, SERVE_LOG
start_serve() {
  local data_dir="$1" ttl="$2"
  PORT="$(free_port)"
  SERVE_LOG="$S/serve-$ttl.log"
  "$RCLONE_BIN" serve s3 ":local:$data_dir" \
    --addr "127.0.0.1:$PORT" --dir-cache-time "$ttl" \
    --auth-key "$ACCESS_KEY,$SECRET_KEY" >"$SERVE_LOG" 2>&1 &
  SERVE_PID=$!
  local i
  for i in $(seq 1 50); do
    if rclone_env lsf ":s3:" >/dev/null 2>&1; then return 0; fi
    sleep 0.2
  done
  cat "$SERVE_LOG" >&2
  fail "rclone serve s3 did not become ready on 127.0.0.1:$PORT"
}

rclone_env() {
  AWS_ACCESS_KEY_ID="$ACCESS_KEY" AWS_SECRET_ACCESS_KEY="$SECRET_KEY" \
  "$RCLONE_BIN" --s3-endpoint "http://127.0.0.1:$PORT" \
    --s3-access-key-id "$ACCESS_KEY" --s3-secret-access-key "$SECRET_KEY" \
    --s3-provider Other "$@"
}

stop_serve() {
  [ -n "$SERVE_PID" ] && kill "$SERVE_PID" 2>/dev/null || true
  [ -n "$SERVE_PID" ] && wait "$SERVE_PID" 2>/dev/null || true
  SERVE_PID=""
}

# write_mounts <workspace> <bucket> — mounts.yaml consumed by `hilo backend sync`
write_mounts() {
  local ws="$1" bucket="$2"
  mkdir -p "$ws/.vfs/backends"
  cat >"$ws/.vfs/backends/mounts.yaml" <<YAML
- name: cachebkt
  type: s3
  bucket: $bucket
  prefix: ""
  region: us-east-1
  endpoint: http://127.0.0.1:$PORT
  tool: native
  mode: mirror
YAML
}

# seed_store <data-dir> <bucket> — a bucket dir with one key, created BEFORE
# the first listing so the serve's cache sees it (a warm, honest baseline).
seed_store() {
  mkdir -p "$1/$2"
  printf 'seed payload\n' >"$1/$2/seed.txt"
}

banner() { echo; echo "=== $* ==="; }

# ── arm 1: the annotation on a silent-cache pull ────────────────────────
banner "arm 1: annotation on a silent-cache pull (--dir-cache-time 5m)"
DATA1="$S/data1"; WS1="$S/ws1"
mkdir -p "$WS1"
seed_store "$DATA1" bkt
start_serve "$DATA1" 5m
write_mounts "$WS1" bkt

echo "--- pull #0 (warms the serve listing cache)"
(cd "$WS1" && AWS_ACCESS_KEY_ID="$ACCESS_KEY" AWS_SECRET_ACCESS_KEY="$SECRET_KEY" \
  "$HILO_BIN" backend sync --pull) | tee "$S/pull0.txt"
grep -q "seed.txt\|1 transferred" "$S/pull0.txt" || fail "pull #0 did not transfer the seed key"
[ -f "$WS1/seed.txt" ] || fail "pull #0 did not materialise seed.txt locally"

echo "--- external write BYPASSING the serve endpoint: new_remote.txt"
printf 'written behind the cache\n' >"$DATA1/bkt/new_remote.txt"
sleep 1

for n in 1 2; do
  echo "--- pull #$n (cache still warm; new key must be invisible AND named)"
  (cd "$WS1" && AWS_ACCESS_KEY_ID="$ACCESS_KEY" AWS_SECRET_ACCESS_KEY="$SECRET_KEY" \
    "$HILO_BIN" backend sync --pull) | tee "$S/pull$n.txt"
  grep -q "0 to transfer" "$S/pull$n.txt" \
    || fail "pull #$n: expected the cached listing to hide the new key (0 to transfer)"
  grep -q "remote listing may be cache-bound" "$S/pull$n.txt" \
    || fail "pull #$n: SILENT 0 to transfer — the staleness note is missing"
  grep -q "keys changed after the cached listing may be missed until TTL expiry" "$S/pull$n.txt" \
    || fail "pull #$n: staleness note is missing its consequence clause"
  [ ! -f "$WS1/new_remote.txt" ] \
    || fail "pull #$n: new key arrived before the TTL — the serve cache was not the hider"
done
echo "arm 1 OK: repeat pull names the cache-bound listing instead of exiting 0 silent"
stop_serve

# ── arm 2: the TTL claim is true ────────────────────────────────────────
banner "arm 2: after the dir-cache TTL expires the key IS pulled (TTL 8s)"
DATA2="$S/data2"; WS2="$S/ws2"
mkdir -p "$WS2"
seed_store "$DATA2" bkt
start_serve "$DATA2" 8s
write_mounts "$WS2" bkt

(cd "$WS2" && AWS_ACCESS_KEY_ID="$ACCESS_KEY" AWS_SECRET_ACCESS_KEY="$SECRET_KEY" \
  "$HILO_BIN" backend sync --pull) >"$S/pull0b.txt"
grep -q "1 transferred" "$S/pull0b.txt" || fail "arm 2: warm pull did not transfer the seed key"

printf 'written behind the cache\n' >"$DATA2/bkt/new_remote.txt"
(cd "$WS2" && AWS_ACCESS_KEY_ID="$ACCESS_KEY" AWS_SECRET_ACCESS_KEY="$SECRET_KEY" \
  "$HILO_BIN" backend sync --pull) | tee "$S/pull1b.txt"
grep -q "0 to transfer" "$S/pull1b.txt" || fail "arm 2: TTL=8s should still hide the new key immediately"
grep -q "remote listing may be cache-bound (dir-cache TTL up to" "$S/pull1b.txt" \
  || echo "note: the S3 driver cannot know the server TTL, so no TTL parenthetical is expected here"

echo "--- waiting out the 8s TTL…"
sleep 10
(cd "$WS2" && AWS_ACCESS_KEY_ID="$ACCESS_KEY" AWS_SECRET_ACCESS_KEY="$SECRET_KEY" \
  "$HILO_BIN" backend sync --pull) | tee "$S/pull2b.txt"
grep -q "1 transferred" "$S/pull2b.txt" || fail "arm 2: key was not discovered after the TTL expired"
[ -f "$WS2/new_remote.txt" ] || fail "arm 2: new_remote.txt absent after TTL expiry"
echo "arm 2 OK: the cache (not hilo) hid the key; the note's TTL claim is honest"
stop_serve

# ── arm 3: the native workspace engine prints the same note ─────────────
banner "arm 3: \`hilo workspace sync --pull\` names the staleness too"
DATA3="$S/data3"; WS3="$S/ws3"
mkdir -p "$WS3" "$DATA3/bkt"
printf 'seed payload\n' >"$DATA3/bkt/seed.txt"
start_serve "$DATA3" 5m
(cd "$WS3" && AWS_ACCESS_KEY_ID="$ACCESS_KEY" AWS_SECRET_ACCESS_KEY="$SECRET_KEY" \
  AWS_REGION=us-east-1 \
  "$HILO_BIN" workspace sync --bucket bkt --prefix "" --at . --pull \
    --endpoint "http://127.0.0.1:$PORT") | tee "$S/ws-pull.txt"
grep -q "remote listing may be cache-bound" "$S/ws-pull.txt" \
  || fail "workspace sync --pull did not print the staleness note"
echo "arm 3 OK: workspace sync --pull prints the note"

# ── arm 4: push-only stays quiet (deliberate cached listing) ────────────
banner "arm 4: push-only run prints no note"
(cd "$WS3" && AWS_ACCESS_KEY_ID="$ACCESS_KEY" AWS_SECRET_ACCESS_KEY="$SECRET_KEY" \
  AWS_REGION=us-east-1 \
  "$HILO_BIN" workspace sync --bucket bkt --prefix "" --at . --push \
    --endpoint "http://127.0.0.1:$PORT") | tee "$S/ws-push.txt"
if grep -q "cache-bound" "$S/ws-push.txt"; then
  fail "push-only run printed the staleness note (it must not: push keeps the cached listing)"
fi
echo "arm 4 OK: push-only run is annotation-free"
stop_serve

echo
echo "BATTERY PASS — DF-WARPFS-124 staleness disclosure verified live (arms 1-4)"
