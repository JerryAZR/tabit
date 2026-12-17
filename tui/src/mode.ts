/**
 * The interactive mode: a typed handler table over the backend's frames —
 * one handler per wire event, and the same table serves live traffic and
 * the replay pass (a pass arrives as the same vocabulary with live ids,
 * FRONTEND.md §7 — one transcript-rebuild path, no mode-side branching).
 *
 * M2: **one fold per stream**. Every session host (the root session and
 * each subagent child — children announce themselves with a
 * `session_opened` carrying `parent`/`parent_call`) gets a `StreamState`:
 * its transcript fold, its session facts, its run state, its pending
 * queue, its skills, its tree, its activity atom. Every stream folds
 * continuously, focus-independent (the backend runs every stream
 * independently, so the consumer must too). **Focus is a stream id** —
 * the view renders the focused stream's transcript; the editor's submit,
 * the session-scoped slash commands, and Esc's abort all route to it.
 *
 * Interaction cards are view-independent (owner ruling): the card slot
 * sits in the dock, not in any transcript; a card from any stream
 * surfaces immediately, labeled with its stream when non-root, and
 * answers route by the card's own stream.
 *
 * Transcript structure rule: **blocks are created on demand by their first
 * content** — `turn_started` allocates nothing, so a turn's text, thinking,
 * and tool rows stack in true wire-arrival order. Deltas forward to the
 * view IMMEDIATELY, like every other event — there is no mode-side
 * coalescer: the engine already throttles frames (16 ms) and Markdown
 * caches per (text, width), so a second buffer only deferred block
 * CREATION past later arrivals — the 2026-10 transcript-reorder bug.
 *
 * The report model (v19): the backend speaks first (`report`), there is no
 * handshake ack, and the routing key arrives ON the boot's stamped
 * `session_opened`. A frame naming an unannounced stream violates the
 * contract (a child's session_opened is always its first line) — logged
 * and dropped, never adopted.
 *
 * v23's `session_closed` is advisory (owner ruling): the handler marks the
 * stream closed — a note for "safe to drop, don't send requests", never
 * "drop now". User-intent sends naming a closed stream get a synthesized
 * error note and never reach the pipe; abort is deliberately unguarded
 * (an abort for a closed session is our own bug, and the backend's error
 * is how we hear about it). Views stay while the stream is focused or
 * listed; the sweep reclaims closed streams nobody can reach.
 */

import { log } from "./log.ts";
import { mockEventById } from "./mock-events.ts";
import { SessionTree } from "./session-tree.ts";
import { PROTOCOL_VERSION } from "./protocol.ts";
import type { DockedNotice } from "./components/notice-bar.ts";
import type { AvailableExtension, AvailableProvider, CatalogChannelStatus, ModelCost, ParsedServerFrame, ProviderStatus, ServerControlFrame, SessionEvent, Usage } from "./protocol.ts";

export interface PendingMessage {
	id: string;
	text: string;
}

export type TreeNode =
	| { kind: "leaf"; id: string; label: string; detail?: string }
	| { kind: "group"; id: string; label: string; detail?: string; children: TreeNode[] };

/** A read-only presentation block attached to a select card. Its data never
 *  enters the answer; folding and navigation are frontend-local. `collapsed`
 *  names group ids that start folded. */
export type DisplayBlock = { kind: "tree"; roots: TreeNode[]; collapsed?: string[] };

interface InteractionCardBase {
	id: string;
	title: string;
}

/** Native interaction templates stay a discriminated union: trees are not
 *  flat options, and a free-text note is not an empty choice list. */
export type InteractionCard =
	| (InteractionCardBase & {
		kind: "choice";
		uiType: "native:select_one" | "native:select_any";
		body: string;
		/** Option labels in wire order; the answer indexes into these. */
		options: string[];
		freeText: boolean;
		/** Optional read-only display shown with the question. */
		display?: DisplayBlock;
	  })
	| (InteractionCardBase & {
		kind: "note";
		uiType: "native:select_one" | "native:select_any";
		body: string;
		display?: DisplayBlock;
	  })
	| (InteractionCardBase & {
		kind: "tree-select";
		uiType: "native:tree_select";
		detail?: string;
		roots: TreeNode[];
		selected: string[];
	  });

export interface FooterFacts {
	/** The focused stream's label (a child's task title) — undefined on
	 *  the root, where the footer shows no stream marker. */
	streamLabel?: string | undefined;
	session: string | undefined;
	/** The session log file's path (from `session_opened`) — the future
	 *  session UI's open target; undefined for ephemeral sessions. */
	path: string | undefined;
	/** The session's working directory (v16) — the completion root. A
	 *  child's spawn cwd differs from the frontend's, so this comes from
	 *  the wire, never from process.cwd(). */
	cwd: string | undefined;
	model: string | undefined;
	/** Config's display name for the model (v11) — absent means unstated. */
	modelName: string | undefined;
	/** The active thinking level's name — absent when unstated, null when
	 *  the provider/model default is selected; the badge shows named
	 *  levels only. */
	thinkingLevel: string | null | undefined;
	/** Context meter denominator in tokens (v11) — absent means unstated. */
	contextWindow: number | undefined;
	resumed: boolean;
	/** Sums over `completion_call`s (v12: per-turn is the home, sums are
	 *  ours) — rebuilt by replay passes, so they survive resume. The
	 *  cache-write sum rides along as data (usage is usage) but no badge
	 *  renders it — the usage display ignores cache writes (owner ruling). */
	inputTokens: number;
	outputTokens: number;
	cachedInputTokens: number;
	cacheCreationTokens: number;
	/** The latest request's cache hit rate (cacheRead over all prompt
	 *  legs, percent) — a latest-wins fact, not a sum. */
	cacheHitRate: number | undefined;
	/** Recorded dollars (v13), summed over costed turns — absent until the
	 *  first costed turn, never fabricated as zero. */
	cost: number | undefined;
	/** Current context length in tokens — the last completion_call's total,
	 *  or `compaction_end`'s `tokens_after` (v15), whichever arrived last.
	 *  Absent before the first report. The context badge divides by
	 *  `contextWindow`. */
	contextUsed: number | undefined;
	/** The active model's rate card (v11, USD per million tokens) — what
	 *  future turns will cost, not what they did. */
	rates: ModelCost | undefined;
	/** The FOCUSED stream's run state (a child's run does not light the
	 *  status line while the root is focused — the list carries it). */
	running: boolean;
	/** The catalog channel's resolved boot state (v26) — backend-level,
	 *  folded last-wins into every push; the badge speaks for `offline`
	 *  only (a quiet channel says nothing). */
	catalog: CatalogChannelStatus | undefined;
	/** The focused stream is closed (v23) — viewing only; sends are
	 *  intercepted with a synthesized error note. */
	closed: boolean;
}

export interface SkillInfo {
	name: string;
	description: string;
}

/** One resolved app keybinding, for `/help` display. */
export interface KeybindingFact {
	action: string;
	keys: string[];
	description: string;
}

/** One row of the subagent list's projection — the widget's input
 *  (M2-DESIGN.md: the seam; the widget owns visibility policy). */
export interface SubagentEntry {
	stream: string;
	parent: string | undefined;
	/** The parent tool call's `task` argument (first line) — the user's
	 *  language; "subagent" until it resolves. */
	title: string;
	/** The activity atom: waiting > tool name / "N tools" > thinking >
	 *  running > idle > failed/aborted. */
	state: string;
	running: boolean;
	/** Wall-clock of the run terminal (undefined while a run is open or
	 *  none ever ran) — the widget's idle-hide clock. */
	idleSince: number | undefined;
}

/**
 * The rendering seam: implemented by the alt-screen root with live engine
 * components, and by tests as a recorder. Transcript-bound methods take
 * the stream they fold into (the view keeps one pane per stream, created
 * on demand); dock-level methods (status, footer, pending, skills,
 * cards, the subagent list) are stream-less — they always show the
 * FOCUSED stream's state, re-emitted on every focus change.
 */
export interface ModeView {
	/** Focus changed: render this stream's transcript (the view discards
	 *  the editor draft so text cannot cross streams, M2-DESIGN.md). */
	showStream(stream: string): void;
	beginReplay(stream: string): void;
	endReplay(stream: string): void;
	/** The FOCUSED stream's skill catalog — the editor's `/` completion. */
	setSkills(skills: SkillInfo[]): void;
	addUser(stream: string, entryId: string, text: string): void;
	/** `stream` undefined = a backend-level note with no home stream —
	 *  lands in the root transcript. */
	addNote(stream: string | undefined, text: string, kind: "info" | "warn" | "error"): void;
	/** The compaction row: `before` is the context length captured at
	 *  `compaction_begin` (undefined when nothing has metered yet),
	 *  `after` the end event's authoritative `tokens_after`. */
	addCompaction(stream: string, before: number | undefined, after: number): void;
	/** Lazy: creates the turn's assistant block on the first increment. */
	appendAssistantText(stream: string, turnId: string, text: string): void;
	/** Lazy: creates the thinking block on the first increment; the view
	 *  accumulates per `reasoningId` (same id = same block, FRONTEND.md §5). */
	appendReasoning(stream: string, turnId: string, reasoningId: string, text: string): void;
	addTool(stream: string, turnId: string, internalCallId: string, name: string, args: string | null): void;
	setToolResult(stream: string, internalCallId: string, content: string, ok: boolean, details?: unknown): void;
	/** Drop every provisional block the turn created (`turn_retried`). */
	removeTurn(stream: string, turnId: string): void;
	/** The FOCUSED stream's pending queue. */
	setPending(pending: PendingMessage[]): void;
	setStatus(text: string): void;
	/** The dock's live notice (v27): the highest-severity one, with the
	 *  overflow count; undefined when nothing is live. */
	setNotice(notice: DockedNotice | undefined, overflow: number): void;
	setFooter(facts: FooterFacts): void;
	/** A card from any stream surfaces immediately (view-independent,
	 *  owner ruling); `streamLabel` names a non-root card's stream. */
	showCard(card: InteractionCard, streamLabel: string | undefined): void;
	closeCard(id: string, note: string | undefined): void;
	/** The subagent list's projection — re-emitted on any fold that could
	 *  change it (registration, run state, tools, cards). */
	setSubagents(entries: SubagentEntry[]): void;
	/** Whether the subagent list currently shows this stream's row — the
	 *  widget owns visibility policy; the mode queries it for the closed
	 *  stream sweep (v23). */
	isStreamListed(stream: string): boolean;
	/** A closed, unfocused, unlisted stream's state was dropped — dispose
	 *  its transcript pane (the sweep's memory ruling, v23). */
	dropStream(stream: string): void;
	/** The program-status report (OSC 7501, pi-tui 1.1.0) — dedup'd by
	 *  the mode; the view adds `app` and crosses to the terminal. */
	setProgramStatus(status: ProgramStatusReport): void;
	/** The boot hero's facts (a FRESH root session's landing page —
	 *  emitted as its facts fold; the view owns identity/version). */
	setHero(facts: HeroFacts): void;
}

/** The hero's sections — wire facts only; every section optional, an
 *  absent one renders no line. */
export interface HeroFacts {
	sessionId: string;
	cwd: string | undefined;
	sessionsOnDisk: number | undefined;
	model: { name: string; provider: string; contextWindow: number | undefined; thinkingLevel: string | null | undefined } | undefined;
	skills: string[] | undefined;
	models: { models: number; providers: number } | undefined;
	extensions: { names: string[]; dead: number } | undefined;
}

/** pi-tui's ProgramStatus, mirrored (the mode stays pi-tui-free) minus
 *  the wire-only states (`clear`) and the blocked `kind` (the wire's
 *  interaction cards don't distinguish permission from question). */
export interface ProgramStatusReport {
	state: "idle" | "working" | "blocked" | "done" | "error";
	message?: string;
}

/** What the mode needs of the backend — `Backend` satisfies it structurally. */
export interface BackendLink {
	message(session: string, text: string): void;
	abort(session: string): void;
	/** The go-ahead over the existing conversation (FRONTEND.md §5): a
	 *  run with no new message — the retry door after a terminal. */
	continue(session: string): void;
	/** Manual compaction; `directives` is the user's free-text guidance
	 *  for this invocation (v16 — appended to the instruction, never
	 *  persisted). */
	compact(session: string, directives?: string): void;
	/** Rewind the active chain to an entry (any entry the wire ever named —
	 *  an off-chain target is a branch switch). The backend composes abort;
	 *  the outcome is `checked_out` + a full replay pass. */
	checkout(session: string, entryId: string): void;
	/** Switch the session's model (the `/model` picker's select).
	 *  `model_selected` lands the resolved facts. */
	setModel(session: string, provider: string, model: string, thinkingLevel?: string | null): void;
	interactionResponse(session: string, id: string, payload: unknown): void;
	/** Store a provider key (v21) — the re-announced catalog is the ack. */
	login(provider: string, apiKey: string): void;
	/** Remove a provider's key (v21) — total, idempotent, still acked. */
	logout(provider: string): void;
	/** Dev-only (`--mock`): the mock backend re-emits this canned event on
	 *  the session's stream (the `/mock` gallery command). The real
	 *  backend never receives it. */
	mockEmit(session: string, event: Record<string, unknown>): void;
}

/** Backend-level announcements arrive unstamped (they name no session) —
 *  the four events that fold globally instead of into a stream. */
const GLOBAL_TYPES: ReadonlySet<SessionEvent["type"]> = new Set([
	"sessions_available",
	"models_available",
	"providers_available",
	"extensions_available",
]);

type StampedEvent = Exclude<SessionEvent, { type: "sessions_available" | "models_available" | "providers_available" | "extensions_available" }>;
type StampedEventType = StampedEvent["type"];
type Handler<K extends StampedEventType> = (stream: StreamState, event: Extract<SessionEvent, { type: K }>) => void;

/**
 * One stream's fold state, held per session host. Created by the stream's
 * `session_opened` (the announce is always the first stamped line); a
 * child lives until its v23 `session_closed` marks it — and past it,
 * while focused or listed (the close is advisory, owner ruling) — with
 * the sweep dropping closed streams nobody can reach.
 */
class StreamState {
	readonly id: string;
	readonly parent: string | undefined;
	readonly parentCall: string | undefined;
	/** The child's title — the parent tool call's `task` argument, first
	 *  line, resolved at announce time. Undefined on the root. */
	title: string | undefined;
	provider: string | undefined;
	model: string | undefined;
	modelName: string | undefined;
	thinkingLevel: string | null | undefined;
	contextWindow: number | undefined;
	path: string | undefined;
	cwd: string | undefined;
	resumed = false;
	rates: ModelCost | undefined;
	inputTokens = 0;
	outputTokens = 0;
	cachedInputTokens = 0;
	cacheCreationTokens = 0;
	cacheHitRate: number | undefined;
	cost: number | undefined;
	contextUsed: number | undefined;
	running = false;
	compacting = false;
	/** The context length at `compaction_begin` — the compaction row's
	 *  "before". Captured at begin, not end: the summarizer's own steps
	 *  meter usage too, so an end-time sample reports the wrong baseline. */
	compactionFrom: number | undefined;
	/** v23: the spawner vouched for this stream's death — the last frame
	 *  arrived. Advisory: viewing stays, sends are intercepted. */
	closed = false;
	/** The last run terminal (undefined while a run is open or none ever
	 *  ran) + its wall-clock — the list's state word and idle-hide clock.
	 *  "closed" is the v23 death mark (a close is not a run terminal). */
	terminal: "completed" | "failed" | "aborted" | "closed" | undefined;
	terminalAt = 0;
	/** Whether a replay pass is open on this stream (per-stream — a
	 *  replaying stream never suppresses another's live display). */
	replaying = false;
	pending: PendingMessage[] = [];
	skills: SkillInfo[] = [];
	readonly tree = new SessionTree();
	/** Tool calls awaiting their result (id → name, insertion order) —
	 *  the activity atom's tool leg. */
	readonly openCalls = new Map<string, string>();
	/** Every tool call's raw args by internal id — a child's title reads
	 *  its `parent_call`'s `task` from the parent's map. */
	readonly callArgs = new Map<string, string | null>();
	/** The open turn's latest delta kind — reasoning means "thinking". */
	lastDelta: "text" | "reasoning" | undefined;

	constructor(id: string, parent: string | undefined, parentCall: string | undefined) {
		this.id = id;
		this.parent = parent;
		this.parentCall = parentCall;
	}

	/** The activity atom (M2-DESIGN.md's priority: waiting > tools >
	 *  thinking > running > terminal/idle). */
	activity(waiting: boolean): string {
		if (waiting) return "waiting";
		if (this.openCalls.size > 0) {
			const names = [...this.openCalls.values()];
			return names.length === 1 ? names[0]! : `${names.length} tools`;
		}
		if (this.running) return this.lastDelta === "reasoning" ? "thinking" : "running";
		return this.terminal ?? "idle";
	}
}

/** The strip's text while a catalog check is in flight (v26) — one
 *  home for `#statusText` (a focused stream exists) and `#emitStrip`
 *  (the pre-focus boot). */
const CATALOG_CHECKING = "checking the model catalog…";

/** Transient notices age out after this many completed turns (turn
 *  count, never wall time — the user's hours away cost a notice
 *  nothing). Errors are exempt: they pin until `notice_cleared`. */
const TRANSIENT_TURNS = 2;

export class InteractiveMode {
	readonly #backend: BackendLink;
	readonly #view: ModeView;
	/** The boot stream's id (a new_session replaces it — the old streams
	 *  stay in the map, kept per the memory ruling, and age out of the
	 *  list on their own). */
	#root: string | undefined;
	#focused: string | undefined;
	readonly #streams = new Map<string, StreamState>();
	/** The usable-model catalog (v21) — backend-level, folded last-wins
	 *  on every `models_available` (the boot announcement and each world
	 *  refresh). The picker's source when it lands. */
	#catalog: AvailableProvider[] = [];
	/** Every configured provider with its winning key source (v22) —
	 *  unconditional, folded last-wins with each world refresh. Login
	 *  targets re-derive from it (`auth: "none"`); `env` is display-only. */
	#providerStatuses: ProviderStatus[] = [];
	/** The catalog channel's resolved state (v26) — folded last-wins; the
	 *  footer badge speaks for `offline`, the notice derivation for
	 *  `pending`. */
	#catalogStatus: CatalogChannelStatus | undefined;
	/** A catalog network check is in flight (the v26 control frame) —
	 *  backend-level, cleared when `providers_available` lands the
	 *  resolved state. The strip's one boot-phase producer. */
	#catalogChecking = false;
	/** The live notices (v27), keyed by condition id at their emitter
	 *  (stream-stamped = per-session, unstamped = backend-level). An
	 *  error pins until `notice_cleared`; info/warn age out after
	 *  `TRANSIENT_TURNS` completed turns (turn count, never wall time —
	 *  a notice survives the user being away). */
	readonly #notices = new Map<string, { level: "info" | "warn" | "error"; text: string; pinned: boolean; bornTurn: number }>();
	#turnCount = 0;
	#keybindings: KeybindingFact[] = [];
	/** Open cards by id, each carrying the stream its answer routes to —
	 *  cards are view-independent (owner ruling), never per-transcript. */
	readonly #cards = new Map<string, { card: InteractionCard; stream: string }>();
	/** Set for fatal backend reports (version mismatch, startup failure);
	 *  the entry turns it into the exit path. */
	onFatal: ((reason: string) => void) | undefined;
	/** Set by the entry: the graceful shutdown path (`/exit`, `/quit`). */
	onQuit: (() => void) | undefined;
	/** Set by the root: opens the model picker (`/model`). */
	onModel: (() => void) | undefined;
	/** Set by the root: opens the thinking-level picker (`/thinking`). */
	onThinking: (() => void) | undefined;
	/** Set by the root: opens the login card (`/login`). */
	onLogin: (() => void) | undefined;
	/** Set by the root: opens the logout card (`/logout`). */
	onLogout: (() => void) | undefined;
	/** Set by the root: opens the `/mock` event picker (dev-only). */
	onMock: (() => void) | undefined;
	/** Set by the root: opens the session-tree card (`/tree`; the ctrl+t
	 *  action routes through the root too). */
	onTree: (() => void) | undefined;

	/** Dev-only: whether the backend is the mock (`--mock`) — gates the
	 *  `/mock` command's registration. */
	readonly #mock: boolean;

	constructor(backend: BackendLink, view: ModeView, options?: { mock?: boolean }) {
		this.#mock = options?.mock === true;
		this.#backend = backend;
		this.#view = view;
		this.#view.setStatus("connecting…");
	}

	/** The boot stream (the session the frontend was opened on). */
	get activeSession(): string | undefined {
		return this.#root;
	}

	/** The stream the editor, the session commands, and Esc route to. */
	get focusedStream(): string | undefined {
		return this.#focused;
	}

	#focusedState(): StreamState | undefined {
		return this.#focused === undefined ? undefined : this.#streams.get(this.#focused);
	}

	/** Resolved app keybindings, for `/help`. Called by the entry after
	 *  the registry is installed. */
	setKeybindings(facts: KeybindingFact[]): void {
		this.#keybindings = facts;
	}

	/** Whether the FOCUSED stream has a run in flight (Esc's abort leg). */
	get running(): boolean {
		return this.#focusedState()?.running ?? false;
	}

	/** The usable-model catalog, latest announcement (v21). */
	get modelsCatalog(): readonly AvailableProvider[] {
		return this.#catalog;
	}

	/** Every configured provider with its winning key source (v22). */
	get providerStatuses(): readonly ProviderStatus[] {
		return this.#providerStatuses;
	}

	/** The FOCUSED stream's register (provider + model ids), for the
	 *  picker's current marker. Undefined when it has no selection (v21's
	 *  zero-config boot). */
	get currentSelection(): { provider: string; model: string } | undefined {
		const s = this.#focusedState();
		if (s?.provider === undefined || s.model === undefined) return undefined;
		return { provider: s.provider, model: s.model };
	}

	/** The FOCUSED stream's session tree — read-only for the view. */
	get tree(): SessionTree {
		return this.#focusedState()?.tree ?? new SessionTree();
	}

	/** A row hid off the subagent list (the widget's onHidden intent) —
	 *  one of the sweep's three trigger moments. */
	notifyListHidden(): void {
		this.#sweepClosed();
	}

	/** The memory ruling (owner, v23): a closed stream that is neither
	 *  focused nor listed is unreachable memory — drop it, pane and all.
	 *  Re-run at the three moments the predicate can flip: the close
	 *  itself, a row hiding off the list, focus leaving. The root never
	 *  closes (user-facing sessions die with the process, FRONTEND.md §6),
	 *  and a dropped stream can never emit again (the close is the last
	 *  frame) — the sweep cannot strand live state. */
	#sweepClosed(): void {
		for (const s of this.#streams.values()) {
			if (!s.closed || s.parent === undefined || s.id === this.#focused) continue;
			if (this.#view.isStreamListed(s.id)) continue;
			this.#streams.delete(s.id);
			this.#view.dropStream(s.id);
		}
	}

	/** The closed-session send guard (owner ruling, v23): user-intent
	 *  commands naming a closed stream get a synthesized answer here,
	 *  never the pipe. Abort is deliberately NOT guarded — an abort for
	 *  a closed session is our own bug, and the backend's error is how
	 *  we hear about it. */
	#unlessClosed(s: StreamState, what: string): boolean {
		if (!s.closed) return true;
		this.#view.addNote(s.id, `session closed — ${what} not sent`, "warn");
		return false;
	}

	/** Rewind the FOCUSED stream to an entry (the tree card's enter).
	 *  Fire-and-forget like every command; `checked_out` + the replay pass
	 *  are the outcome. */
	checkout(entryId: string): void {
		const s = this.#focusedState();
		if (s !== undefined && this.#unlessClosed(s, "checkout")) this.#backend.checkout(s.id, entryId);
	}

	get replaying(): boolean {
		return this.#focusedState()?.replaying ?? false;
	}

	/**
	 * Switch focus to a stream (the list's Enter, Esc's parent walk). The
	 * view swaps the transcript pane and discards the editor draft; the
	 * mode re-emits every dock-level fact from the newly focused stream.
	 */
	focusStream(stream: string): void {
		if (stream === this.#focused || !this.#streams.has(stream)) return;
		this.#focused = stream;
		this.#view.showStream(stream);
		this.#emitFocusedState();
		// Focus leaving is one of the sweep's three trigger moments: a
		// closed, unlisted stream just became unreachable.
		this.#sweepClosed();
	}

	/** Esc's law (2026-10 ruling): navigation before destruction — a
	 *  non-root stream's Esc ALWAYS walks to the parent (viewing is never
	 *  destructive; the old order aborted a running child from its own
	 *  pane — one key, two meanings, decided by state the user wasn't
	 *  tracking). Abort is the root's: killing the parent's run takes the
	 *  subagent calls with it (the bridge tree-kills the children). An
	 *  idle root's Esc falls through to the editor (its autocomplete
	 *  dismiss). Returns whether it acted. */
	escape(): boolean {
		const s = this.#focusedState();
		if (s === undefined) return false;
		if (s.id !== this.#root) {
			this.focusStream(s.parent ?? this.#root ?? s.id);
			return true;
		}
		if (s.running) {
			this.#backend.abort(s.id);
			return true;
		}
		return false;
	}

	/** Editor submit: slash space first (`/compact [guidance]` is a wire
	 *  command — the guidance rides the frame as this invocation's
	 *  directives; `/help` lists keys and commands; `exit`/`quit` end the
	 *  TUI; a skill name formats the wire's invocation tag — the
	 *  `<skill name="…"/>` marker, expanded by the backend at the message
	 *  door, the interim UX until skill chips land), else a plain message
	 *  to the FOCUSED stream. */
	submit(text: string): void {
		const s = this.#focusedState();
		if (s === undefined || text === "") return;
		if (text.startsWith("/")) {
			const body = text.slice(1).trim();
			const space = body.indexOf(" ");
			const name = space === -1 ? body : body.slice(0, space);
			const args = space === -1 ? "" : body.slice(space + 1).trim();
			const entry = this.#slashEntries().find(candidate => candidate.name === name);
			if (entry !== undefined) entry.run(args);
			else this.#view.addNote(undefined, `/${name} is not a command — /help lists them`, "warn");
			return;
		}
		if (!this.#unlessClosed(s, "message")) return;
		this.#backend.message(s.id, text);
	}

	/**
	 * The slash command set — the one home. The dropdown reads it and the
	 * interpreter runs it, so a command cannot exist in one and not the
	 * other (the /help-shipped-but-unlisted miss was exactly that split).
	 * Every entry carries its behavior; `kind` marks the skill entries for
	 * the dropdown's type column. Session-scoped commands target the
	 * focused stream; backend-level ones (login/logout) name no session.
	 */
	slashCommands(): Array<{ name: string; description: string; kind: "command" | "skill" }> {
		return this.#slashEntries().map(({ name, description, kind }) => ({ name, description, kind }));
	}

	#slashEntries(): Array<{ name: string; description: string; kind: "command" | "skill"; run: (args: string) => void }> {
		const focused = () => this.#focusedState();
		return [
			{
				name: "compact",
				description: "summarize the context now",
				kind: "command",
				run: args => {
					const s = focused();
					if (s === undefined || !this.#unlessClosed(s, "compact")) return;
					const directives = args === "" ? undefined : args;
					this.#backend.compact(s.id, directives);
				},
			},
			{
				name: "continue",
				description: "run again over the existing conversation, no new message",
				kind: "command",
				run: () => {
					const s = focused();
					if (s === undefined || !this.#unlessClosed(s, "continue")) return;
					this.#backend.continue(s.id);
				},
			},
			{ name: "help", description: "list keys and commands", kind: "command", run: () => this.#showHelp() },
			{ name: "login", description: "store a provider API key", kind: "command", run: () => this.onLogin?.() },
			{ name: "logout", description: "remove a stored provider key", kind: "command", run: () => this.onLogout?.() },
			{ name: "model", description: "switch the model", kind: "command", run: () => this.onModel?.() },
			// Dev-only: the mock event gallery. Bare `/mock` opens the picker;
			// `/mock <id>` emits directly from the same registry.
			...(this.#mock ? [{ name: "mock", description: "emit a canned wire event (dev only)", kind: "command" as const, run: (args: string) => this.mockEvent(args) }] : []),
			{ name: "thinking", description: "set the thinking level", kind: "command", run: () => this.#openThinkingPicker() },
			{ name: "tree", description: "browse the session tree, rewind to an entry", kind: "command", run: () => this.onTree?.() },
			{ name: "exit", description: "quit the TUI (shuts the backend down)", kind: "command", run: () => this.onQuit?.() },
			{ name: "quit", description: "quit the TUI (shuts the backend down)", kind: "command", run: () => this.onQuit?.() },
			// A skill invocation formats the wire's tag (FRONTEND.md §5): the
			// backend expands resolvable tags at the message door; the rest of
			// the text rides along as the message. No arguments on the tag
			// itself. Skills are per-session (v20) — the focused stream's.
			...(focused()?.skills ?? []).map(skill => ({
				name: skill.name,
				description: skill.description,
				kind: "skill" as const,
				run: (args: string) => {
					const s = focused();
					if (s === undefined || !this.#unlessClosed(s, "message")) return;
					const tag = `<skill name="${skill.name}"/>`;
					this.#backend.message(s.id, args === "" ? tag : `${tag} ${args}`);
				},
			})),
		];
	}

	#showHelp(): void {
		const names = this.#slashEntries().map(entry => `/${entry.name}`).join(" ·  ");
		this.#view.addNote(undefined, `commands ·  ${names} — @ paths complete files`, "info");
		for (const fact of this.#keybindings) {
			this.#view.addNote(undefined, `keys ·  ${fact.description}: ${fact.keys.join(" / ")}`, "info");
		}
	}

	/** The picker's select: fire the `model` command at the FOCUSED stream
	 *  (a state write at receive; `model_selected` answers). */
	switchModel(provider: string, model: string): void {
		const s = this.#focusedState();
		if (s !== undefined && this.#unlessClosed(s, "model switch")) this.#backend.setModel(s.id, provider, model);
	}

	/** The thinking picker's select: the dial rides the `model` command —
	 *  same provider/model, new thinking_level (null = the provider/model
	 *  default, always a legal selection). */
	switchThinkingLevel(level: string | null): void {
		const s = this.#focusedState();
		if (s === undefined || !this.#unlessClosed(s, "thinking level")) return;
		if (s.provider === undefined || s.model === undefined) return; // selection-less: no dial
		this.#backend.setModel(s.id, s.provider, s.model, level);
	}

	/** The focused model's thinking dial, for the picker: the announced
	 *  level names (wire order) plus the current selection. Undefined when
	 *  the focused stream has no selection or the model announces no dial
	 *  — `/thinking` notes instead of opening. */
	thinkingDial(): { levels: string[]; current: string | null | undefined } | undefined {
		const s = this.#focusedState();
		if (s === undefined || s.provider === undefined || s.model === undefined) return undefined;
		const row = this.#catalog.find(p => p.id === s.provider)?.models.find(m => m.id === s.model);
		if (row === undefined || row.thinking_levels.length === 0) return undefined;
		return { levels: row.thinking_levels, current: s.thinkingLevel };
	}

	/** `/thinking`: open the level picker when the focused model has a
	 *  dial; note otherwise (an empty picker would be a lie). */
	#openThinkingPicker(): void {
		const s = this.#focusedState();
		if (s === undefined || !this.#unlessClosed(s, "thinking level")) return;
		if (this.thinkingDial() === undefined) {
			this.#view.addNote(s.id, "this model has no thinking dial", "info");
			return;
		}
		this.onThinking?.();
	}

	/** The `/mock` command (dev-only): a bare invocation opens the picker;
	 *  an id emits directly. The registry is shared with the picker, so
	 *  the two entry modes never drift. */
	mockEvent(id: string): void {
		if (id === "") {
			this.onMock?.();
			return;
		}
		const entry = mockEventById(id);
		if (entry === undefined) {
			this.#view.addNote(undefined, `unknown mock event: ${id} — /mock opens the picker`, "warn");
			return;
		}
		const s = this.#focusedState();
		if (s === undefined) return;
		this.#backend.mockEmit(s.id, entry.event());
	}

	/** The login card's confirm: store the key. Backend-level and
	 *  session-less (v21) — the re-announced catalogs are the ack. */
	login(provider: string, apiKey: string): void {
		this.#backend.login(provider, apiKey);
	}

	/** The logout card's pick: remove the stored key (total, idempotent). */
	logout(provider: string): void {
		this.#backend.logout(provider);
	}

	/** Ctrl+C's leg: abort the FOCUSED stream's run (Esc's law lives in
	 *  `escape()` — abort-or-parent-walk). */
	interrupt(): void {
		const s = this.#focusedState();
		if (s?.running === true) this.#backend.abort(s.id);
	}

	/** Answer a card: choices echo labels and tree-select echoes compressed
	 *  ranges; `text` carries a choice/note's note and is omitted for trees.
	 *  The answer routes to the card's own stream — focus is irrelevant. */
	answerCard(id: string, selected: string[], text: string | null): void {
		const entry = this.#cards.get(id);
		if (entry === undefined) return;
		this.#cards.delete(id);
		const payload = entry.card.kind === "tree-select" ? { selected } : { selected, text };
		this.#backend.interactionResponse(entry.stream, id, payload);
		this.#view.closeCard(id, undefined);
		this.#emitSubagents();
		this.#reportProgramStatus();
	}

	/** Whether an interaction card is open — the input listener stands
	 *  down (bar Ctrl+C) while it is, so the card owns the keyboard. */
	get hasOpenCard(): boolean {
		return this.#cards.size > 0;
	}

	/** A frontend-originated, process-level info notice. It shares the
	 *  backend notice fold and its turn-clock lifetime; it never enters
	 *  the transcript. */
	notice(id: string, text: string): void {
		this.#foldNotice(id, { id, level: "info", text });
	}

	handleFrame(parsed: ParsedServerFrame): void {
		this.#dispatchFrame(parsed);
		this.#reportProgramStatus();
	}

	#dispatchFrame(parsed: ParsedServerFrame): void {
		if (parsed.kind === "control") return this.#handleControl(parsed.frame);
		if (parsed.kind === "unknown") {
			log(`unknown frame${parsed.type ? ` type=${parsed.type}` : " (unparseable)"}: ${parsed.raw}`);
			this.#view.addNote(undefined, `unknown frame${parsed.type ? ` (${parsed.type})` : ""} — logged, connection kept`, "warn");
			return;
		}
		// The startup-failure shape (v19, v27's carrier): the report, one
		// unstamped STARTUP notice at error level carrying the reason
		// (config problems carry the setup guide), then a nonzero exit.
		// Only that shape is fatal — an early backend-level info/warn
		// notice (a routing miss, an extension's report) is ordinary.
		if (parsed.stream === undefined && parsed.event.type === "notice" && parsed.event.id === "startup" && parsed.event.level === "error" && this.#root === undefined) {
			this.onFatal?.(parsed.event.text);
			return;
		}
		const event = parsed.event;
		// The stream's own announce is the registration act — always the
		// stream's first stamped line, for the root and children alike.
		if (event.type === "session_opened") {
			const state = this.#registerStream(event);
			this.#handlers.session_opened(state, event);
			this.#emitSubagents();
			return;
		}
		// Backend-level announcements name no stream — they fold globally.
		// An unstamped arrival of any OTHER type is the wire being lenient
		// (a post-boot backend-level error is the live case): fold it into
		// the root stream, never drop it silently.
		if (parsed.stream === undefined || GLOBAL_TYPES.has(event.type)) {
			if (GLOBAL_TYPES.has(event.type)) {
				this.#handleGlobal(event);
				return;
			}
			// A close names its stream in the payload — folding it into the
			// root would mark the ROOT dead. Route by id or drop.
			if (event.type === "session_closed") {
				const target = this.#streams.get(event.id);
				if (target === undefined) {
					log(`unstamped session_closed for unknown stream ${event.id} — dropped`);
					return;
				}
				this.#handlers.session_closed(target, event);
				this.#emitSubagents();
				return;
			}
			// A backend-level notice is a PER-PROCESS condition — its id
			// keys bare, never under the root (a clear for it arrives
			// unstamped too; folding it into the root would strand the
			// pinned notice the moment the root changes).
			if (event.type === "notice" || event.type === "notice_cleared") {
				this.#foldBackendNotice(event);
				return;
			}
			const root = this.#root === undefined ? undefined : this.#streams.get(this.#root);
			if (root === undefined) {
				log(`unstamped ${event.type} before the boot's announce — dropped`);
				return;
			}
			const rootHandler = this.#handlers[event.type as StampedEventType] as ((stream: StreamState, event: SessionEvent) => void) | undefined;
			rootHandler?.(root, event);
			this.#emitSubagents();
			return;
		}
		const stream = this.#streams.get(parsed.stream);
		if (stream === undefined) {
			// A frame for an unannounced stream violates the contract (the
			// announce is always first) — log and drop, never adopt.
			log(`frame for unannounced stream ${parsed.stream}: ${event.type} — dropped`);
			return;
		}
		const handler = this.#handlers[event.type as StampedEventType] as ((stream: StreamState, event: SessionEvent) => void) | undefined;
		handler?.(stream, event);
		// The list re-projects on any stamped fold — cheap (streams are few)
		// and never stale (run state, tools, and cards all feed the atom).
		this.#emitSubagents();
	}

	/** OSC 7501 (pi-tui 1.1.0): the terminal-visible app state. pi's
	 *  priority — blocked (a card waits on the user) > working (any
	 *  stream runs or compacts — a background child is the app working)
	 *  > resting (the last run's outcome). Dedup'd: unchanged reports
	 *  don't cross. */
	#restingStatus: ProgramStatusReport = { state: "idle" };
	#lastProgramStatusJson: string | undefined;
	/** The hero shows on a FRESH root (a resumed boot's replay dominates);
	 *  a landing page, re-emitted as its facts fold — no freeze (owner
	 *  ruling: the footer is the truth surface). */
	#heroActive = false;
	#sessionsOnDisk: number | undefined;
	#extensionsSeen: AvailableExtension[] | undefined;

	#reportProgramStatus(): void {
		let status: ProgramStatusReport;
		const openCard = this.#cards.values().next().value;
		if (openCard !== undefined) {
			status = { state: "blocked", message: openCard.card.title };
		} else if ([...this.#streams.values()].some(s => s.running || s.compacting)) {
			status = { state: "working" };
		} else {
			status = this.#restingStatus;
		}
		const json = JSON.stringify(status);
		if (json === this.#lastProgramStatusJson) return;
		this.#lastProgramStatusJson = json;
		this.#view.setProgramStatus(status);
	}

	/** The hero's current facts, re-emitted from every fold that feeds a
	 *  section. No-op when the root is resumed (or not yet announced). */
	#emitHero(): void {
		if (!this.#heroActive || this.#root === undefined) return;
		const root = this.#streams.get(this.#root);
		if (root === undefined) return;
		this.#view.setHero({
			sessionId: root.id,
			cwd: root.cwd,
			sessionsOnDisk: this.#sessionsOnDisk,
			model:
				root.model === undefined
					? undefined
					: {
							name: root.modelName ?? root.model,
							provider: root.provider ?? "",
							contextWindow: root.contextWindow,
							thinkingLevel: root.thinkingLevel,
						},
			skills: root.skills.length === 0 ? undefined : root.skills.map(skill => skill.name),
			models:
				this.#catalog.length === 0
					? undefined
					: { models: this.#catalog.reduce((n, p) => n + p.models.length, 0), providers: this.#catalog.length },
			extensions:
				this.#extensionsSeen === undefined || this.#extensionsSeen.length === 0
					? undefined
					: {
							names: this.#extensionsSeen.filter(ext => ext.status === "alive").map(ext => ext.name),
							dead: this.#extensionsSeen.filter(ext => ext.status === "dead").length,
						},
		});
	}

	#handleControl(frame: ServerControlFrame): void {
		if (frame.type === "report") {
			// The report model (v19): the backend speaks first and WE are the
			// version check — a report naming any other version means our event
			// vocabulary is wrong for this pipe. Fail loud, never limp on
			// unknown frames; the entry's exit kills the mismatched child.
			if (frame.protocol_version !== PROTOCOL_VERSION) {
				this.onFatal?.(
					`protocol version mismatch: backend speaks v${frame.protocol_version}, this frontend speaks v${PROTOCOL_VERSION}`,
				);
			}
			return;
		}
		if (frame.type === "catalog_status") {
			// v26: a network check is genuinely in flight and the boot is
			// bounded-waiting on it. The strip owns it (transient — it
			// resolves inside the boot act), never a transcript print.
			this.#catalogChecking = true;
			this.#emitStrip();
			return;
		}
		this.#view.addNote(undefined, `protocol error: ${frame.message}`, "error");
	}

	/** The registration act. A rootless announce is the boot session — or
	 *  a new_session's replacement root; either way it takes the focus. A
	 *  child's announce resolves its title from the parent's `parent_call`
	 *  tool call (the `task` argument's first line). */
	#registerStream(event: Extract<SessionEvent, { type: "session_opened" }>): StreamState {
		const state = new StreamState(event.id, event.parent, event.parent_call);
		if (event.parent !== undefined && event.parent_call !== undefined) {
			const parentArgs = this.#streams.get(event.parent)?.callArgs.get(event.parent_call);
			state.title = taskTitle(parentArgs);
		}
		this.#streams.set(event.id, state);
		if (event.parent === undefined) {
			this.#root = event.id;
			this.#focused = event.id;
			this.#view.showStream(event.id);
		}
		return state;
	}

	/** Re-emit every dock-level fact from the focused stream — the footer,
	 *  the status line, the pending queue, the skill catalog. Called on
	 *  focus change and by the folds that mutate them. */
	#emitFocusedState(): void {
		const s = this.#focusedState();
		if (s === undefined) return;
		this.#view.setFooter({
			streamLabel: s.id === this.#root ? undefined : (s.title ?? s.id),
			session: s.id,
			path: s.path,
			cwd: s.cwd,
			model: s.model,
			modelName: s.modelName,
			thinkingLevel: s.thinkingLevel,
			contextWindow: s.contextWindow,
			resumed: s.resumed,
			inputTokens: s.inputTokens,
			outputTokens: s.outputTokens,
			cachedInputTokens: s.cachedInputTokens,
			cacheCreationTokens: s.cacheCreationTokens,
			cacheHitRate: s.cacheHitRate,
			cost: s.cost,
			contextUsed: s.contextUsed,
			rates: s.rates,
			running: s.running,
			closed: s.closed,
			catalog: this.#catalogStatus,
		});
		this.#view.setStatus(this.#statusText(s));
		this.#view.setPending(s.pending);
		this.#view.setSkills(s.skills);
	}

	#statusText(s: StreamState): string {
		if (s.compacting) return "compacting context…";
		if (s.running) return "working — esc interrupts";
		// The catalog check (v26) — a busy state below the run's, above
		// the blank: it resolves inside the boot act, before any run can
		// start, so the arbitration never actually contends.
		if (this.#catalogChecking) return CATALOG_CHECKING;
		// A closed stream is not busy — the blank row, and the footer's
		// state badge carries the "closed" word (the one-indicator ruling:
		// the status strip spins for busy states only).
		return "idle";
	}

	/** Emit the status line when the FOCUSED stream's status changed (a
	 *  background child's run state never lights the status line — the
	 *  list carries it). */
	#emitStatus(s: StreamState): void {
		if (s.id === this.#focused) this.#view.setStatus(this.#statusText(s));
	}

	/** The strip's backend-level emission (the catalog check): a focused
	 *  stream's own state outranks it; pre-focus the strip already reads
	 *  "connecting…", which only the check replaces. */
	#emitStrip(): void {
		const s = this.#focusedState();
		if (s !== undefined) {
			this.#view.setStatus(this.#statusText(s));
		} else if (this.#catalogChecking) {
			this.#view.setStatus(CATALOG_CHECKING);
		}
	}

	/** A backend-level notice/clear: the bare id, never a stream's. */
	#foldBackendNotice(event: Extract<SessionEvent, { type: "notice" | "notice_cleared" }>): void {
		if (event.type === "notice") {
			this.#foldNotice(event.id, event);
		} else {
			this.#notices.delete(event.id);
			this.#emitNotice();
		}
	}

	/** The one notice fold. `key` scopes the condition: a bare id for a
	 *  backend-level (per-process) condition, `stream/id` for a
	 *  per-session one — the clear's key is derived the same way at the
	 *  same stamp, so a pinned notice and its clear always meet. */
	#foldNotice(key: string, event: { id: string; level: "info" | "warn" | "error"; text: string }): void {
		this.#notices.set(key, {
			level: event.level,
			text: event.text,
			pinned: event.level === "error",
			bornTurn: this.#turnCount,
		});
		this.#emitNotice();
	}

	/** The dock's live notice: highest severity first (error > warn >
	 *  info), insertion order within a level; the rest is the overflow
	 *  count. */
	#emitNotice(): void {
		const live = [...this.#notices.values()];
		const rank = (level: string) => (level === "error" ? 0 : level === "warn" ? 1 : 2);
		live.sort((a, b) => rank(a.level) - rank(b.level));
		const top = live[0];
		this.#view.setNotice(top === undefined ? undefined : { level: top.level, text: top.text }, Math.max(0, live.length - 1));
	}

	/** The turn clock (a committed turn ages every transient by one):
	 *  a notice posted before the user's coffee break is still there
	 *  when they return — only completed turns age it out. */
	#tickTurns(): void {
		this.#turnCount++;
		let changed = false;
		for (const [id, notice] of this.#notices) {
			if (!notice.pinned && this.#turnCount - notice.bornTurn >= TRANSIENT_TURNS) {
				this.#notices.delete(id);
				changed = true;
			}
		}
		if (changed) this.#emitNotice();
	}

	/** Emit the footer when the FOCUSED stream's facts changed. */
	#emitFooter(s: StreamState): void {
		if (s.id === this.#focused) this.#emitFocusedState();
	}

	/** The one usage fold: a completion_call and a compaction_step meter
	 *  identically (v15 — compaction spend is spend), so totals are one
	 *  fold over both event kinds. Also tracks the freshest context
	 *  length (`compaction_end` overwrites with its authoritative
	 *  `tokens_after`) and the latest request's cache hit rate. */
	#meter(s: StreamState, usage: Usage, cost?: number): void {
		s.inputTokens += usage.input_tokens;
		s.outputTokens += usage.output_tokens;
		s.cachedInputTokens += usage.cached_input_tokens;
		s.cacheCreationTokens += usage.cache_creation_input_tokens;
		const promptLegs = usage.input_tokens + usage.cached_input_tokens + usage.cache_creation_input_tokens;
		s.cacheHitRate = promptLegs > 0 ? (usage.cached_input_tokens / promptLegs) * 100 : undefined;
		if (cost !== undefined) s.cost = (s.cost ?? 0) + cost;
		s.contextUsed = usage.total_tokens;
		this.#emitFooter(s);
	}

	/** The subagent list's projection (M2-DESIGN.md): every non-root
	 *  stream, its title, its activity atom. The widget owns visibility
	 *  policy (the 60s idle-hide); the projection states facts. */
	#emitSubagents(): void {
		const entries: SubagentEntry[] = [];
		for (const s of this.#streams.values()) {
			if (s.parent === undefined) continue;
			const waiting = [...this.#cards.values()].some(card => card.stream === s.id);
			entries.push({
				stream: s.id,
				parent: s.parent,
				title: s.title ?? "subagent",
				state: s.activity(waiting),
				running: s.running,
				idleSince: s.running || s.terminal === undefined ? undefined : s.terminalAt,
			});
		}
		this.#view.setSubagents(entries);
	}

	/** Run terminals close the cards OF THAT STREAM (a card blocks its own
	 *  run; other streams' cards are untouched). */
	#closeStreamCards(s: StreamState, reason: string): void {
		for (const [id, entry] of this.#cards) {
			if (entry.stream === s.id) {
				this.#cards.delete(id);
				this.#view.closeCard(id, reason);
			}
		}
	}

	/** The four backend-level announcements — unstamped, session-less. */
	#handleGlobal(event: SessionEvent): void {
		switch (event.type) {
			case "sessions_available":
				this.#sessionsOnDisk = event.sessions.length;
				if (this.#heroActive) {
					this.#emitHero();
					return;
				}
				this.#view.addNote(undefined, `${event.sessions.length} session(s) on disk`, "info");
				return;
			case "extensions_available":
				this.#extensionsSeen = event.extensions;
				for (const ext of event.extensions) {
					if (ext.status === "dead") this.#view.addNote(undefined, `extension ${ext.name} is dead: ${ext.reason ?? "unknown reason"}`, "error");
				}
				for (const conflict of event.conflicts) {
					this.#view.addNote(
						undefined,
						`extension conflict (${conflict.kind}): ${conflict.extension}'s tool "${conflict.tool}"${conflict.incumbent ? ` displaces ${conflict.incumbent}` : ""}`,
						"warn",
					);
				}
				// The inventory line is the hero's on a fresh boot; problems
				// (dead, conflicts) stay notes everywhere.
				if (this.#heroActive) {
					this.#emitHero();
					return;
				}
				this.#view.addNote(undefined, `${event.extensions.length} extension(s) loaded`, "info");
				return;
			case "models_available":
				// v21: the usable-model picker catalog — backend-level, always
				// emitted (even empty), re-announced on world change, last-wins.
				// The inventory rides the hero on a fresh boot; elsewhere the
				// fold is silent (the picker shows the same on demand).
				this.#catalog = event.providers;
				if (this.#heroActive) this.#emitHero();
				return;
			case "providers_available":
				// v22: unconditional, one act with models_available. v26: the
				// channel's resolved state folds — `offline` speaks through
				// the footer badge, the checking phase through the strip;
				// every other state is quiet. Notices ride their own event
				// (v27) — this fold carries no presentation duty.
				this.#providerStatuses = event.providers;
				this.#catalogChecking = false;
				this.#catalogStatus = event.catalog;
				// The badge and the strip ride the focused-state emission
				// (self-guards until a stream has the focus).
				this.#emitFocusedState();
				return;
			default:
				// An unstamped arrival of a stamped-vocabulary event: the wire
				// is confused, but lenient parse holds — log, never crash.
				log(`unstamped arrival of ${event.type} — dropped`);
		}
	}

	readonly #handlers: { [K in StampedEventType]: Handler<K> } = {
		// --- run lifecycle ---------------------------------------------------
		user_message: (s, event) => {
			if (!s.replaying) {
				s.running = true;
				s.terminal = undefined;
				this.#emitStatus(s);
				this.#emitFooter(s);
			}
			s.tree.addUser(event.entry_id, event.text);
			this.#view.addUser(s.id, event.entry_id, event.text);
			const next = s.pending.filter(p => p.id !== event.entry_id);
			if (next.length !== s.pending.length) {
				s.pending = next;
				if (s.id === this.#focused) this.#view.setPending(s.pending);
			}
		},
		run_finished: (s, event) => {
			s.running = false;
			s.terminal = "completed";
			s.terminalAt = Date.now();
			this.#restingStatus = { state: "done" };
			this.#emitStatus(s);
			this.#emitFooter(s);
			// A non-durable run is the persist.degraded condition's fact
			// (v27): it docks via the notice, clears on recovery — never a
			// transcript print.
			this.#closeStreamCards(s, "run finished");
		},
		run_aborted: (s, event) => {
			s.running = false;
			s.terminal = "aborted";
			s.terminalAt = Date.now();
			this.#restingStatus = { state: "idle" };
			this.#emitStatus(s);
			this.#emitFooter(s);
			this.#closeStreamCards(s, "run aborted");
			this.#view.addNote(s.id, "run aborted", "warn");
			if (event.output !== "") log(`aborted with partial output (${event.output.length} chars)`);
		},
		run_failed: (s, event) => {
			s.running = false;
			s.terminal = "failed";
			s.terminalAt = Date.now();
			this.#restingStatus = { state: "error", message: event.message.split("\n", 1)[0] };
			this.#emitStatus(s);
			this.#emitFooter(s);
			this.#view.addNote(s.id, `run failed (${event.kind}): ${event.message}`, "error");
			// Pending messages survive a failure — they drain into the next run.
		},
		// --- queueing ------------------------------------------------------------
		message_queued: (s, event) => {
			s.pending = [...s.pending, { id: event.id, text: event.text }];
			if (s.id === this.#focused) this.#view.setPending(s.pending);
		},
		messages_discarded: (s, event) => {
			const discarded = new Set(event.messages.map(message => message.id));
			s.pending = s.pending.filter(message => !discarded.has(message.id));
			if (s.id === this.#focused) this.#view.setPending(s.pending);
			this.#view.addNote(s.id, `${event.messages.length} queued message(s) discarded — the backend kept no copy`, "warn");
		},
		// --- transcript ----------------------------------------------------------
		// turn_started allocates nothing: blocks are created on demand by
		// their first content, so document order == wire arrival order.
		turn_started: (s, event) => {
			s.tree.openTurn(event.id);
			s.lastDelta = undefined;
			if (!s.replaying && !s.running) {
				// Liveness: a turn exists only within a run, and the wire has
				// no run_started — a `continue` run opens with NO user_message,
				// so the first turn_started is the certain sign. (Message runs
				// get this from user_message earlier; the guard is idempotent.)
				s.running = true;
				s.terminal = undefined;
				this.#emitStatus(s);
				this.#emitFooter(s);
			}
		},
		text_delta: (s, event) => {
			s.tree.appendTurnText(event.turn_id, event.text);
			s.lastDelta = "text";
			this.#view.appendAssistantText(s.id, event.turn_id, event.text);
		},
		reasoning_delta: (s, event) => {
			s.lastDelta = "reasoning";
			this.#view.appendReasoning(s.id, event.turn_id, event.id, event.reasoning);
		},
		turn_committed: (s) => {
			// The turn clock counts LIVE turns only: a replay pass commits
			// history, and aging a fresh notice on it would erase the
			// boot's own warnings before the pass finishes.
			if (!s.replaying) this.#tickTurns();
		},
		turn_retried: (s, event) => {
			s.tree.retryTurn(event.turn_id);
			this.#view.removeTurn(s.id, event.turn_id);
			this.#view.addNote(s.id, "turn discarded before commit — a retry follows", "info");
		},
		turn_truncated: (s) => {
			this.#view.addNote(s.id, "turn hit the provider output limit — the run continues", "warn");
		},
		tool_call: (s, event) => {
			s.tree.noteToolCall(event.internal_call_id, event.name, event.arguments);
			s.openCalls.set(event.internal_call_id, event.name);
			s.callArgs.set(event.internal_call_id, event.arguments);
			this.#view.addTool(s.id, event.turn_id, event.internal_call_id, event.name, event.arguments);
		},
		tool_result: (s, event) => {
			s.tree.addTool(event.entry_id, event.internal_call_id, event.name, event.content);
			s.openCalls.delete(event.internal_call_id);
			this.#view.setToolResult(s.id, event.internal_call_id, event.content, event.status.status === "success", event.details);
		},
		completion_call: (s, event) => {
			// v12: the per-turn report is the only home — every request's
			// usage counts, aborted and failed runs included, and replay
			// passes re-deliver it so sums survive resume.
			this.#meter(s, event.usage, event.cost);
		},
		native_item: () => {
			// Provider-native, live-only, never replayed — nothing to render yet.
			log("native_item received");
		},
		// --- notices (v27) ---------------------------------------------------------
		notice: (s, event) => {
			// (The fatal startup notice never reaches this handler —
			// handleFrame's pre-boot branch routes it to onFatal, whose
			// report prints at exit. The dock dies with the process.)
			this.#notices.set(s.id === undefined ? event.id : `${s.id}/${event.id}`, {
				level: event.level,
				text: event.text,
				pinned: event.level === "error",
				bornTurn: this.#turnCount,
			});
			this.#emitNotice();
		},
		notice_cleared: (s, event) => {
			this.#notices.delete(s.id === undefined ? event.id : `${s.id}/${event.id}`);
			this.#emitNotice();
		},
		// --- replay ------------------------------------------------------------------
		replay_begin: (s) => {
			s.replaying = true;
			s.tree.closeTurn();
			this.#view.beginReplay(s.id);
		},
		replay_end: (s) => {
			s.replaying = false;
			this.#view.endReplay(s.id);
		},
		checked_out: (s, event) => {
			// The head moves now; the full re-render arrives as the following
			// replay brackets (which also re-walk the tree's shared prefix).
			s.tree.checkout(event.entry_id);
			this.#view.addNote(s.id, `rewound to ${event.entry_id}`, "info");
		},
		// --- session-scoped announcements -----------------------------------------
		skills_available: (s, event) => {
			// v20: stamped with the session's stream, announced as each session
			// becomes visible — each stream keeps its own catalog; the editor's
			// completion shows the FOCUSED stream's.
			s.skills = event.skills.map(skill => ({ name: skill.name, description: skill.description ?? "" }));
			if (s.id === this.#focused) this.#view.setSkills(s.skills);
			if (this.#heroActive && s.id === this.#root) {
				this.#emitHero();
			} else {
				this.#view.addNote(s.id, `${event.skills.length} skill(s) loaded: ${event.skills.map(skill => skill.name).join(", ")}`, "info");
			}
		},
		session_opened: (s, event) => {
			// Registration already happened (#registerStream); here the facts
			// fold. The selection rides its own one home (v24): the stamped
			// model_selected that follows at every visibility — creation
			// included. A selection-less session (the zero-config boot) gets
			// none until the first model command lands one.
			s.provider = undefined;
			s.model = undefined;
			// Empty path = ephemeral session (nothing on disk to open).
			s.path = event.path === "" ? undefined : event.path;
			s.cwd = event.cwd === "" ? undefined : event.cwd;
			s.resumed = event.resumed;
			// Per-session facts reset here: the model_selected that follows
			// restates the resolved record, and a replay pass re-delivers
			// completion_calls, so sums rebuild from history.
			s.modelName = undefined;
			s.thinkingLevel = undefined;
			s.contextWindow = undefined;
			s.rates = undefined;
			s.inputTokens = 0;
			s.outputTokens = 0;
			s.cachedInputTokens = 0;
			s.cacheCreationTokens = 0;
			s.cacheHitRate = undefined;
			s.cost = undefined;
			s.contextUsed = undefined;
			// v20: skills are per-session — announced only when discovery found
			// at least one, so absence is unambiguous and the old session's list
			// must not survive into this one.
			s.skills = [];
			if (s.id === this.#focused) this.#view.setSkills(s.skills);
			// The hero's law: a FRESH root (boot or new_session) gets the
			// landing page; a resume's replay dominates instead.
			this.#heroActive = event.parent === undefined && !event.resumed;
			if (event.parent === undefined) {
				// A new root (boot or new_session) replaced the session: the
				// tree card's fold starts over. Children stay in the map (the
				// memory ruling) and age out of the list on their own.
				s.tree.reset();
				// Boot facts have landed — the connection is no longer
				// "connecting".
				this.#emitFocusedState();
				this.#emitHero();
			}
			// A child's delegation renders as its tool_call card on the
			// PARENT's transcript (the subagent renderer's call line carries
			// the task) — no "subagent started" note (2026-10: it only
			// existed because the default card showed a bare name).
		},
		session_closed: s => {
			// v23: the spawner vouched for this stream's death — the LAST
			// frame on it (cards settled ahead of it; nothing arrives
			// after). Advisory (owner ruling): mark, never chase. The
			// queue's entries are dead — it drains only into runs, and a
			// closed stream never runs again.
			s.closed = true;
			s.running = false;
			s.compacting = false;
			s.terminal = "closed";
			s.terminalAt = Date.now();
			if (s.pending.length > 0) {
				s.pending = [];
				if (s.id === this.#focused) this.#view.setPending(s.pending);
			}
			this.#emitStatus(s);
			this.#emitFooter(s);
			this.#sweepClosed();
			// Kept (focused or listed): the transcript explains itself.
			// Dropped: the pane went with the state, note and all.
			if (this.#streams.has(s.id)) {
				this.#view.addNote(s.id, "session closed — viewing only; nothing more is sent", "info");
			}
		},
		model_selected: (s, event) => {
			s.provider = event.provider;
			s.model = event.model;
			s.modelName = event.name;
			s.thinkingLevel = event.thinking_level;
			s.contextWindow = event.context_window;
			s.rates = event.cost;
			this.#emitFooter(s);
			this.#emitHero();
		},
		// --- interactions ------------------------------------------------------------------
		interaction_request: (s, event) => {
			const card = parseCard(event.id, event.ui_type, event.payload);
			if (card === undefined) {
				// Unknown ui_type or malformed payload: surface it, never
				// fabricate an answer (FRONTEND.md §8). The run stays blocked
				// until its terminal closes the card.
				this.#view.addNote(s.id, `cannot answer card (${event.ui_type}) — unsupported shape`, "warn");
				return;
			}
			this.#cards.set(card.id, { card, stream: s.id });
			// Cards are view-independent: any stream's card surfaces now,
			// labeled with its stream when it isn't the root's.
			this.#view.showCard(card, s.id === this.#root ? undefined : (s.title ?? s.id));
		},
		interaction_settled: (s, event) => {
			// v17: the settle close — the request was answered, retracted, or
			// its channel died. Id-only, fire-and-forget; unknown ids (already
			// answered here) are no-ops. Run terminals stay the safety net (§8).
			if (this.#cards.delete(event.id)) this.#view.closeCard(event.id, undefined);
		},
		// --- compaction -------------------------------------------------------------
		// v15 envelope: begin → delta × N → (step × N → retried?)* → end/failed.
		compaction_begin: (s) => {
			s.compacting = true;
			s.compactionFrom = s.contextUsed;
			this.#emitStatus(s);
		},
		compaction_delta: () => {
			// The live summary block lands in M3; the end row carries the fact.
			log("compaction_delta received");
		},
		compaction_step: (s, event) => {
			// Summarization spend meters exactly like a completion_call's.
			s.tree.addCompaction(event.id, event.usage.total_tokens);
			this.#meter(s, event.usage, event.cost);
		},
		compaction_retried: () => {
			// A discarded attempt: its deltas were never rendered, nothing drops.
		},
		compaction_end: (s, event) => {
			s.compacting = false;
			this.#restingStatus = { state: "done" };
			// tokens_after is the authoritative post-compaction context length.
			s.contextUsed = event.tokens_after;
			this.#view.addCompaction(s.id, s.compactionFrom, event.tokens_after);
			s.compactionFrom = undefined;
			this.#emitStatus(s);
			this.#emitFooter(s);
		},
		compaction_failed: (s, event) => {
			s.compacting = false;
			s.compactionFrom = undefined;
			this.#restingStatus = { state: "error", message: event.message.split("\n", 1)[0] };
			this.#view.addNote(s.id, `compaction failed: ${event.message}`, "error");
			this.#emitStatus(s);
		},
	};
}

/** A child stream's title from its parent tool call's arguments: the
 *  `task` field's first line, truncated. Unparseable → undefined (the
 *  projection falls back to "subagent"). */
function taskTitle(args: string | null | undefined): string | undefined {
	if (args == null) return undefined;
	try {
		const parsed: unknown = JSON.parse(args);
		if (typeof parsed !== "object" || parsed === null) return undefined;
		const task = (parsed as { task?: unknown }).task;
		if (typeof task !== "string" || task.trim() === "") return undefined;
		const firstLine = task.trim().split("\n")[0]!;
		return firstLine.length > 60 ? `${firstLine.slice(0, 59)}…` : firstLine;
	} catch {
		return undefined;
	}
}

/**
 * Choice cards retain their established lenient parse. Tree-select cards are
 * strict: every required field, every node, global id uniqueness, and every
 * selected reference is checked before the card can reach an answer path.
 * Anything unsupported or malformed returns undefined for the caller's
 * cannot-answer notice; no answer is fabricated.
 */
function parseCard(id: string, uiType: string, payload: unknown): InteractionCard | undefined {
	if (uiType === "native:tree_select") return parseTreeSelectCard(id, payload);
	if (uiType !== "native:select_one" && uiType !== "native:select_any") return undefined;
	if (typeof payload !== "object" || payload === null) return undefined;
	const p = payload as Record<string, unknown>;
	const options = Array.isArray(p.options)
		? p.options
				.filter((o): o is { label: string } => typeof o === "object" && o !== null && typeof (o as { label?: unknown }).label === "string")
				.map(o => o.label)
		: [];
	const freeText = p.free_text === true;
	// A card with neither options nor free text has no answer path.
	if (options.length === 0 && !freeText) return undefined;
	// An attached display block is read-only, but a malformed one must not be
	// silently dropped: the user would be answering without seeing the content
	// the asker attached. Reject the whole card instead of fabricating an answer.
	let display: DisplayBlock | undefined;
	if (p.display !== undefined) {
		display = parseDisplayBlock(p.display);
		if (display === undefined) return undefined;
	}
	const base = {
		id,
		uiType: uiType as "native:select_one" | "native:select_any",
		title: typeof p.title === "string" ? p.title : "(untitled ask)",
		body: typeof p.body === "string" ? p.body : "",
		...(display !== undefined ? { display } : {}),
	};
	if (options.length === 0) return { ...base, kind: "note" };
	return { ...base, kind: "choice", options, freeText };
}

/** Strict parse of an optional select-card display block: an unknown kind, an
 *  unknown field, empty roots, or a malformed node rejects the block (and the
 *  card). */
function parseDisplayBlock(value: unknown): DisplayBlock | undefined {
	if (typeof value !== "object" || value === null) return undefined;
	const block = value as Record<string, unknown>;
	if (block.kind !== "tree") return undefined;
	if (Object.keys(block).some(key => !["kind", "roots", "collapsed"].includes(key))) return undefined;
	if (!Array.isArray(block.roots) || block.roots.length === 0) return undefined;
	const ids = new Set<string>();
	for (const node of block.roots) {
		if (!parseTreeNode(node, ids)) return undefined;
	}
	let collapsed: string[] | undefined;
	if (block.collapsed !== undefined) {
		if (!Array.isArray(block.collapsed) || !block.collapsed.every(id => typeof id === "string")) return undefined;
		const groups = new Set<string>();
		const collect = (nodes: TreeNode[]): void => {
			for (const node of nodes) {
				if (node.kind === "group") {
					groups.add(node.id);
					collect(node.children);
				}
			}
		};
		collect(block.roots as TreeNode[]);
		if (!block.collapsed.every(id => groups.has(id))) return undefined;
		collapsed = block.collapsed as string[];
	}
	return { kind: "tree", roots: block.roots as TreeNode[], ...(collapsed !== undefined ? { collapsed } : {}) };
}

function parseTreeSelectCard(id: string, payload: unknown): InteractionCard | undefined {
	if (typeof payload !== "object" || payload === null) return undefined;
	const p = payload as Record<string, unknown>;
	if (Object.keys(p).some(key => !["title", "detail", "roots", "selected"].includes(key))) return undefined;
	if (typeof p.title !== "string" || (p.detail !== undefined && typeof p.detail !== "string")) return undefined;
	if (!Array.isArray(p.roots) || p.roots.length === 0 || !Array.isArray(p.selected)) return undefined;
	const ids = new Set<string>();
	const roots: TreeNode[] = [];
	for (const value of p.roots) {
		if (!parseTreeNode(value, ids)) return undefined;
		roots.push(value);
	}
	if (!p.selected.every(selected => typeof selected === "string" && ids.has(selected))) return undefined;
	return {
		id,
		kind: "tree-select",
		uiType: "native:tree_select",
		title: p.title,
		...(p.detail !== undefined ? { detail: p.detail as string } : {}),
		roots,
		selected: p.selected as string[],
	};
}

function parseTreeNode(value: unknown, ids: Set<string>): value is TreeNode {
	if (typeof value !== "object" || value === null) return false;
	const node = value as Record<string, unknown>;
	if ((node.kind !== "leaf" && node.kind !== "group") || typeof node.id !== "string" || node.id === "" || typeof node.label !== "string") {
		return false;
	}
	const allowed = node.kind === "group" ? ["kind", "id", "label", "detail", "children"] : ["kind", "id", "label", "detail"];
	if (Object.keys(node).some(key => !allowed.includes(key))) return false;
	if (node.detail !== undefined && typeof node.detail !== "string") return false;
	if (ids.has(node.id)) return false;
	ids.add(node.id);
	if (node.kind === "group") {
		if (!Array.isArray(node.children) || node.children.length === 0) return false;
		for (const child of node.children) {
			if (!parseTreeNode(child, ids)) return false;
		}
	}
	return true;
}
