#!/usr/bin/env bash
# SessionEnd hook: final transcript snapshot, then an `artifact_file`
# request so the harvester pins the ground-truth transcript (by path +
# sha256, content-addressed) into the signed chain, then a closing
# `session_end` record.

set -euo pipefail
source "$(dirname "$0")/trackward-lib.sh"

INPUT=$(cat)
SESSION_ID=$(echo "$INPUT" | jq -r '.session_id // "unknown"')
TRANSCRIPT=$(echo "$INPUT" | jq -r '.transcript_path // ""')
REASON=$(echo "$INPUT" | jq -r '.reason // "unknown"')

STATE="/tmp/trackward-claude-${SESSION_ID}.json"
[[ -f "$STATE" ]] || exit 0
RUN=$(jq -r .run_id "$STATE")

# Final snapshot pass before we close out — catches any transcript lines
# written between the last PostToolUse/Stop and now.
echo "$INPUT" | "$(dirname "$0")/trackward-snapshot.sh" || true

# Ask the harvester to pin the ground-truth transcript file. The sha256
# freezes the exact contents as of session end; the harvester re-hashes
# on ingest and records a mismatch as artifact_error.
TRANSCRIPT_SHA256=""
if [[ -n "$TRANSCRIPT" && -f "$TRANSCRIPT" ]]; then
  TRANSCRIPT_SHA256=$(sha256sum "$TRANSCRIPT" | cut -d' ' -f1)
  trackward_emit "$SESSION_ID" "$RUN" artifact_file "$(jq -n \
    --arg p "$TRANSCRIPT" --arg h "$TRANSCRIPT_SHA256" \
    '{path: $p, label: "claude-code-transcript",
      media_type: "application/x-ndjson", sha256: $h}')"
fi

trackward_emit "$SESSION_ID" "$RUN" session_end "$(jq -n \
  --arg r "$REASON" --arg t "$TRANSCRIPT" --arg h "$TRANSCRIPT_SHA256" \
  '{reason: $r, transcript_path: $t, transcript_sha256: $h}')"

rm -f "/tmp/trackward-claude-${SESSION_ID}-pending.jsonl" "$STATE"
