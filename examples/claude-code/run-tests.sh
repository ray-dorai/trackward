#!/usr/bin/env bash
# Contract harness for the current Claude Code hook payload surface.

set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
BIN="$REPO/target/release/trackward"
[[ -x "$BIN" ]] || BIN="$REPO/target/debug/trackward"
[[ -x "$BIN" ]] || { echo "build first: cargo build"; exit 2; }

WORK=$(mktemp -d /tmp/tw-claude-test.XXXXXX)
SID=claudesess1
cleanup() {
  rm -rf "$WORK" "/tmp/trackward-claude-${SID}.json" \
    "/tmp/trackward-claude-${SID}-pending.jsonl" \
    "/tmp/trackward-claude-${SID}-cursor"
}
trap cleanup EXIT
fail() { echo "FAIL: $*"; exit 1; }
pass() { echo "  ok: $*"; }

export TRACKWARD_SPOOL_DIR="$WORK/spool"
export TRACKWARD_DATA_DIR="$WORK/data"
export TRACKWARD_ACTOR=claude-code@test
TRANSCRIPT="$WORK/transcript.jsonl"
printf '%s\n' \
  '{"type":"user","message":{"role":"user","content":"hello"}}' \
  '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}' \
  > "$TRANSCRIPT"

payload() {
  jq -cn --arg sid "$SID" --arg transcript "$TRANSCRIPT" "$1"
}
fire() { local hook="$1" json="$2"; printf '%s\n' "$json" | "$HERE/hooks/$hook"; }

fire trackward-session-start.sh "$(payload '{session_id:$sid,source:"startup",cwd:"/tmp",transcript_path:$transcript}')"
fire trackward-user-prompt.sh "$(payload '{session_id:$sid,prompt:"hello",transcript_path:$transcript}')"
fire trackward-pre-tool.sh "$(payload '{session_id:$sid,tool_name:"Bash",tool_use_id:"tool-ok",tool_input:{command:"true"},transcript_path:$transcript}')"
fire trackward-post-tool.sh "$(payload '{session_id:$sid,tool_name:"Bash",tool_use_id:"tool-ok",tool_input:{command:"true"},tool_response:{stdout:""},transcript_path:$transcript}')"
fire trackward-pre-tool.sh "$(payload '{session_id:$sid,tool_name:"Bash",tool_use_id:"tool-fail",tool_input:{command:"false"},transcript_path:$transcript}')"
fire trackward-post-tool-failure.sh "$(payload '{session_id:$sid,tool_name:"Bash",tool_use_id:"tool-fail",tool_input:{command:"false"},error:"exit status 1",transcript_path:$transcript}')"
fire trackward-stop.sh "$(payload '{session_id:$sid,transcript_path:$transcript,stop_hook_active:false}')"
fire trackward-session-end.sh "$(payload '{session_id:$sid,transcript_path:$transcript,reason:"prompt_input_exit"}')"

"$BIN" harvest >/dev/null || fail "harvest failed"
DAY=$(find "$WORK/data" -name '*.jsonl' | head -1)
[[ -n "$DAY" ]] || fail "no day file"
for kind in run_started user_message tool_call tool_result tool_invocation model_response task_complete artifact session_end; do
  jq -e --arg kind "$kind" 'select(.kind==$kind)' "$DAY" >/dev/null || fail "missing $kind"
done
jq -e 'select(.kind=="tool_call" and .body.call_id=="tool-ok")' "$DAY" >/dev/null \
  || fail "did not preserve Claude tool_use_id"
jq -e 'select(.kind=="tool_invocation" and .body.status=="error" and .body.call_id=="tool-fail")' "$DAY" >/dev/null \
  || fail "failed tool invocation was not correlated and recorded"
"$BIN" verify "$WORK/data" >/dev/null || fail "trail does not verify"
pass "current hook schema, success/failure correlation, transcript pin, and trail verification"
echo "PASS: all Claude Code hook tests"
