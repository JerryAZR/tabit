/**
 * A protocol-faithful mock `tabit-core --json` for offline verification:
 * same report model (v19 — the backend speaks first, there is no
 * initialize handshake), same event vocabulary, same ordering rules (steer
 * boundaries, abort-before-terminal discards, interaction closing via
 * `interaction_settled` (v17) with run terminals as the net). Spoken as a child process (`node src/mock-backend.ts
 * --scenario X`) so the TUI-side tests exercise the real spawn/pipe/Ctrl+C
 * shape, not an in-process shortcut.
 *
 * Scenarios: basic | tools | subagent | steer | ask | tree_select | tree_display |
 * authorize | replay | crash | gallery. Every scenario also honors abort,
 * interaction_response, and stdin-close.
 * The subagent scenario ends with the child's v23 `session_closed` (the
 * pool kill, delayed). `continue` answers with a bare turn — no
 * `user_message` (the wire's "nothing new" shape), a no-op when the
 * conversation is empty (contract) or a run is live (the real backend
 * parks the intent; the mock keeps it simple).
 * Scope: the scenarios above are the contract — other commands
 * (`new_session`, `open_session`, `checkout`, `model`, `compact`,
 * `continue`) are total-semantics no-ops here, and the mock does not
 * model error kinds (unknown session, empty message) the real backend
 * produces; grow it per-scenario when a test needs them. The gallery
 * scenario is the visual-review exception: its boot act paints every
 * common block once (including the failure/abort outcomes no other
 * scenario emits), then messages fall through to the basic run.
 */

import * as readline from "node:readline";

import { MOCK_TREE_SELECT_PAYLOAD } from "./mock-events.ts";
import { PROTOCOL_VERSION, type AvailableModel, type ProviderAuth } from "./protocol.ts";

const scenario = process.argv.includes("--scenario") ? process.argv[process.argv.indexOf("--scenario") + 1] : "basic";

const BOOT = "0190MOCKBOOTSESSION0000000000000";
const CHILD = "0190MOOCKCHILDSESSION00000000000";

let out = "";
const emit = (frame: Record<string, unknown>) => {
	out += `${JSON.stringify(frame)}\n`;
};
const flush = () => {
	if (out) {
		process.stdout.write(out);
		out = "";
	}
};
const emitNow = (frame: Record<string, unknown>) => {
	emit(frame);
	flush();
};
const emitEvent = (stream: string | undefined, event: Record<string, unknown>) => {
	emitNow(stream ? { type: event.type, stream, ...event } : event);
};
const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));

const usage = (i: number, o: number) => ({
	input_tokens: i,
	output_tokens: o,
	total_tokens: i + o,
	cached_input_tokens: 0,
	cache_creation_input_tokens: 0,
});

// v13: dollars stamped at commit from the rates in effect (the mock's
// rate card: $1/M in, $4/M out; cache legs are zero in the mock usage).
const cost = (i: number, o: number) => +((i * 1 + o * 4) / 1e6).toFixed(6);

const BASIC_MARKDOWN = [
	"# Mock run\n\n",
	"Here is a **streamed** answer with a code block:\n\n",
	"```rust\n",
	'fn main() {\n    println!("hello from the mock");\n}\n```\n\n',
	"And a list:\n\n",
	"- one\n- two\n- three\n\n",
	"The run will commit and finish. ",
];

let running = false;
/** Whether any message ever arrived — `continue` no-ops on an empty
 *  conversation (the wire contract). */
let hasHistory = false;
let turnSeq = 0;
const nextId = (prefix: string) => `${prefix}${String(++turnSeq).padStart(4, "0")}`;

// v10 stamps: each scenario sets its run's start; terminals pair it with
// the terminal's own time. The child subagent run tracks its own start.
let runStartedAt = 0;
let childStartedAt = 0;
const ts = () => Date.now();

async function runTurn(stream: string, texts: string[], onMid?: () => Promise<void>): Promise<void> {
	const turn = nextId("turn-");
	emitEvent(stream, { type: "turn_started", id: turn, started_at_ms: ts() });
	for (const chunk of texts) {
		emitEvent(stream, { type: "text_delta", turn_id: turn, text: chunk });
		await sleep(20);
	}
	if (onMid) await onMid();
	emitEvent(stream, { type: "completion_call", turn_id: turn, usage: usage(421, 137), cost: cost(421, 137) });
	emitEvent(stream, { type: "turn_committed", id: turn, completed_at_ms: ts() });
}

async function basicRun(session: string): Promise<void> {
	runStartedAt = ts();
	emitEvent(session, {
		type: "user_message",
		text: "say the markdown thing",
		entry_id: nextId("entry-"),
	});
	await runTurn(session, BASIC_MARKDOWN);
	emitEvent(session, {
		type: "run_finished",
		output: "done",
		durable: true,
		started_at_ms: runStartedAt,
		completed_at_ms: ts(),
	});
	running = false;
}

const EDIT_DETAILS = {
	diff: {
		first_changed_line: 4,
		hunks: [
			{
				old_start: 3,
				old_lines: 3,
				new_start: 3,
				new_lines: 3,
				lines: [
					{ kind: "context", text: "fn main() {" },
					{ kind: "removed", text: '    println!("old");' },
					{ kind: "added", text: '    println!("new");' },
					{ kind: "context", text: "}" },
				],
			},
		],
	},
	outcomes: [{ index: 0, applied: true }],
};

async function toolsRun(session: string): Promise<void> {
	runStartedAt = ts();
	emitEvent(session, { type: "user_message", text: "edit then ask", entry_id: nextId("entry-") });
	const turn = nextId("turn-");
	emitEvent(session, { type: "turn_started", id: turn, started_at_ms: ts() });
	// Leading text and the tool call in the SAME synchronous emit block —
	// one pipe flush, the batching case the drain-before-boundary fix
	// exists for (deltas must land before the call re-shapes the model).
	emitEvent(session, { type: "text_delta", turn_id: turn, text: "I will edit then test. " });
	emitEvent(session, {
		type: "tool_call",
		turn_id: turn,
		name: "edit",
		call_id: "call-edit-1",
		internal_call_id: "int-edit-1",
		arguments: JSON.stringify({ path: "src/main.rs", edits: [{ old: "old", new: "new" }] }),
	});
	await sleep(60);
	emitEvent(session, {
		type: "tool_result",
		turn_id: turn,
		entry_id: nextId("entry-"),
		name: "edit",
		internal_call_id: "int-edit-1",
		content: "Edited src/main.rs (1 of 1 block applied; +1/-1 lines, first change at line 4)",
		status: { status: "success" },
		details: EDIT_DETAILS,
	});

	emitEvent(session, {
		type: "tool_call",
		turn_id: turn,
		name: "bash",
		call_id: "call-bash-1",
		internal_call_id: "int-bash-1",
		arguments: JSON.stringify({ command: "cargo test --workspace" }),
	});
	// The permission gate: a native:select_one card, open while the tool
	// waits. A run terminal would close it unanswered.
	const request = nextId("ask-");
	emitEvent(session, {
		type: "interaction_request",
		id: request,
		ui_type: "native:select_one",
		payload: {
			title: "Run command?",
			body: "cargo test --workspace",
			options: [{ label: "Allow" }, { label: "Always allow" }, { label: "Deny" }],
			free_text: true,
		},
	});
	await waitForResponse(session, request);
	emitEvent(session, {
		type: "tool_result",
		turn_id: turn,
		entry_id: nextId("entry-"),
		name: "bash",
		internal_call_id: "int-bash-1",
		content: "test result: ok. 42 passed; 0 failed",
		status: { status: "success" },
	});

	await runTurnTail(session, turn, "Edited and tested.");
	emitEvent(session, {
		type: "run_finished",
		output: "done",
		durable: true,
		started_at_ms: runStartedAt,
		completed_at_ms: ts(),
	});
	running = false;
}

async function runTurnTail(session: string, turn: string, text: string): Promise<void> {
	emitEvent(session, { type: "text_delta", turn_id: turn, text });
	emitEvent(session, { type: "completion_call", turn_id: turn, usage: usage(900, 210), cost: cost(900, 210) });
	emitEvent(session, { type: "turn_committed", id: turn, completed_at_ms: ts() });
}

async function subagentRun(session: string): Promise<void> {
	runStartedAt = ts();
	emitEvent(session, { type: "user_message", text: "delegate research", entry_id: nextId("entry-") });
	const turn = nextId("turn-");
	emitEvent(session, { type: "turn_started", id: turn, started_at_ms: ts() });
	emitEvent(session, {
		type: "tool_call",
		turn_id: turn,
		name: "subagent",
		call_id: "call-sub-1",
		internal_call_id: "int-sub-1",
		arguments: JSON.stringify({ task: "survey the diff landscape" }),
	});

	// The child: announced with `parent` + `parent_call`, its whole run on
	// its own stamp (v7's exact pairing).
	childStartedAt = ts();
	emitEvent(CHILD, {
		type: "session_opened",
		id: CHILD,
		path: "",
		cwd: process.cwd(),
		resumed: false,
		parent: session,
		parent_call: "int-sub-1",
	});
	// v24: the creation-time selection announcement — one home, every
	// visibility path (children are full session hosts).
	emitEvent(CHILD, { type: "model_selected", provider: "mock", model: "child-model", thinking_level: null });
	emitEvent(CHILD, { type: "user_message", text: "survey the diff landscape", entry_id: nextId("entry-") });
	await runTurn(CHILD, ["The child surveyed ", "three libraries ", "and preferred none.\n"]);
	emitEvent(CHILD, {
		type: "run_finished",
		output: "preferred none",
		durable: true,
		started_at_ms: childStartedAt,
		completed_at_ms: ts(),
	});

	emitEvent(session, {
		type: "tool_result",
		turn_id: turn,
		entry_id: nextId("entry-"),
		name: "subagent",
		internal_call_id: "int-sub-1",
		content: "The child surveyed three libraries and preferred none.",
		status: { status: "success" },
		// Pairing-only cargo (TOOLS.md): child_id + outcome; the child's
		// own stream carries the turns and usage.
		details: { child_id: CHILD, outcome: "completed" },
	});
	await runTurnTail(session, turn, "Delegated and summarized.");
	emitEvent(session, {
		type: "run_finished",
		output: "done",
		durable: true,
		started_at_ms: runStartedAt,
		completed_at_ms: ts(),
	});
	running = false;
	// v23: the child parks for followups; the pool's kill comes later,
	// and the spawner-side wire synthesizes the close at the pipe's EOF —
	// the stream's last frame, vouching the death.
	await sleep(1500);
	emitEvent(CHILD, { type: "session_closed", id: CHILD });
}

// The free-text ask: a zero-option select_any. ask_user the tool is
// deleted (v10-era ruling); extension tools are the reference consumers
// now (TOOLS.md §templates) — this models one, `release-ask`, matching
// the extension announced at startup.
async function askRun(session: string): Promise<void> {
	runStartedAt = ts();
	emitEvent(session, { type: "user_message", text: "what next?", entry_id: nextId("entry-") });
	const turn = nextId("turn-");
	emitEvent(session, { type: "turn_started", id: turn, started_at_ms: ts() });
	emitEvent(session, {
		type: "tool_call",
		turn_id: turn,
		name: "release-ask",
		call_id: "call-ask-1",
		internal_call_id: "int-ask-1",
		arguments: JSON.stringify({ question: "Name the release" }),
	});
	const request = nextId("ask-");
	emitEvent(session, {
		type: "interaction_request",
		id: request,
		ui_type: "native:select_any",
		payload: { title: "Name the release", body: "zero options — type the answer", options: [], free_text: true },
	});
	const answer = (await waitForResponse(session, request)) as { selected?: string[]; text?: string } | undefined;
	emitEvent(session, {
		type: "tool_result",
		turn_id: turn,
		entry_id: nextId("entry-"),
		name: "release-ask",
		internal_call_id: "int-ask-1",
		content: `user answered: ${answer?.text ?? "(no text)"}`,
		status: { status: "success" },
	});
	await runTurnTail(session, turn, `The user picked ${answer?.text ?? "nothing"}. `);
	emitEvent(session, {
		type: "run_finished",
		output: "done",
		durable: true,
		started_at_ms: runStartedAt,
		completed_at_ms: ts(),
	});
	running = false;
}

/** The v29 tree-select roundtrip: a nested card with an initially selected
 *  group range, answered through the ordinary interaction response lane. */
async function treeSelectRun(session: string): Promise<void> {
	runStartedAt = ts();
	emitEvent(session, { type: "user_message", text: "choose the review scope", entry_id: nextId("entry-") });
	const turn = nextId("turn-");
	emitEvent(session, { type: "turn_started", id: turn, started_at_ms: ts() });
	const request = nextId("ask-");
	emitEvent(session, {
		type: "interaction_request",
		id: request,
		ui_type: "native:tree_select",
		payload: MOCK_TREE_SELECT_PAYLOAD,
	});
	const answer = (await waitForResponse(session, request)) as { selected?: string[] } | undefined;
	const selected = answer?.selected?.join(", ") || "nothing";
	await runTurnTail(session, turn, `Selected ranges: ${selected}. `);
	emitEvent(session, {
		type: "run_finished",
		output: "done",
		durable: true,
		started_at_ms: runStartedAt,
		completed_at_ms: ts(),
	});
	running = false;
}

type MockTreeNode =
	| { kind: "leaf"; id: string; label: string; detail?: string }
	| { kind: "group"; id: string; label: string; detail?: string; children: MockTreeNode[] };

const AUTHORIZE_ASK_ROOTS: MockTreeNode[] = [
	{
		kind: "group",
		id: "git",
		label: ".git/",
		detail: "2 modification requests",
		children: [
			{ kind: "leaf", id: ".git/config", label: "config", detail: "repository settings require approval" },
			{ kind: "leaf", id: ".git/HEAD", label: "HEAD", detail: "branch state requires approval" },
		],
	},
	{
		kind: "group",
		id: "home-config",
		label: "~/.config/tabit/",
		detail: "1 modification request",
		children: [
			{ kind: "leaf", id: "~/.config/tabit/config.toml", label: "config.toml", detail: "home configuration requires approval" },
		],
	},
];

const AUTHORIZE_STATIC_ALLOW = "README.md";
const AUTHORIZE_STATIC_DENY = process.platform === "win32" ? "C:/Windows/system32/tabit-mock.conf" : "/etc/tabit-mock.conf";
const AUTHORIZE_ASK_PATHS = AUTHORIZE_ASK_ROOTS.flatMap(function leaves(node: MockTreeNode): string[] {
	return node.kind === "leaf" ? [node.id] : node.children.flatMap(leaves);
});

/** Expand the frontend's compressed leaf/group ranges exactly as the core's
 *  tree-select template does. Static policy paths are deliberately absent
 *  from this tree: they are decisions, not approval choices. */
function expandAuthorizeRanges(ranges: string[]): Set<string> {
	const selected = new Set<string>();
	const visit = (node: MockTreeNode): string[] =>
		node.kind === "leaf" ? [node.id] : node.children.flatMap(visit);
	const allRanges = new Map<string, string[]>();
	for (const root of AUTHORIZE_ASK_ROOTS) {
		const index = (node: MockTreeNode): void => {
			allRanges.set(node.id, visit(node));
			if (node.kind === "group") node.children.forEach(index);
		};
		index(root);
	}
	for (const range of ranges) {
		const leaves = allRanges.get(range);
		if (leaves === undefined) throw new Error(`authorize answer named an unknown range: ${range}`);
		for (const leaf of leaves) selected.add(leaf);
	}
	return selected;
}

function authorizeReport(answer: unknown): string {
	const ranges = (answer as { selected?: unknown } | undefined)?.selected;
	if (!Array.isArray(ranges) || !ranges.every(range => typeof range === "string")) {
		throw new Error("authorize answer must contain a selected string array");
	}
	const selected = expandAuthorizeRanges(ranges);
	const allowed = AUTHORIZE_ASK_PATHS.filter(path => selected.has(path));
	const denied = AUTHORIZE_ASK_PATHS.filter(path => !selected.has(path));
	return [
		"Authorization result for mock extension `release`:",
		"",
		"Allowed:",
		`- ${AUTHORIZE_STATIC_ALLOW} (static allow)`,
		...allowed.map(path => `- ${path} (selected)`),
		"",
		"Denied:",
		`- ${AUTHORIZE_STATIC_DENY} (static deny)`,
		...denied.map(path => `- ${path} (not selected)`),
		"",
	].join("\n");
}

/** A complete modification-authorization exhibit without the Rust service:
 *  README.md is statically allowed and an outside-workspace file statically
 *  denied. The actual ask categories — .git metadata and home configuration
 *  — arrive preselected as the two group ranges the real core sends. */
async function authorizeRun(session: string): Promise<void> {
	runStartedAt = ts();
	emitEvent(session, { type: "user_message", text: "request a modification batch", entry_id: nextId("entry-") });
	const turn = nextId("turn-");
	emitEvent(session, { type: "turn_started", id: turn, started_at_ms: ts() });
	const request = nextId("ask-");
	emitEvent(session, {
		type: "interaction_request",
		id: request,
		ui_type: "native:tree_select",
		payload: {
			title: "Approve modifications",
			detail:
				"Mock extension: release · static policy: 1 allowed path, 1 denied path\n" +
				`${AUTHORIZE_STATIC_ALLOW} allowed; ${AUTHORIZE_STATIC_DENY} denied (static paths are not listed)`,
			roots: AUTHORIZE_ASK_ROOTS,
			selected: ["git", "home-config"],
		},
	});
	const answer = await waitForResponse(session, request);
	await runTurnTail(session, turn, authorizeReport(answer));
	emitEvent(session, {
		type: "run_finished",
		output: "done",
		durable: true,
		started_at_ms: runStartedAt,
		completed_at_ms: ts(),
	});
	running = false;
}

const TREE_DISPLAY_ROOTS: MockTreeNode[] = [
	{
		kind: "group",
		id: "src",
		label: "src/",
		detail: "Python migration",
		children: [
			{
				kind: "group",
				id: "src/api",
				label: "api/",
				children: [
					{ kind: "leaf", id: "src/api/client.py", label: "client.py", detail: "write" },
					{ kind: "leaf", id: "src/api/models.py", label: "models.py", detail: "write" },
					{ kind: "leaf", id: "src/api/routes.py", label: "routes.py", detail: "write" },
				],
			},
			{
				kind: "group",
				id: "src/core",
				label: "core/",
				children: [
					{ kind: "leaf", id: "src/core/engine.py", label: "engine.py", detail: "write" },
					{ kind: "leaf", id: "src/core/state.py", label: "state.py", detail: "write" },
					{ kind: "leaf", id: "src/core/util.py", label: "util.py", detail: "write" },
				],
			},
			{ kind: "leaf", id: "src/legacy.py", label: "legacy.py", detail: "delete" },
		],
	},
	{
		kind: "group",
		id: "tests",
		label: "tests/",
		children: [
			{ kind: "leaf", id: "tests/test_api.py", label: "test_api.py", detail: "write" },
			{ kind: "leaf", id: "tests/test_old.py", label: "test_old.py", detail: "delete" },
		],
	},
	{
		kind: "group",
		id: "docs",
		label: "docs/",
		children: [{ kind: "leaf", id: "docs/python.md", label: "python.md", detail: "write · auto-allowed" }],
	},
	{ kind: "leaf", id: "build", label: "build/", detail: "mkdir" },
];

/** The read-only display-block approval shape: a native:select_one card
 *  carrying a foldable change tree plus Apply/Deny and an optional note. */
async function treeDisplayRun(session: string): Promise<void> {
	runStartedAt = ts();
	emitEvent(session, { type: "user_message", text: "run the Python migration over src", entry_id: nextId("entry-") });
	const turn = nextId("turn-");
	emitEvent(session, { type: "turn_started", id: turn, started_at_ms: ts() });
	const request = nextId("ask-");
	emitEvent(session, {
		type: "interaction_request",
		id: request,
		ui_type: "native:select_one",
		payload: {
			title: "Apply Python changes?",
			body: "The script staged 13 changes in the workspace: 10 writes, 2 deletes, 1 new directory.",
			options: [{ label: "Apply" }, { label: "Deny" }],
			free_text: true,
			display: { kind: "tree", roots: TREE_DISPLAY_ROOTS, collapsed: ["docs"] },
		},
	});
	const answer = (await waitForResponse(session, request)) as { selected?: string[]; text?: string } | undefined;
	const choice = answer?.selected?.[0] ?? "(no choice)";
	const note = answer?.text ? ` Note: ${answer.text}` : "";
	const decision = choice === "Apply" ? "Applied all staged changes." : "No changes applied.";
	await runTurnTail(session, turn, `Approval: ${choice} — ${decision}${note} `);
	emitEvent(session, {
		type: "run_finished",
		output: "done",
		durable: true,
		started_at_ms: runStartedAt,
		completed_at_ms: ts(),
	});
	running = false;
}

const pendingResponses = new Map<string, { stream: string; resolve: (payload: unknown) => void }>();
function waitForResponse(stream: string, id: string): Promise<unknown> {
	return new Promise(resolve => {
		pendingResponses.set(id, { stream, resolve });
	});
}

// Steering: a long run whose boundary admits the queued message. The
// first turn streams slowly enough to leave a comfortable window for
// queueing a steer and aborting mid-run (tests drive by screen state).
async function steerRun(session: string): Promise<void> {
	runStartedAt = ts();
	emitEvent(session, { type: "user_message", text: "long task", entry_id: nextId("entry-") });
	const turn = nextId("turn-");
	emitEvent(session, { type: "turn_started", id: turn, started_at_ms: ts() });
	for (let i = 0; i < 40; i++) {
		emitEvent(session, { type: "text_delta", turn_id: turn, text: `tick ${i} ` });
		await sleep(60);
	}
	emitEvent(session, { type: "completion_call", turn_id: turn, usage: usage(421, 137), cost: cost(421, 137) });
	emitEvent(session, { type: "turn_committed", id: turn, completed_at_ms: ts() });
	const queuedMsg = takeQueued();
	if (queuedMsg) {
		emitEvent(session, { type: "user_message", text: queuedMsg.text, entry_id: queuedMsg.id });
	}
	await runTurn(session, ["Part two acknowledges the steer. "]);
	emitEvent(session, {
		type: "run_finished",
		output: "done",
		durable: true,
		started_at_ms: runStartedAt,
		completed_at_ms: ts(),
	});
	running = false;
}

/** The skill scenario (v25): a manual invocation — `user_message`
 *  splits the authored tag text from the door's fold — then the
 *  model's own `skill` tool calls with the details cargo: one with a
 *  description, one a description-less reference read (the path
 *  fallback). */
async function skillRun(session: string): Promise<void> {
	runStartedAt = ts();
	emitEvent(session, {
		type: "user_message",
		text: '<skill name="commit"/>',
		expanded:
			'<skill name="commit"/>\n<skill name="commit">Draft a commit message from the diff.\n\n---\nBase directory: ~/.agents/skills/commit\n</skill>',
		entry_id: nextId("entry-"),
	});
	const turn = nextId("turn-");
	emitEvent(session, { type: "turn_started", id: turn, started_at_ms: ts() });
	emitEvent(session, {
		type: "tool_call",
		turn_id: turn,
		name: "skill",
		call_id: "call-skill-1",
		internal_call_id: "int-skill-1",
		arguments: JSON.stringify({ name: "review" }),
	});
	await sleep(60);
	emitEvent(session, {
		type: "tool_result",
		turn_id: turn,
		entry_id: nextId("entry-"),
		name: "skill",
		internal_call_id: "int-skill-1",
		content: "Review the diff carefully.\n\n---\nBase directory: .agents/skills/review",
		status: { status: "success" },
		details: { name: "review", description: "review a diff", rel_path: "SKILL.md", base_dir: ".agents/skills/review" },
	});
	// The reference read: no description on the entry — the card names
	// the path instead.
	emitEvent(session, {
		type: "tool_call",
		turn_id: turn,
		name: "skill",
		call_id: "call-skill-2",
		internal_call_id: "int-skill-2",
		arguments: JSON.stringify({ name: "notes", rel_path: "reference.md" }),
	});
	await sleep(60);
	emitEvent(session, {
		type: "tool_result",
		turn_id: turn,
		entry_id: nextId("entry-"),
		name: "skill",
		internal_call_id: "int-skill-2",
		content: "Reference material the model asked for.\n\n---\nBase directory: .agents/skills/notes",
		status: { status: "success" },
		details: { name: "notes", rel_path: "reference.md", base_dir: ".agents/skills/notes" },
	});
	emitEvent(session, { type: "text_delta", turn_id: turn, text: "Both skills read. " });
	emitEvent(session, { type: "completion_call", turn_id: turn, usage: usage(421, 137), cost: cost(421, 137) });
	emitEvent(session, { type: "turn_committed", id: turn, completed_at_ms: ts() });
	emitEvent(session, {
		type: "run_finished",
		output: "done",
		durable: true,
		started_at_ms: runStartedAt,
		completed_at_ms: ts(),
	});
	running = false;
}

async function continueRun(session: string): Promise<void> {
	// The go-ahead with nothing new (FRONTEND.md §5): a turn over the
	// existing conversation — no user_message precedes it.
	runStartedAt = ts();
	await runTurn(session, ["Continuing over the existing conversation. "]);
	emitEvent(session, {
		type: "run_finished",
		output: "done",
		durable: true,
		started_at_ms: runStartedAt,
		completed_at_ms: ts(),
	});
	running = false;
}

const queued: Array<{ id: string; text: string }> = [];
function takeQueued(): { id: string; text: string } | undefined {
	return queued.shift();
}

// The mock's config world (v22): every configured provider with its
// winning key source — "mock" is keyless (a local server), "locked" is
// configured but has no key (login's target). login/logout fold it.
interface MockProvider {
	id: string;
	name?: string;
	auth: ProviderAuth;
	/** The `keyless = true` declaration — logout falls back to it. */
	keyless?: boolean;
	models: AvailableModel[];
}
const world: MockProvider[] = [
	{ id: "locked", name: "Locked Provider", auth: "none", models: [{ id: "locked-model", reasoning: false, input: ["text"], thinking_levels: [] }] },
	{
		id: "mock",
		name: "Mock Provider",
		auth: "keyless",
		keyless: true,
		models: [
			{
				id: "mock-model",
				name: "Mock Model",
				context_window: 200000,
				max_tokens: 8192,
				cost: { input: 1, output: 4, cache_read: 0.1, cache_write: 0.4 },
				reasoning: true,
				input: ["text"],
				thinking_levels: ["low", "high"],
			},
		],
	},
];

/** The world announcement (v22): one act, both frames — the usable-model
 *  catalog, then every provider's key-source status. Emitted at boot and
 *  as the login/logout ack (last-wins re-announcement). */
const announceWorld = () => {
	emitNow({
		type: "models_available",
		providers: world.filter(p => p.auth !== "none").map(({ id, name, models }) => ({ id, name, models })),
	});
	emitNow({
		type: "providers_available",
		providers: world.map(({ id, name, auth }) => ({ id, name, auth })),
		// v26: the mock's channel is the quiet one — cached, no check.
		catalog: { state: "cached" },
	});
};

// ---------------------------------------------------------------------------
// Boot (v19): the report is the first line, unprompted; the boot session's
// announcements follow — its stamped session_opened, its stamped skills
// catalog (v20, only-when-found), the backend-level catalogs, the resolved
// model record. Commands may flow from the frontend's first line on.
// ---------------------------------------------------------------------------

emitNow({ type: "report", protocol_version: PROTOCOL_VERSION });
emitEvent(BOOT, {
	type: "session_opened",
	id: BOOT,
	path: "",
	cwd: process.cwd(),
	resumed: false,
});
emitEvent(BOOT, {
	type: "skills_available",
	skills: [
		{ name: "commit", description: "draft a commit message", location: "~/.agents/skills", level: "user" },
		{ name: "review", description: "review a diff", location: ".agents/skills", level: "workspace" },
	],
});
emitNow({
	type: "sessions_available",
	sessions: [{ id: BOOT, created_at: new Date().toISOString(), entry_count: 0, path: "", cwd: process.cwd() }],
});
emitNow({
	type: "extensions_available",
	extensions: [
		{
			name: "release",
			version: "0.1.0",
			description: "release helpers",
			dir: "~/.tabit/extensions/release",
			status: "alive",
			tools: [
				{ name: "edit", description: "the extension's own edit" },
				{ name: "release-ask", description: "ask the user for the release name" },
			],
			hooks: [],
		},
		{
			name: "broken",
			version: "0.2.0",
			dir: "~/.tabit/extensions/broken",
			status: "dead",
			reason: "handshake refused: unknown hook point",
			tools: [],
			hooks: [],
		},
	],
	conflicts: [{ kind: "replaces_core", extension: "release", tool: "edit" }],
});
announceWorld();
emitEvent(BOOT, {
	type: "model_selected",
	provider: "mock",
	model: "mock-model",
	thinking_level: null,
	// v11 facts: the resolved record (context meter denominator,
	// display name, per-million rates).
	context_window: 200000,
	name: "Mock Model",
	cost: { input: 1, output: 4, cache_read: 0.1, cache_write: 0.4 },
});

if (scenario === "replay") {
	// The resumed-boot replay pass (v19: default-on for a resumed boot —
	// no request flag exists anymore). A realistic pass (the shape
	// replay.rs emits): committed brackets with full-text deltas, tool
	// pairs — and NO run terminals, the detail the running-state gate
	// exists for.
	emitEvent(BOOT, { type: "replay_begin", total: 2 });
	emitEvent(BOOT, { type: "user_message", text: "resume me", entry_id: nextId("entry-") });
	const turn = nextId("turn-");
	emitEvent(BOOT, { type: "turn_started", id: turn, started_at_ms: ts() });
	emitEvent(BOOT, { type: "reasoning_delta", turn_id: turn, id: "r1", reasoning: "thinking it over " });
	emitEvent(BOOT, { type: "text_delta", turn_id: turn, text: "Resumed history, turn one. " });
	emitEvent(BOOT, {
		type: "tool_call",
		turn_id: turn,
		name: "read",
		call_id: "call-read-1",
		internal_call_id: "int-read-1",
		arguments: JSON.stringify({ path: "AGENTS.md" }),
	});
	emitEvent(BOOT, { type: "completion_call", turn_id: turn, usage: usage(100, 30), cost: cost(100, 30) });
	emitEvent(BOOT, { type: "turn_committed", id: turn, completed_at_ms: ts() });
	emitEvent(BOOT, {
		type: "tool_result",
		turn_id: turn,
		entry_id: nextId("entry-"),
		name: "read",
		internal_call_id: "int-read-1",
		content: "the file's contents",
		status: { status: "success" },
	});
	emitEvent(BOOT, { type: "replay_end" });
}

if (scenario === "gallery") {
	// The gallery: a scripted LIVE act, not a replay pass — replay carries
	// no run terminals, and the terminal outcomes are half the exhibit.
	// Every common block painted once, for visual review without a live
	// provider or real errors. Notices come LAST: transients age on
	// committed turns, so emitting them after the act's turns keeps all
	// three live (the dock shows the pinned error with a +2 overflow).
	hasHistory = true;

	// 1. A healthy run: thinking, markdown, a successful and a failed tool.
	emitEvent(BOOT, { type: "user_message", text: "gallery: a healthy run — thinking, markdown, two tool outcomes", entry_id: nextId("entry-") });
	const healthy = nextId("turn-");
	emitEvent(BOOT, { type: "turn_started", id: healthy, started_at_ms: ts() });
	emitEvent(BOOT, { type: "reasoning_delta", turn_id: healthy, id: "r1", reasoning: "The gallery paints every common block once so the look can be reviewed without real errors. " });
	emitEvent(BOOT, { type: "text_delta", turn_id: healthy, text: "# Gallery\n\nA **committed** turn with two tool outcomes:\n\n" });
	emitEvent(BOOT, { type: "tool_call", turn_id: healthy, name: "read", call_id: "call-read-g", internal_call_id: "int-read-g", arguments: JSON.stringify({ path: "AGENTS.md" }) });
	emitEvent(BOOT, {
		type: "tool_result",
		turn_id: healthy,
		entry_id: nextId("entry-"),
		name: "read",
		internal_call_id: "int-read-g",
		content: "the file's contents",
		status: { status: "success" },
	});
	emitEvent(BOOT, { type: "text_delta", turn_id: healthy, text: "- `read` succeeded\n- `bash` failed (exit 1)\n" });
	emitEvent(BOOT, { type: "tool_call", turn_id: healthy, name: "bash", call_id: "call-bash-g", internal_call_id: "int-bash-g", arguments: JSON.stringify({ command: "cargo test --workspace" }) });
	emitEvent(BOOT, {
		type: "tool_result",
		turn_id: healthy,
		entry_id: nextId("entry-"),
		name: "bash",
		internal_call_id: "int-bash-g",
		content: "test result: FAILED. 41 passed; 1 failed\n\n---- gallery stdout ----\nassertion failed: expected a red slab",
		status: { status: "failed", exit_code: 1 },
	});
	emitEvent(BOOT, { type: "completion_call", turn_id: healthy, usage: usage(45000, 800), cost: cost(45000, 800) });
	emitEvent(BOOT, { type: "turn_committed", id: healthy, completed_at_ms: ts() });
	emitEvent(BOOT, { type: "run_finished", output: "done", durable: true, started_at_ms: ts(), completed_at_ms: ts() });

	// 2. A successful compaction.
	emitEvent(BOOT, { type: "compaction_begin" });
	emitEvent(BOOT, { type: "compaction_step", id: nextId("step-"), usage: usage(1800, 240), cost: cost(1800, 240) });
	emitEvent(BOOT, { type: "compaction_end", tokens_after: 12000 });

	// 3. A turn that hits the provider output limit (the run continues).
	emitEvent(BOOT, { type: "user_message", text: "gallery: a truncated turn", entry_id: nextId("entry-") });
	const truncated = nextId("turn-");
	emitEvent(BOOT, { type: "turn_started", id: truncated, started_at_ms: ts() });
	emitEvent(BOOT, { type: "text_delta", turn_id: truncated, text: "This answer ran into the provider's output limit. " });
	emitEvent(BOOT, { type: "turn_truncated", turn_id: truncated });
	emitEvent(BOOT, { type: "completion_call", turn_id: truncated, usage: usage(500, 4096), cost: cost(500, 4096) });
	emitEvent(BOOT, { type: "turn_committed", id: truncated, completed_at_ms: ts() });
	emitEvent(BOOT, { type: "run_finished", output: "truncated", durable: true, started_at_ms: ts(), completed_at_ms: ts() });

	// 4. A run that fails mid-turn (the turn never commits).
	emitEvent(BOOT, { type: "user_message", text: "gallery: a failing run", entry_id: nextId("entry-") });
	const failing = nextId("turn-");
	emitEvent(BOOT, { type: "turn_started", id: failing, started_at_ms: ts() });
	emitEvent(BOOT, { type: "text_delta", turn_id: failing, text: "A partial answer before the failure. " });
	emitEvent(BOOT, { type: "run_failed", kind: "model", message: "provider returned 401: invalid api key", started_at_ms: ts(), completed_at_ms: ts() });

	// 5. An abort with a queued steering message discarded ahead of it.
	emitEvent(BOOT, { type: "user_message", text: "gallery: an aborted run with a discarded steering message", entry_id: nextId("entry-") });
	const aborted = nextId("turn-");
	emitEvent(BOOT, { type: "turn_started", id: aborted, started_at_ms: ts() });
	emitEvent(BOOT, { type: "text_delta", turn_id: aborted, text: "Working on it… " });
	const discarded = nextId("entry-");
	emitEvent(BOOT, { type: "message_queued", id: discarded, text: "also update the docs" });
	emitEvent(BOOT, { type: "messages_discarded", messages: [{ id: discarded, text: "also update the docs" }] });
	emitEvent(BOOT, { type: "run_aborted", output: "Working on it… ", started_at_ms: ts(), completed_at_ms: ts() });

	// 6. A failed compaction.
	emitEvent(BOOT, { type: "compaction_begin" });
	emitEvent(BOOT, { type: "compaction_failed", message: "summarizer returned an empty summary" });

	// 7. The dock: one transient warn, one transient info, one pinned error.
	emitNow({ type: "notice", id: "persist.degraded", level: "warn", text: "log writes degraded — 2 record(s) pending flush" });
	emitNow({ type: "notice", id: "startup", level: "info", text: "extension notes loaded from ~/.tabit/extensions/notes" });
	emitNow({ type: "notice", id: "auth.failed", level: "error", text: "login failed: auth.toml is not writable" });
}

// ---------------------------------------------------------------------------
// Command intake
// ---------------------------------------------------------------------------

const crashArmed = scenario === "crash";
let crashed = false;

const stdin = readline.createInterface({ input: process.stdin });
stdin.on("line", line => {
	const trimmed = line.trim();
	if (trimmed === "") return;
	let frame: Record<string, unknown>;
	try {
		frame = JSON.parse(trimmed);
	} catch {
		emitNow({ type: "protocol_error", message: `unparseable line: ${trimmed.slice(0, 80)}` });
		return;
	}
	switch (frame.type) {
		case "message": {
			// v28: the target mailbox classifies once. The mock has one
			// child stream; human/reminder input to it is weak at idle.
			const weak = frame.session === CHILD && frame.origin !== "agent";
			if (!running && weak) {
				emitEvent(String(frame.session), {
					type: "messages_discarded",
					messages: [{ id: nextId("entry-"), text: String(frame.text) }],
				});
				return;
			}
			hasHistory = true;
			if (running) {
				const id = nextId("entry-");
				queued.push({ id, text: String(frame.text) });
				emitEvent(String(frame.session), { type: "message_queued", id, text: String(frame.text) });
			} else {
				running = true;
				if (crashArmed && !crashed) {
					// The crash path: internal error, exit 101, stderr report.
					crashed = true;
					process.stderr.write(
						"thread 'main' panicked at crates/tabit-session/src/outer_loop.rs:412:9:\n" +
							"internal invariant violated: mock crash on demand\n" +
							"note: run with `RUST_BACKTRACE=1` for a backtrace\n",
					);
					process.exit(101);
				}
				const starter =
					{
						basic: basicRun,
						tools: toolsRun,
						skill: skillRun,
						subagent: subagentRun,
						steer: steerRun,
						ask: askRun,
						tree_select: treeSelectRun,
						tree_display: treeDisplayRun,
						authorize: authorizeRun,
						crash: basicRun,
					}[scenario] ?? basicRun;
				starter(String(frame.session)).catch(err => {
					process.stderr.write(`mock scenario failed: ${err}\n`);
					process.exit(101);
				});
			}
			return;
		}
		case "continue": {
			if (running || !hasHistory) return;
			running = true;
			continueRun(String(frame.session)).catch(err => {
				process.stderr.write(`mock continue failed: ${err}\n`);
				process.exit(101);
			});
			return;
		}
		case "abort": {
			const discarded = queued.splice(0);
			if (discarded.length > 0) {
				emitEvent(String(frame.session), {
					type: "messages_discarded",
					messages: discarded.map(m => ({ id: m.id, text: m.text })),
				});
			}
			if (running) {
				running = false;
				emitEvent(String(frame.session), {
					type: "run_aborted",
					output: "",
					started_at_ms: runStartedAt,
					completed_at_ms: ts(),
				});
			}
			return;
		}
		case "interaction_response": {
			const pending = pendingResponses.get(String(frame.id));
			if (pending) {
				pendingResponses.delete(String(frame.id));
				pending.resolve(frame.payload);
				// v17: the settle close follows the answer — fire-and-forget,
				// stamped like the request it closes.
				emitEvent(pending.stream, { type: "interaction_settled", id: String(frame.id) });
			}
			return;
		}
		case "model": {
			// v21 picker path: existence-only validation against the usable
			// catalog; a known ref announces model_selected at once.
			const provider = String(frame.provider);
			const modelId = String(frame.model);
			const row = world.find(p => p.id === provider && p.auth !== "none")?.models.find(m => m.id === modelId);
			if (row === undefined) {
				emitEvent(String(frame.session), { type: "notice", id: "model.command", level: "warn", text: `unknown model: ${provider}/${modelId}` });
				return;
			}
			emitEvent(String(frame.session), {
				type: "model_selected",
				provider,
				model: modelId,
				// The register write lands at receive: the dial echoes back.
				thinking_level: frame.thinking_level === undefined ? null : frame.thinking_level,
				context_window: row.context_window,
				name: row.name,
				cost: row.cost,
			});
			return;
		}
		case "login": {
			// v21/v22: validate against config, then fold + re-announce (the
			// ack — one act, both frames).
			const provider = String(frame.provider);
			const key = String(frame.api_key ?? "");
			const entry = world.find(p => p.id === provider);
			if (entry === undefined) {
				emitNow({ type: "notice", id: "auth.failed", level: "error", text: `unknown provider: ${provider}` });
				return;
			}
			if (key.trim() === "") {
				emitNow({ type: "notice", id: "auth.failed", level: "error", text: "empty key — nothing stored" });
				return;
			}
			// Already-usable providers succeed unchanged in the catalog
			// (auth.toml wins over the env/keyless source — the explicit act).
			entry.auth = "stored";
			emitNow({ type: "notice_cleared", id: "auth.failed" });
			announceWorld();
			return;
		}
		case "logout": {
			// v21/v22: total and idempotent — unknown provider or no stored
			// key is a no-op, still acked by the re-announcement. The
			// provider falls back to its keyless declaration when it has one.
			const provider = String(frame.provider);
			const entry = world.find(p => p.id === provider);
			if (entry !== undefined && entry.auth === "stored") {
				entry.auth = entry.keyless === true ? "keyless" : "none";
			}
			emitNow({ type: "notice_cleared", id: "auth.failed" });
			announceWorld();
			return;
		}
		case "mock_emit": {
			// The /mock gallery command: re-emit a canned event on the named
			// stream. Light validation only — a paintbrush, not a validator.
			const event = frame.event;
			if (typeof event !== "object" || event === null || typeof (event as Record<string, unknown>).type !== "string") {
				emitNow({ type: "protocol_error", message: "mock_emit needs event.type (string)" });
				return;
			}
			emitEvent(String(frame.session), event as Record<string, unknown>);
			return;
		}
		default:
			// Unknown commands are ignored by the mock (total semantics).
			return;
	}
});

stdin.on("close", () => {
	// The contractual death: stdin close kills the backend.
	process.exit(0);
});
