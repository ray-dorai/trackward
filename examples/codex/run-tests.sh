#!/usr/bin/env bash
# TDD harness for the Codex → Trackward notify hook. Run from anywhere:
#
#   examples/codex/run-tests.sh
#
# Fakes a Codex session (notify payload + rollout file), invokes the
# hook like Codex would (payload as the last argument), harvests the
# spool, and asserts on the resulting trail.

set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
HOOK="$HERE/trackward-codex-notify.sh"
BIN="$REPO/target/release/trackward"
[[ -x "$BIN" ]] || BIN="$REPO/target/debug/trackward"
[[ -x "$BIN" ]] || { echo "build first: cargo build"; exit 2; }

WORK=$(mktemp -d /tmp/tw-codex-test.XXXXXX)
cleanup() { rm -rf "$WORK" /tmp/trackward-codex-th1.json /tmp/trackward-codex-th1-cursor-*; }
trap cleanup EXIT

fail() { echo "FAIL: $*"; exit 1; }
pass() { echo "  ok: $*"; }

[[ -x "$HOOK" ]] || fail "hook missing or not executable: $HOOK"

# Fake Codex home: one rollout file with two response items.
SESSIONS="$WORK/sessions/2026/07/17"
mkdir -p "$SESSIONS"
ROLLOUT="$SESSIONS/rollout-2026-07-17T18-00-00-abc.jsonl"
printf '%s\n' \
  '{"type":"session_meta","payload":{"id":"th1"}}' \
  '{"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\"]}"}' \
  > "$ROLLOUT"

# A concurrently active thread has the newest mtime. Correlation must use
# session metadata, not "newest rollout wins".
OTHER="$SESSIONS/rollout-2026-07-17T18-01-00-other.jsonl"
printf '%s\n' \
  '{"type":"session_meta","payload":{"id":"other-thread"}}' \
  '{"type":"message","role":"user","content":"must-not-be-captured"}' \
  > "$OTHER"
touch "$OTHER"

PAYLOAD='{"type":"agent-turn-complete","turn-id":"t1","thread-id":"th1","input-messages":["list files"],"last-assistant-message":"done"}'

export TRACKWARD_SPOOL_DIR="$WORK/spool"
export TRACKWARD_DATA_DIR="$WORK/data"
export TRACKWARD_ACTOR="codex@test"
export TRACKWARD_CODEX_SESSIONS_DIR="$WORK/sessions"

harvest() { "$BIN" harvest >/dev/null || fail "harvest failed"; }

# 1. First turn: capture is spool-only (no recorder running), then one
#    harvest chains it: run minted, turn recorded, rollout mirrored.
"$HOOK" "$PAYLOAD" || fail "hook exited non-zero"
[[ -f "$WORK/spool/codex-th1.jsonl" ]] || fail "no spool file written"
harvest
DAY=$(find "$WORK/data" -name '*.jsonl' | head -1)
[[ -n "$DAY" ]] || fail "no day file after harvest"
KINDS=$(jq -r .kind "$DAY")
grep -q '^run_started$' <<<"$KINDS" || fail "no run_started"
[[ $(grep -c '^agent_turn_complete$' <<<"$KINDS") -eq 1 ]] || fail "expected 1 agent_turn_complete"
[[ $(grep -c '^transcript_codex$' <<<"$KINDS") -eq 2 ]] || fail "expected 2 transcript_codex, got: $KINDS"
jq -se 'any(.[]; .kind=="transcript_codex" and .body.line.payload.id == "th1")' "$DAY" >/dev/null \
  || fail "notify thread was correlated to the wrong rollout"
! grep -q 'must-not-be-captured' "$DAY" || fail "captured a concurrent thread rollout"
pass "first turn: captured offline, harvested, turn + 2 rollout lines"

# 2. The run is stamped with agent=codex and the payload survives.
jq -e 'select(.kind=="run_started") | .body.agent == "codex"' "$DAY" >/dev/null \
  || fail "run_started not stamped agent=codex"
jq -e 'select(.kind=="agent_turn_complete") | .body["last-assistant-message"] == "done"' "$DAY" >/dev/null \
  || fail "turn payload not recorded"
pass "payload recorded verbatim"

# 3. Rollout grows by one line; second notify mirrors only the new line
#    and reuses the run (idempotent cursor, no re-mint).
printf '%s\n' '{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}' >> "$ROLLOUT"
"$HOOK" "$PAYLOAD" || fail "second hook run exited non-zero"
harvest
KINDS=$(jq -r .kind "$DAY")
[[ $(grep -c '^run_started$' <<<"$KINDS") -eq 1 ]] || fail "run re-minted"
[[ $(grep -c '^transcript_codex$' <<<"$KINDS") -eq 3 ]] || fail "cursor not idempotent: $KINDS"
[[ $(grep -c '^agent_turn_complete$' <<<"$KINDS") -eq 2 ]] || fail "expected 2 turns"
pass "second turn: cursor idempotent, run reused"

# 4. The whole trail still verifies.
"$BIN" verify "$WORK/data" >/dev/null || fail "trail does not verify"
pass "trail verifies"

echo "PASS: all codex hook tests"
