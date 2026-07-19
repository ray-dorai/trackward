/**
 * pi → Trackward. Records every prompt, tool call, tool result, and
 * assistant message into the trail, and pins pi's session file (the
 * ground truth) at shutdown.
 *
 * Capture is a **local spool append** — synchronous, microseconds,
 * cannot hang on a daemon, cannot be refused. The harvester
 * (`trackward serve` or `trackward harvest`) chains, signs, and ships
 * on its own clock. pi's `tool_call` extension event fires *before*
 * the tool executes, so intent is durably on disk before anything runs.
 *
 * Install: copy (or symlink) this file into ~/.pi/agent/extensions/,
 * or load ad hoc with `pi -e /PATH/TO/trackward-pi.ts`.
 *
 * Env:
 *   TRACKWARD_SPOOL_DIR   default ~/.trackward/spool
 *   TRACKWARD_ACTOR       default pi@$USER
 *   TRACKWARD_FAIL_LOUD   if set, spool errors abort the agent instead
 *                         of being logged once and swallowed
 */

import { appendFileSync, chmodSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createHash, randomUUID } from "node:crypto";
import { join } from "node:path";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";

const SPOOL_DIR =
	process.env.TRACKWARD_SPOOL_DIR ??
	join(process.env.HOME ?? ".", ".trackward/spool");
const ACTOR = process.env.TRACKWARD_ACTOR ?? `pi@${process.env.USER ?? "unknown"}`;
const FAIL_LOUD = !!process.env.TRACKWARD_FAIL_LOUD;

/** Spool-unwritable must not take the agent down unless asked to.
 * Warn once, then stay quiet (but keep trying). */
let warned = false;
function guarded(op: () => void): void {
	try {
		op();
		warned = false;
	} catch (e) {
		if (FAIL_LOUD) throw e;
		if (!warned) {
			warned = true;
			console.error(
				`[trackward] spool append failed (${e instanceof Error ? e.message : e}) — ` +
					`check ${SPOOL_DIR}. Suppressing further warnings.`,
			);
		}
	}
}

/** Run identity survives pi restarts (resume) via a per-session state file. */
function stateFile(sessionId: string): string {
	return `/tmp/trackward-pi-${sessionId}.json`;
}

function ensureRun(ctx: ExtensionContext): string {
	const sessionId = ctx.sessionManager.getSessionId();
	const state = stateFile(sessionId);
	if (existsSync(state)) {
		const parsed = JSON.parse(readFileSync(state, "utf8"));
		if (parsed?.run_id) return parsed.run_id;
	}
	const runId = randomUUID();
	writeFileSync(state, JSON.stringify({ run_id: runId, pi_session_id: sessionId }));
	emitRaw(sessionId, runId, "run_started", {
		agent: "pi",
		metadata: { pi_session_id: sessionId, cwd: ctx.sessionManager.getCwd() },
	});
	return runId;
}

function emitRaw(sessionId: string, run: string, kind: string, body: unknown): void {
	mkdirSync(SPOOL_DIR, { recursive: true, mode: 0o700 });
	const line = JSON.stringify({
		ts: new Date().toISOString(),
		actor: ACTOR,
		run,
		kind,
		body,
	});
	const file = join(SPOOL_DIR, `pi-${sessionId}.jsonl`);
	appendFileSync(file, line + "\n", { mode: 0o600 });
	try {
		chmodSync(file, 0o600);
	} catch {
		/* best effort */
	}
}

function emit(ctx: ExtensionContext, kind: string, body: unknown): void {
	const sessionId = ctx.sessionManager.getSessionId();
	emitRaw(sessionId, ensureRun(ctx), kind, body);
}

/** Flatten pi message content to text for the trail. */
function textOf(content: unknown): string {
	if (typeof content === "string") return content;
	if (!Array.isArray(content)) return "";
	return content
		.map((c: any) => (c?.type === "text" || c?.type === "input_text" ? c.text : `[${c?.type}]`))
		.join("");
}

export default function (pi: ExtensionAPI) {
	pi.on("session_start", async (ev, ctx) => {
		guarded(() => emit(ctx, "session_start", { reason: (ev as any).reason }));
	});

	pi.on("input", async (ev, ctx) => {
		guarded(() =>
			emit(ctx, "user_message", { prompt: (ev as any).text, source: (ev as any).source }),
		);
	});

	// Synchronous local append, awaited before the tool executes: intent
	// is durably on disk first, and nothing here can hang the agent.
	pi.on("tool_call", async (ev, ctx) => {
		const e = ev as any;
		guarded(() =>
			emit(ctx, "tool_call", { call_id: e.toolCallId, tool: e.toolName, input: e.input }),
		);
		return undefined; // never blocks
	});

	pi.on("tool_result", async (ev, ctx) => {
		const e = ev as any;
		const output = { content: textOf(e.content), isError: !!e.isError };
		guarded(() =>
			emit(ctx, "tool_result", { call_id: e.toolCallId, tool: e.toolName, output }),
		);
		guarded(() =>
			emit(ctx, "tool_invocation", {
				tool: e.toolName,
				input: e.input,
				output,
				status: e.isError ? "error" : "ok",
			}),
		);
	});

	pi.on("message_end", async (ev, ctx) => {
		const m = (ev as any).message;
		if (m?.role !== "assistant") return;
		guarded(() => emit(ctx, "model_response", { text: textOf(m.content) }));
	});

	pi.on("session_shutdown", async (ev, ctx) => {
		guarded(() => {
			// Ask the harvester to pin the ground-truth session file into
			// the signed chain, content-addressed.
			let sessionSha = "";
			const file = ctx.sessionManager.getSessionFile?.();
			if (file && existsSync(file)) {
				sessionSha = createHash("sha256").update(readFileSync(file)).digest("hex");
				emit(ctx, "artifact_file", {
					path: file,
					label: "pi-session",
					media_type: "application/x-ndjson",
					sha256: sessionSha,
				});
			}
			emit(ctx, "session_end", {
				reason: (ev as any).reason,
				session_file: file ?? "",
				session_sha256: sessionSha,
			});
		});
	});
}
