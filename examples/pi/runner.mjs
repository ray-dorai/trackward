// Test driver for the pi → Trackward extension. Loads the real
// extension, hands it a mock of pi's ExtensionAPI, and fires the same
// event sequence pi would during a session. Node ≥23 runs the .ts
// directly (type stripping); handlers are awaited like pi awaits them.
//
// Usage: node runner.mjs <phase>   (phase: session | resume)

import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

const here = dirname(fileURLToPath(import.meta.url));
const extension = process.env.TRACKWARD_EXTENSION ?? join(here, "trackward-pi.ts");
const register = (await import(extension)).default;

const handlers = new Map();
const pi = {
  on(event, handler) {
    handlers.set(event, handler);
  },
  registerCommand() {},
  registerTool() {},
  registerShortcut() {},
};
await register(pi);

const ctx = {
  sessionManager: {
    getSessionId: () => "pisess1",
    getSessionFile: () => process.env.FAKE_SESSION_FILE,
    getCwd: () => "/tmp",
  },
  ui: { setTheme() {} },
};

async function fire(event, payload) {
  const h = handlers.get(event);
  if (h) await h({ type: event, ...payload }, ctx);
}

const phase = process.argv[2] ?? "session";

if (phase === "session") {
  await fire("session_start", { reason: "startup" });
  await fire("input", { text: "list my files", source: "interactive" });
  await fire("tool_call", {
    toolCallId: "tc1",
    toolName: "bash",
    input: { command: "ls" },
  });
  await fire("tool_result", {
    toolCallId: "tc1",
    toolName: "bash",
    input: { command: "ls" },
    content: [{ type: "text", text: "a b c" }],
    isError: false,
  });
  await fire("message_end", {
    message: { role: "assistant", content: [{ type: "text", text: "done" }] },
  });
  await fire("session_shutdown", { reason: "quit" });
} else if (phase === "resume") {
  // Same session id, new process: the run must be reused, not re-minted.
  await fire("session_start", { reason: "resume" });
  await fire("input", { text: "and again", source: "interactive" });
  await fire("session_shutdown", { reason: "quit" });
} else {
  throw new Error(`unknown phase ${phase}`);
}
