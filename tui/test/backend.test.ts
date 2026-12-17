/**
 * The backend child seam against the mock backend *as a child process* —
 * the real spawn/pipe/exit shape. Asserts the boot ordering the protocol
 * guarantees (the report first, the boot session's announcement before
 * anything else on its stream), the fire-and-forget send path, the loud
 * spawn-failure report, and the stdin-close contractual shutdown.
 */

import assert from "node:assert/strict";
import { describe, test } from "node:test";

import { Backend } from "../src/backend.ts";
import type { ParsedServerFrame } from "../src/protocol.ts";

const MOCK = new URL("../src/mock-backend.ts", import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1");

async function until(assertion: () => boolean, timeoutMs = 8000, what = "condition"): Promise<void> {
	const deadline = Date.now() + timeoutMs;
	while (Date.now() < deadline) {
		if (assertion()) return;
		await new Promise(resolve => setTimeout(resolve, 25));
	}
	throw new Error(`timeout waiting for ${what}`);
}

function rigUp(scenario = "basic") {
	const frames: ParsedServerFrame[] = [];
	let exitResolve!: (value: { code: number | null; graceful: boolean; stderrTail: string[] }) => void;
	const exitPromise = new Promise<{ code: number | null; graceful: boolean; stderrTail: string[] }>(resolve => {
		exitResolve = resolve;
	});
	const backend = Backend.spawn(
		{ bin: process.execPath, args: [MOCK, "--scenario", scenario], cwd: process.cwd() },
		{
			onFrame: frame => frames.push(frame),
			onExit: exit => exitResolve(exit),
		},
	);
	return { frames, backend, exitPromise };
}

const typeOf = (frame: ParsedServerFrame): string | undefined => {
	if (frame.kind === "control") return frame.frame.type;
	if (frame.kind === "event") return frame.event.type;
	return frame.type;
};

async function answerAuthorize(selected: string[]) {
	const { frames, backend, exitPromise } = rigUp("authorize");
	await until(() => frames.some(f => typeOf(f) === "session_opened"), 8000, "boot announcement");
	const opened = frames.find(f => typeOf(f) === "session_opened");
	if (opened?.kind !== "event" || opened.event.type !== "session_opened") throw new Error("expected session_opened");
	backend.message(opened.event.id, "request a modification batch");
	await until(() => frames.some(f => f.kind === "event" && f.event.type === "interaction_request"), 8000, "authorize request");
	const request = frames.find(f => f.kind === "event" && f.event.type === "interaction_request");
	if (request?.kind !== "event" || request.event.type !== "interaction_request") throw new Error("expected interaction_request");
	assert.strictEqual(request.event.ui_type, "native:tree_select");
	const requestId = request.event.id;
	const payload = request.event.payload;
	backend.interactionResponse(opened.event.id, requestId, { selected });
	await until(() => frames.some(f => typeOf(f) === "run_finished"), 8000, "authorize run finish");
	assert.ok(frames.some(f => f.kind === "event" && f.event.type === "interaction_settled" && f.event.id === requestId));
	const report = frames.flatMap(frame =>
		frame.kind === "event" && frame.event.type === "text_delta" ? [frame.event.text] : [],
	).join("");
	backend.shutdown();
	await exitPromise;
	return { payload, report };
}

describe("backend: the child seam over the mock", () => {
	test("boot ordering: the report first, then the boot session's announcement, catalogs, model, replay", { timeout: 15000 }, async () => {
		const { frames, backend, exitPromise } = rigUp("replay");
		await until(() => frames.some(f => typeOf(f) === "replay_end"), 8000, "replay bracket");
		const types = frames.map(typeOf);
		assert.strictEqual(types[0], "report");
		// session_opened is the first event emission (the routing
		// guarantee: a stream is announced before any frame on its stamp).
		assert.strictEqual(types[1], "session_opened");
		assert.ok((types).includes("skills_available"));
		assert.ok((types).includes("sessions_available"));
		assert.ok((types).includes("models_available"));
		assert.ok((types).includes("model_selected"));
		assert.strictEqual(types[types.length - 1], "replay_end");
		backend.shutdown();
		const exit = await exitPromise;
		assert.strictEqual(exit.code, 0);
		assert.strictEqual(exit.graceful, true);
	});

	test("a message starts a run; outcomes arrive as events on the boot stream", { timeout: 20000 }, async () => {
		const { frames, backend, exitPromise } = rigUp("basic");
		await until(() => frames.some(f => typeOf(f) === "session_opened"), 8000, "boot announcement");
		const opened = frames.find(f => typeOf(f) === "session_opened");
		if (opened?.kind !== "event" || opened.event.type !== "session_opened") {
			throw new Error("expected the boot's session_opened");
		}
		// The routing key arrives ON the boot's stamped session_opened (v19
		// — there is no handshake ack to carry it).
		const session = opened.event.id;
		assert.strictEqual(opened.stream, session);
		backend.message(session, "say the markdown thing");
		await until(() => frames.some(f => typeOf(f) === "run_finished"), 10000, "run_finished");
		const stamped = frames.filter(f => f.kind === "event" && f.event.type === "user_message");
		assert.ok((stamped.length) > (0));
		for (const frame of stamped) {
			if (frame.kind === "event") assert.strictEqual(frame.stream, session);
		}
		backend.shutdown();
		await exitPromise;
	});

	test("tree_select completes the request/answer/settle/run roundtrip", { timeout: 15000 }, async () => {
		const { frames, backend, exitPromise } = rigUp("tree_select");
		await until(() => frames.some(f => typeOf(f) === "session_opened"), 8000, "boot announcement");
		const opened = frames.find(f => typeOf(f) === "session_opened");
		if (opened?.kind !== "event" || opened.event.type !== "session_opened") throw new Error("expected session_opened");
		backend.message(opened.event.id, "choose the review scope");
		await until(() => frames.some(f => f.kind === "event" && f.event.type === "interaction_request"), 8000, "tree request");
		const request = frames.find(f => f.kind === "event" && f.event.type === "interaction_request");
		if (request?.kind !== "event" || request.event.type !== "interaction_request") throw new Error("expected interaction_request");
		assert.strictEqual(request.event.ui_type, "native:tree_select");
		const requestId = request.event.id;
		backend.interactionResponse(opened.event.id, requestId, { selected: ["app"] });
		await until(() => frames.some(f => typeOf(f) === "run_finished"), 8000, "tree run finish");
		assert.ok(frames.some(f => f.kind === "event" && f.event.type === "interaction_settled" && f.event.id === requestId));
		assert.ok(frames.some(f => f.kind === "event" && f.event.type === "text_delta" && f.event.text.includes("Selected ranges: app")));
		backend.shutdown();
		await exitPromise;
	});

	test("tree_display: the select card with a display tree roundtrips with its yes/no answer and note", { timeout: 15000 }, async () => {
		const { frames, backend, exitPromise } = rigUp("tree_display");
		await until(() => frames.some(f => typeOf(f) === "session_opened"), 8000, "boot announcement");
		const opened = frames.find(f => typeOf(f) === "session_opened");
		if (opened?.kind !== "event" || opened.event.type !== "session_opened") throw new Error("expected session_opened");
		backend.message(opened.event.id, "run the Python migration over src");
		await until(() => frames.some(f => f.kind === "event" && f.event.type === "interaction_request"), 8000, "display request");
		const request = frames.find(f => f.kind === "event" && f.event.type === "interaction_request");
		if (request?.kind !== "event" || request.event.type !== "interaction_request") throw new Error("expected interaction_request");
		assert.strictEqual(request.event.ui_type, "native:select_one");
		const payload = request.event.payload as { options?: Array<{ label: string }>; display?: { kind: string; roots?: unknown[] } };
		assert.deepStrictEqual(payload.options?.map(option => option.label), ["Apply", "Deny"]);
		assert.strictEqual(payload.display?.kind, "tree");
		assert.ok((payload.display?.roots?.length ?? 0) > 0);
		const requestId = request.event.id;
		backend.interactionResponse(opened.event.id, requestId, { selected: ["Apply"], text: "scoped to src" });
		await until(() => frames.some(f => typeOf(f) === "run_finished"), 8000, "display run finish");
		assert.ok(frames.some(f => f.kind === "event" && f.event.type === "interaction_settled" && f.event.id === requestId));
		const text = frames
			.flatMap(frame => frame.kind === "event" && frame.event.type === "text_delta" ? [frame.event.text] : [])
			.join("");
		assert.ok(text.includes("Applied all staged changes."));
		assert.ok(text.includes("scoped to src"));
		backend.shutdown();
		await exitPromise;
	});

	test("authorize expands group ranges, retains static decisions, and reports every path", { timeout: 15000 }, async () => {
		const { payload: value, report } = await answerAuthorize(["git", "home-config"]);
		const payload = value as {
			title: string;
			detail: string;
			selected: string[];
			roots: Array<{ id: string; children: Array<{ id: string }> }>;
		};
		assert.strictEqual(payload.title, "Approve modifications");
		assert.match(payload.detail, /Mock extension: release/);
		assert.match(payload.detail, /1 allowed path, 1 denied path/);
		assert.deepStrictEqual(payload.selected, ["git", "home-config"]);
		assert.deepStrictEqual(payload.roots.map(root => root.id), ["git", "home-config"]);
		assert.deepStrictEqual(
			payload.roots.flatMap(root => root.children.map(leaf => leaf.id)),
			[".git/config", ".git/HEAD", "~/.config/tabit/config.toml"],
		);
		assert.strictEqual(
			report,
			"Authorization result for mock extension `release`:\n\n" +
				"Allowed:\n" +
				"- README.md (static allow)\n" +
				"- .git/config (selected)\n" +
				"- .git/HEAD (selected)\n" +
				"- ~/.config/tabit/config.toml (selected)\n\n" +
				"Denied:\n" +
				`- ${process.platform === "win32" ? "C:/Windows/system32/tabit-mock.conf" : "/etc/tabit-mock.conf"} (static deny)\n`,
		);
	});

	test("authorize denies unselected ask leaves without changing static policy", { timeout: 15000 }, async () => {
		const { report } = await answerAuthorize([".git/config"]);
		assert.strictEqual(
			report,
			"Authorization result for mock extension `release`:\n\n" +
				"Allowed:\n" +
				"- README.md (static allow)\n" +
				"- .git/config (selected)\n\n" +
				"Denied:\n" +
				`- ${process.platform === "win32" ? "C:/Windows/system32/tabit-mock.conf" : "/etc/tabit-mock.conf"} (static deny)\n` +
				"- .git/HEAD (not selected)\n" +
				"- ~/.config/tabit/config.toml (not selected)\n",
		);
	});

	test("login folds the world and re-announces both frames (the ack); a bad login is error { kind: auth }", { timeout: 15000 }, async () => {
		const { frames, backend, exitPromise } = rigUp("basic");
		await until(() => frames.some(f => typeOf(f) === "providers_available"), 8000, "boot catalog");
		const catalogs = () => frames.filter(f => f.kind === "event" && f.event.type === "models_available");
		const statuses = () => frames.filter(f => f.kind === "event" && f.event.type === "providers_available");

		// The boot act: one usable provider in the catalog; the status
		// frame names every configured provider's key source (v22).
		const bootCatalog = catalogs()[0]!;
		if (bootCatalog.kind !== "event" || bootCatalog.event.type !== "models_available") throw new Error("catalog");
		assert.deepStrictEqual(bootCatalog.event.providers.map(p => p.id), ["mock"]);
		const bootStatus = statuses()[0]!;
		if (bootStatus.kind !== "event" || bootStatus.event.type !== "providers_available") throw new Error("status");
		assert.deepStrictEqual(
			bootStatus.event.providers.map(p => `${p.id}:${p.auth}`),
			["locked:none", "mock:keyless"],
		);

		// login lands the key; the re-announced pair is the ack.
		backend.login("locked", "test-key");
		await until(() => catalogs().length === 2 && statuses().length === 2, 8000, "re-announced world");
		const after = catalogs()[1]!;
		if (after.kind !== "event" || after.event.type !== "models_available") throw new Error("catalog");
		assert.deepStrictEqual(after.event.providers.map(p => p.id).sort(), ["locked", "mock"]);
		const afterStatus = statuses()[1]!;
		if (afterStatus.kind !== "event" || afterStatus.event.type !== "providers_available") throw new Error("status");
		assert.deepStrictEqual(
			afterStatus.event.providers.map(p => `${p.id}:${p.auth}`),
			["locked:stored", "mock:keyless"],
		);

		// An empty key is rejected in-band: notice { id: auth.failed,
		// level: error }, no re-fold.
		backend.login("locked", "  ");
		await until(() => frames.some(f => f.kind === "event" && f.event.type === "notice"), 8000, "auth error");
		const err = frames.find(f => f.kind === "event" && f.event.type === "notice");
		if (err?.kind !== "event" || err.event.type !== "notice") throw new Error("notice frame");
		assert.strictEqual(err.event.id, "auth.failed");
		assert.strictEqual(err.event.level, "error");
		assert.strictEqual(err.stream, undefined); // backend-level

		// logout is total: unknown provider is a no-op, still acked.
		backend.logout("no-such-provider");
		await until(() => catalogs().length === 3 && statuses().length === 3, 8000, "logout ack");
		// logout of the stored provider returns it to login's target.
		backend.logout("locked");
		await until(() => statuses().length === 4, 8000, "logout fold");
		const finalStatus = statuses()[3]!;
		if (finalStatus.kind !== "event" || finalStatus.event.type !== "providers_available") throw new Error("status");
		assert.deepStrictEqual(
			finalStatus.event.providers.map(p => `${p.id}:${p.auth}`),
			["locked:none", "mock:keyless"],
		);
		backend.shutdown();
		await exitPromise;
	});

	test("spawn failure is a loud ungraceful exit, not a silent hang", { timeout: 10000 }, async () => {
		const exitPromise = new Promise<{ graceful: boolean; stderrTail: string[] }>(resolve => {
			Backend.spawn(
				{ bin: "definitely-not-a-real-tabit-binary", args: ["--json"] },
				{ onFrame: () => {}, onExit: exit => resolve(exit) },
			);
		});
		const exit = await exitPromise;
		assert.strictEqual(exit.graceful, false);
		assert.ok((exit.stderrTail.join("\n")).includes("spawn failed"));
	});
});

describe("backend: the gallery scenario's boot act", () => {
	test("paints every common block once; the notices close the act, unstamped, pinned error last", { timeout: 15000 }, async () => {
		const { frames, backend, exitPromise } = rigUp("gallery");
		await until(
			() => frames.some(f => f.kind === "event" && f.event.type === "notice" && f.event.id === "auth.failed"),
			8000,
			"the gallery's pinned notice",
		);
		const types = frames.map(typeOf);
		for (const expected of [
			"user_message", "turn_started", "reasoning_delta", "text_delta",
			"tool_call", "tool_result", "completion_call", "turn_committed",
			"run_finished", "compaction_begin", "compaction_step", "compaction_end",
			"turn_truncated", "run_failed", "message_queued", "messages_discarded",
			"run_aborted", "compaction_failed", "notice",
		]) {
			assert.ok(types.includes(expected), `the gallery emits ${expected}`);
		}
		// One tool result is the failed shape (the red tool slab's exhibit).
		assert.ok(
			frames.some(f => f.kind === "event" && f.event.type === "tool_result" && f.event.status.status === "failed"),
			"a failed tool result is part of the exhibit",
		);
		// The three notices close the act — emitted after every turn so the
		// transients never age — all backend-level (unstamped), warn, info,
		// then the pinned error the dock shows with the +2 overflow.
		const tail = frames.slice(-3);
		assert.deepStrictEqual(
			tail.map(f => f.kind === "event" && f.event.type === "notice" ? `${f.event.id}:${f.event.level}` : "not a notice"),
			["persist.degraded:warn", "startup:info", "auth.failed:error"],
		);
		for (const frame of tail) {
			if (frame.kind !== "event") throw new Error("the notice tail must be event frames");
			assert.strictEqual(frame.stream, undefined);
		}
		backend.shutdown();
		const exit = await exitPromise;
		assert.strictEqual(exit.code, 0);
		assert.strictEqual(exit.graceful, true);
	});
});

describe("backend: the /mock gallery command", () => {
	test("mock_emit round-trips a canned event on the named stream", { timeout: 15000 }, async () => {
		const { frames, backend, exitPromise } = rigUp("basic");
		await until(() => frames.some(f => typeOf(f) === "session_opened"), 8000, "boot announcement");
		const opened = frames.find(f => typeOf(f) === "session_opened");
		if (opened?.kind !== "event" || opened.event.type !== "session_opened") {
			throw new Error("expected the boot's session_opened");
		}
		backend.mockEmit(opened.event.id, { type: "notice", id: "auth.failed", level: "error", text: "pinned" });
		await until(
			() => frames.some(f => f.kind === "event" && f.event.type === "notice" && f.event.id === "auth.failed"),
			8000,
			"the canned notice",
		);
		backend.shutdown();
		const exit = await exitPromise;
		assert.strictEqual(exit.code, 0);
	});
});
