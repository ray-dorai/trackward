#!/usr/bin/env bash
# Fault-injection rig — validation, not verification. The unit tests
# prove the invariants against *staged* faults; this rig injects real
# ones and checks the same claims hold:
#
#   Phase A — kill -9 loop: a producer floods the spool while the
#   recorder is SIGKILLed mid-harvest, repeatedly. Claims checked:
#   the final trail verifies (crashes never fabricate tamper), and
#   every produced event appears at least once (at-least-once: crashes
#   may duplicate, must never lose). Torn tails salvage automatically.
#
#   Phase B — real ENOSPC: the data dir lives on a 2 MiB tmpfs inside
#   an unprivileged user namespace. The disk actually fills. Claims:
#   harvest fails loudly (never silently), artifacts are shed under
#   pressure while events keep flowing, the spool retains everything,
#   and after space is freed the backlog drains with nothing lost and
#   the trail verifying.
#
# Usage: tools/faultsim.sh            (builds nothing; needs a binary)

set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$REPO/target/release/trackward"
[[ -x "$BIN" ]] || BIN="$REPO/target/debug/trackward"
[[ -x "$BIN" ]] || { echo "build first: cargo build --release"; exit 2; }

fail() { echo "FAIL: $*"; exit 1; }
pass() { echo "  ok: $*"; }
note() { echo "  --  $*"; }

spool_line() {  # <seq>
  printf '{"ts":"2026-07-18T00:00:00.000000Z","actor":"chaos","run":"chaos-run","kind":"chaos_event","body":{"seq":%d}}\n' "$1"
}

completeness() {  # <data_dir> <n_expected>
  local data="$1" n="$2"
  local got missing dups
  got=$(jq -r 'select(.kind=="chaos_event") | .body.seq' "$data"/*/*.jsonl 2>/dev/null | sort -n)
  missing=$(comm -23 <(seq 1 "$n") <(sort -nu <<<"$got") | wc -l)
  dups=$(( $(wc -l <<<"$got") - $(sort -nu <<<"$got" | wc -l) ))
  [[ "$missing" -eq 0 ]] || fail "$missing of $n events LOST (at-least-once violated)"
  echo "$dups"
}

# ─────────────────────────────────────────────── Phase A: kill -9 loop
echo "== Phase A: kill -9 under load =="
A=$(mktemp -d /tmp/tw-faultsim-A.XXXXXX)
trap 'rm -rf "$A" "${B:-}"' EXIT
mkdir -p "$A/spool"
N=400

# Producer: one event every ~10ms, like a busy agent session.
(
  for i in $(seq 1 $N); do
    spool_line "$i" >> "$A/spool/chaos-s1.jsonl"
    sleep 0.01
  done
) & PRODUCER=$!

KILLS=0
SALVAGE_BEFORE=0
while kill -0 $PRODUCER 2>/dev/null; do
  env TRACKWARD_DATA_DIR="$A/data" TRACKWARD_SPOOL_DIR="$A/spool" \
      TRACKWARD_HARVEST_INTERVAL_MS=25 TRACKWARD_HEARTBEAT_SECS=0 \
      TRACKWARD_LISTEN_ADDR="127.0.0.1:$(( (RANDOM % 20000) + 30000 ))" \
      "$BIN" serve >>"$A/serve.log" 2>&1 &
  SRV=$!
  sleep "0.$(( (RANDOM % 4) + 2 ))"   # 0.2–0.5s of life
  kill -9 $SRV 2>/dev/null || true
  wait $SRV 2>/dev/null || true
  KILLS=$((KILLS + 1))
done
wait $PRODUCER

# Final drain with a clean process.
env TRACKWARD_DATA_DIR="$A/data" TRACKWARD_SPOOL_DIR="$A/spool" \
  "$BIN" harvest >/dev/null || fail "final harvest failed"

"$BIN" verify "$A/data" >/dev/null \
  || { "$BIN" verify "$A/data" | grep FAIL; fail "trail does not verify after $KILLS SIGKILLs"; }
pass "trail verifies after $KILLS SIGKILLs mid-harvest"

DUPS=$(completeness "$A/data" $N)
SALVAGES=$(jq -r 'select(.kind=="tail_salvaged") | .kind' "$A"/data/*/*.jsonl | wc -l)
pass "all $N events present at least once ($DUPS duplicated, $SALVAGES torn tail(s) salvaged)"

# ─────────────────────────────────────────── Phase B: ENOSPC on tmpfs
echo "== Phase B: real ENOSPC (2 MiB tmpfs, user namespace) =="
if ! unshare -rm true 2>/dev/null; then
  echo "  SKIP: unprivileged user namespaces unavailable on this kernel"
  exit 0
fi
B=$(mktemp -d /tmp/tw-faultsim-B.XXXXXX)
mkdir -p "$B/disk" "$B/spool"

M=120
PAD=$(printf 'x%.0s' $(seq 1 2048))
for i in $(seq 1 $M); do
  # ~2 KiB per event: 120 events ≈ 250 KiB, far beyond the sliver of
  # free space left below — the wall is guaranteed.
  printf '{"ts":"2026-07-18T00:00:00.000000Z","actor":"chaos","run":"chaos-run","kind":"chaos_event","body":{"seq":%d,"pad":"%s"}}\n' \
    "$i" "$PAD" >> "$B/spool/chaos-s2.jsonl"
done
# An artifact request under pressure — must be shed, not stored.
printf '%s\n' 'payload for the artifact' > "$B/blob.txt"
BLOB_SHA=$(sha256sum "$B/blob.txt" | cut -d' ' -f1)
printf '{"ts":"2026-07-18T00:00:00.000000Z","actor":"chaos","run":"chaos-run","kind":"artifact_file","body":{"path":"%s","label":"blob","media_type":"text/plain","sha256":"%s"}}\n' \
  "$B/blob.txt" "$BLOB_SHA" >> "$B/spool/chaos-s2.jsonl"

unshare -rm bash -s "$BIN" "$B" "$M" <<'NSEOF'
set -euo pipefail
BIN="$1"; B="$2"; M="$3"
fail() { echo "FAIL: $*"; exit 1; }
pass() { echo "  ok: $*"; }

mount -t tmpfs -o size=2m tmpfs "$B/disk"
export TRACKWARD_DATA_DIR="$B/disk/data" TRACKWARD_SPOOL_DIR="$B/spool"

# Fill the disk almost completely (≈40 KiB left), then harvest ≈250 KiB
# of backlog into the sliver.
dd if=/dev/zero of="$B/disk/filler" bs=1024 count=2008 status=none
FAILED=0
for _ in $(seq 1 30); do
  if ! "$BIN" harvest >/dev/null 2>>"$B/harvest.err"; then FAILED=1; break; fi
done
[[ "$FAILED" -eq 1 ]] || fail "harvest never failed on a full disk — ENOSPC was silent"
pass "harvest failed loudly at ENOSPC (never silently)"

# Whatever landed before the wall must still verify (torn tails tolerated).
"$BIN" verify "$B/disk/data" >/dev/null || fail "trail unverifiable at the ENOSPC point"
pass "partial trail verifies at the ENOSPC point"

# Free space; the backlog must drain completely.
rm "$B/disk/filler"
for _ in $(seq 1 10); do "$BIN" harvest >/dev/null 2>&1 && break; done
"$BIN" harvest >/dev/null || fail "harvest cannot recover after space freed"

GOT=$(jq -r 'select(.kind=="chaos_event") | .body.seq' "$B"/disk/data/*/*.jsonl | sort -nu | wc -l)
[[ "$GOT" -eq "$M" ]] || fail "only $GOT of $M events after recovery — spool lost data"
"$BIN" verify "$B/disk/data" >/dev/null || fail "recovered trail does not verify"
pass "all $M events drained after recovery; trail verifies"

# Graduated shedding: 2 MiB disk is always under the 500 MiB artifact
# threshold, so the blob must be an artifact_error, not a stored blob.
jq -e 'select(.kind=="artifact_error")' "$B"/disk/data/*/*.jsonl >/dev/null \
  || fail "artifact under disk pressure was not shed as artifact_error"
if jq -e 'select(.kind=="artifact")' "$B"/disk/data/*/*.jsonl >/dev/null 2>&1; then
  fail "artifact stored despite pressure threshold"
fi
pass "artifact shed under pressure (artifact_error), events kept flowing"
NSEOF

echo "PASS: fault-injection rig — all claims held under real faults"
