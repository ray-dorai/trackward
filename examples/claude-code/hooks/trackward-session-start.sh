#!/usr/bin/env bash
# SessionStart hook: mint a Trackward run id for this Claude Code
# session, stash it in a session-state file the other hooks read, and
# spool a `run_started` record.
#
# Hook input (stdin JSON): { session_id, source, cwd, ... }

set -euo pipefail
source "$(dirname "$0")/trackward-lib.sh"

INPUT=$(cat)
SESSION_ID=$(echo "$INPUT" | jq -r '.session_id // "unknown"')
SOURCE=$(echo "$INPUT" | jq -r '.source // "unknown"')
CWD=$(echo "$INPUT" | jq -r '.cwd // ""')

STATE="/tmp/trackward-claude-${SESSION_ID}.json"

# If a run already exists for this session (resume), keep it.
if [[ -f "$STATE" ]]; then
  exit 0
fi

RUN=$(uuidgen 2>/dev/null || echo "cc-${SESSION_ID}-$(date +%s%N)")
jq -n --arg run "$RUN" --arg sid "$SESSION_ID" \
  '{run_id: $run, claude_session_id: $sid}' > "$STATE"

trackward_emit "$SESSION_ID" "$RUN" run_started "$(jq -n \
  --arg sid "$SESSION_ID" --arg src "$SOURCE" --arg cwd "$CWD" \
  '{agent: "claude-code", metadata: {claude_session_id: $sid, source: $src, cwd: $cwd}}')"
