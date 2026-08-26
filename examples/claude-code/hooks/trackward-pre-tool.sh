#!/usr/bin/env bash
# PreToolUse hook: spool a `tool_call` record before the tool runs —
# intent lands durably on this disk before the action executes.
#
# Stash the call_id in a per-session pending file so PostToolUse can
# correlate the result. Exit 0 to allow; exit 2 to block (we don't
# block here — Trackward records, doesn't enforce policy in this hook).

set -euo pipefail
source "$(dirname "$0")/trackward-lib.sh"

INPUT=$(cat)
SESSION_ID=$(echo "$INPUT" | jq -r '.session_id // "unknown"')
TOOL_NAME=$(echo "$INPUT" | jq -r '.tool_name // "unknown"')
TOOL_INPUT=$(echo "$INPUT" | jq -c '.tool_input // {}')

STATE="/tmp/trackward-claude-${SESSION_ID}.json"
[[ -f "$STATE" ]] || exit 0
RUN=$(jq -r .run_id "$STATE")

# Current Claude Code supplies a stable tool_use_id to both pre/post events.
# Retain a synthesized fallback for older releases.
CALL_ID=$(echo "$INPUT" | jq -r '.tool_use_id // empty')
[[ -n "$CALL_ID" ]] || CALL_ID="cc-$(date +%s%N)-$$"
PENDING="/tmp/trackward-claude-${SESSION_ID}-pending.jsonl"
jq -n --arg cid "$CALL_ID" --arg tool "$TOOL_NAME" --argjson input "$TOOL_INPUT" \
  '{call_id: $cid, tool: $tool, input: $input}' >> "$PENDING"

trackward_emit "$SESSION_ID" "$RUN" tool_call "$(jq -n \
  --arg cid "$CALL_ID" --arg tool "$TOOL_NAME" --argjson input "$TOOL_INPUT" \
  '{call_id: $cid, tool: $tool, input: $input}')"
