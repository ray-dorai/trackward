#!/usr/bin/env bash
# TDD harness for the pi → Trackward extension. Run from anywhere:
#
#   examples/pi/run-tests.sh
#
# Drives the real extension through a synthetic pi session (runner.mjs
# mocks pi's ExtensionAPI). Capture lands in a spool; `trackward
# harvest` chains it; assertions run against the resulting trail.

set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
EXT="${TRACKWARD_EXTENSION:-$HERE/trackward-pi.ts}"
AGENT="${TRACKWARD_AGENT_NAME:-pi}"
BIN="$REPO/target/release/trackward"
[[ -x "$BIN" ]] || BIN="$REPO/target/debug/trackward"
[[ -x "$BIN" ]] || { echo "build first: cargo build"; exit 2; }

WORK=$(mktemp -d /tmp/tw-pi-test.XXXXXX)
cleanup() { rm -rf "$WORK" "/tmp/trackward-${AGENT}-pisess1.json"; }
trap cleanup EXIT

fail() { echo "FAIL: $*"; exit 1; }
pass() { echo "  ok: $*"; }

[[ -f "$EXT" ]] || fail "extension missing: $EXT"

# Fake pi session file — the ground truth the extension pins at shutdown.
FAKE_SESSION="$WORK/pisess1.jsonl"
printf '%s\n' '{"type":"session","id":"pisess1"}' '{"type":"message","role":"user"}' > "$FAKE_SESSION"

export TRACKWARD_SPOOL_DIR="$WORK/spool"
export TRACKWARD_DATA_DIR="$WORK/data"
export TRACKWARD_ACTOR="pi@test"
export TRACKWARD_FAIL_LOUD=1
export FAKE_SESSION_FILE="$FAKE_SESSION"

harvest() { "$BIN" harvest >/dev/null || fail "harvest failed"; }

# 1. Full session: capture is spool-only (no recorder running at all),
#    then one harvest chains everything.
node "$HERE/runner.mjs" session || fail "runner (session) exited non-zero"
[[ -f "$WORK/spool/${AGENT}-pisess1.jsonl" ]] || fail "no spool file written"
harvest
DAY=$(find "$WORK/data" -name '*.jsonl' | head -1)
[[ -n "$DAY" ]] || fail "no day file after harvest"
KINDS=$(jq -r .kind "$DAY")
for k in run_started user_message tool_call tool_result tool_invocation model_response artifact session_end; do
  grep -q "^${k}$" <<<"$KINDS" || fail "missing kind $k; got: $KINDS"
done
pass "full session captured offline, harvested, all 8 kinds present"

# 2. tool_call precedes tool_result in the chain — pi awaits the
#    handler before executing, and the spool append is synchronous.
CALL_LINE=$(grep -n '^tool_call$' <<<"$KINDS" | head -1 | cut -d: -f1)
RESULT_LINE=$(grep -n '^tool_result$' <<<"$KINDS" | head -1 | cut -d: -f1)
(( CALL_LINE < RESULT_LINE )) || fail "tool_call not recorded before tool_result"
jq -e 'select(.kind=="tool_call") | .body.input.command == "ls" and .body.call_id == "tc1"' "$DAY" >/dev/null \
  || fail "tool_call body wrong"
jq -e 'select(.kind=="tool_call") | has("ts_source")' "$DAY" >/dev/null \
  || fail "source-claimed time not preserved"
pass "tool_call recorded before execution result, source time preserved"

# 3. Session file pinned at shutdown: artifact sha256 matches the file,
#    session_end references it.
WANT_SHA=$(sha256sum "$FAKE_SESSION" | cut -d' ' -f1)
jq -e --arg s "$WANT_SHA" 'select(.kind=="artifact") | .body.sha256 == $s and .body.label == "pi-session"' "$DAY" >/dev/null \
  || fail "session artifact not pinned"
jq -e --arg s "$WANT_SHA" 'select(.kind=="session_end") | .body.session_sha256 == $s' "$DAY" >/dev/null \
  || fail "session_end does not reference the session sha"
pass "session file content-addressed and pinned"

# 4. Resume in a new process reuses the run (state file, no re-mint).
node "$HERE/runner.mjs" resume || fail "runner (resume) exited non-zero"
harvest
KINDS=$(jq -r .kind "$DAY")
[[ $(grep -c '^run_started$' <<<"$KINDS") -eq 1 ]] || fail "run re-minted on resume"
RUNS=$(jq -r .run "$DAY" | grep -v null | sort -u | wc -l)
[[ "$RUNS" -eq 1 ]] || fail "events split across $RUNS runs"
pass "resume reuses the run"

# 5. The whole trail still verifies.
"$BIN" verify "$WORK/data" >/dev/null || fail "trail does not verify"
pass "trail verifies"

echo "PASS: all ${AGENT} extension tests"
