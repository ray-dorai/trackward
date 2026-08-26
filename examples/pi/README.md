# pi → Trackward

One TypeScript extension that wires the [pi coding agent]
(`@earendil-works/pi-coding-agent`) into Trackward. Alongside OMP, this has
the strongest capture contract: pi's `tool_call` extension event is
awaited *before the tool executes*, so — like the Claude Code hooks and
unlike the Codex notify hook — intent is recorded in the signed chain
before anything runs.

## What gets recorded

- **`session_start`** — mints a Trackward run for the pi session
  (reused across resume/reload via `/tmp/trackward-pi-<session>.json`).
- **`user_message`** — every prompt, with its input source.
- **`tool_call`** — every bash/read/edit/write/grep/find/ls/custom tool
  invocation, recorded **before execution** with `call_id` + input.
- **`tool_result`** — paired result (flattened text, error flag) plus a
  first-class `tool_invocation` record.
- **`model_response`** — every assistant message at `message_end`.
- **`session_end`** — at shutdown, pi's session file (its ground-truth
  JSONL) is uploaded as a content-addressed `pi-session` artifact and
  its sha256 pinned into the chain.

## Install

1. Start the recorder (see the top-level README).
2. Auto-discovery — symlink (or copy) the extension:

   ```sh
   ln -s /PATH/TO/trackward/examples/pi/trackward-pi.ts ~/.pi/agent/extensions/
   ```

   Per-project instead: put it in `.pi/extensions/`. For a quick test:
   `pi -e /PATH/TO/trackward-pi.ts`.

3. Same env as the other capture layers: `TRACKWARD_SPOOL_DIR`
   (default `~/.trackward/spool`) and `TRACKWARD_ACTOR`.

Capture is a synchronous local spool append — it cannot hang the agent
and keeps working while the recorder is down (the spool drains when the
harvester returns). If the spool itself is unwritable the extension
warns once and keeps the agent running; set `TRACKWARD_FAIL_LOUD=1` to
hard-stop instead — the audit-first posture.

## Tests

```sh
examples/pi/run-tests.sh   # needs a built binary: cargo build
```

`runner.mjs` mocks pi's `ExtensionAPI`, drives the real extension
through a synthetic session (start → prompt → tool call/result →
assistant message → shutdown) plus a resume, and asserts on all eight
record kinds, pre-execution ordering, session-file pinning, run reuse,
and that the trail passes `trackward verify`.
