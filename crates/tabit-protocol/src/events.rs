//! The serializable event stream a tabit frontend consumes.
//!
//! Events are the item-level view of one outer loop plus session-level
//! bookkeeping. The enum is closed: the CLI/RPC surface
//! ships in this workspace, so an added variant is a coordinated change,
//! not a compatibility hazard.

use crate::model::{AvailableProvider, ModelSelection};
use crate::usage::Usage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One observable moment in a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    /// The user aborted the run; `output` carries whatever assistant text
    /// had arrived before the abort.
    RunAborted {
        /// Whatever assistant text had arrived before the abort.
        output: String,
        /// The run's start, milliseconds since the Unix epoch.
        started_at_ms: u64,
        /// The abort's time, milliseconds since the Unix epoch.
        completed_at_ms: u64,
    },
    /// A user message was accepted and recorded.
    UserMessage {
        /// The AUTHORED text — what the user typed, tags intact
        /// (v25; the first-part law made wire-visible: door
        /// expansions only append, so the first text part IS the
        /// authored text). Before v25 this field was the fold.
        text: String,
        /// The message's durable entry id — the id `message_queued`
        /// announced at submit (born early: minted at accept, carried into
        /// the log at drain).
        entry_id: String,
        /// The message as the model saw it — the authored text plus
        /// the door's expansions (skill bodies, attachment labels),
        /// the whole wire fold (v25). Absent when no door expansion
        /// touched the message; read `text` then.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expanded: Option<String>,
    },
    /// A message was accepted while a run is live: it steers at the next
    /// turn boundary. The submit-time acknowledgment for messages that
    /// wait — a strong idle send drains immediately (`user_message` is
    /// its acknowledgment); an all-weak idle batch instead resolves to
    /// `messages_discarded` (v28). The `id`
    /// is the message's eventual entry id; the pending display drops
    /// exactly when a `user_message` or `messages_discarded` carrying it
    /// arrives.
    MessageQueued {
        /// The message's entry id, minted at accept.
        id: String,
        /// The AUTHORED text — the message's first part, tags intact,
        /// never the door's expansion (skill bodies, attachment
        /// labels): the first-part law keeps part[0] what the user
        /// typed, so a salvaged draft re-sent re-expands fresh.
        text: String,
    },
    /// Queued messages were discarded (abort, checkout, stop, or all-weak
    /// idle admission). The pairs hand back what the user authored —
    /// the first part, tags intact, never the expansion — ids included,
    /// so pending displays resolve by id; the messages were never part
    /// of the conversation and are not persisted.
    MessagesDiscarded {
        /// The discarded messages.
        messages: Vec<DiscardedMessage>,
    },
    /// A model call began: the request is issued. The opening bracket of a
    /// turn — every turn-scoped event until the matching `TurnCommitted`
    /// (or the turn's discard: `TurnRetried`, a run terminal) carries this
    /// turn's id. The id is the committed turn's eventual entry id (born
    /// early, ENGINE.md behavior delta 10); a turn that never commits
    /// leaves it uncommitted, and ids are never reused.
    TurnStarted {
        /// The announced turn id.
        id: String,
        /// When the turn began, milliseconds since the Unix epoch.
        /// Live runs stamp at emission; replay stamps from the turn
        /// entry's recorded time (so a replayed bracket's two stamps
        /// coincide — the entry is one moment).
        started_at_ms: u64,
    },
    /// The turn closed by `TurnStarted { id }` committed: its content is
    /// final and durably recorded. A turn that ends in `TurnRetried`, a
    /// run terminal, or an abort never commits.
    TurnCommitted {
        /// The announced id of the committed turn.
        id: String,
        /// When the turn committed, milliseconds since the Unix epoch
        /// (replay: the turn entry's recorded time — see
        /// [`SessionEvent::TurnStarted`]'s stamp note).
        completed_at_ms: u64,
    },
    /// A text delta from the assistant.
    TextDelta {
        /// The turn the delta belongs to.
        turn_id: String,
        /// The delta text.
        text: String,
    },
    /// A reasoning delta from the assistant.
    ReasoningDelta {
        /// The turn the delta belongs to.
        turn_id: String,
        /// Correlation id (unique within the run).
        id: String,
        /// The delta text.
        reasoning: String,
    },
    /// The model emitted a complete tool call (before execution decisions).
    ToolCall {
        /// The turn the call belongs to.
        turn_id: String,
        /// Tool name.
        name: String,
        /// Provider tool-call id.
        call_id: String,
        /// Rig correlation id for the execution.
        internal_call_id: String,
        /// The JSON arguments as a string, when parseable.
        arguments: Option<String>,
    },
    /// A tool body finished executing and its result was committed.
    ToolResult {
        /// The turn whose tool batch the result belongs to.
        turn_id: String,
        /// The result's durable entry id (minted at record time).
        entry_id: String,
        /// Tool name.
        name: String,
        /// Rig correlation id for the execution.
        internal_call_id: String,
        /// Exactly the text the model saw — the faithful copy (tools cap
        /// output at the source, failure text included), so the frontend
        /// never needs a second channel and never sees more than the
        /// model did. Text parts joined; non-text content (images) has no
        /// textual form.
        content: String,
        /// Structure only, never prose: the human-readable failure detail
        /// lives in `content` (a detail field would fork the truth and
        /// drift).
        status: ToolResultStatus,
        /// Derived presentation cargo, when the tool produced any:
        /// structured facts computed once where the file is (today: the
        /// edit tool's unified diff + per-edit outcomes). The shape is
        /// owned by the tool named in this event — dispatch on `name`;
        /// absent or unknown `details` degrades to `content` rendering.
        /// The per-tool shapes are TOOLS.md's table. Never
        /// model-facing: `content` remains the faithful copy, and
        /// `details` duplicates no prose — it structures what `content`
        /// already states.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<serde_json::Value>,
    },
    /// A completed model turn was rejected by a hook and will be retried;
    /// any provisional output for that turn should be discarded.
    TurnRetried {
        /// The announced id of the discarded turn.
        turn_id: String,
    },
    /// A completion request finished; its usage is final for that
    /// request. The fresh server report — the natural home of usage
    /// (v12): the full five-field `Usage` rides here, per request, and
    /// anything aggregated (a run, a session) is a sum a frontend does
    /// over these.
    CompletionCall {
        /// The turn the request belongs to.
        turn_id: String,
        /// Token usage reported by the provider, including the cache
        /// breakdown (the billing legs).
        usage: Usage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        /// The dollars the turn cost, recorded at commit from the
        /// rates in effect (v13, the invoice ruling): spend already
        /// happened — a later rate change does not rewrite it. Absent
        /// when the provider reported nothing or the model carries no
        /// rate card. Session totals are sums over these; the same
        /// value rides the session file's entry, so a resume replays
        /// exact history. `model_selected.cost` still carries the
        /// current rates for what future turns will cost.
        cost: Option<f64>,
    },
    /// A committed turn ended truncated: the provider cut generation short at
    /// its output limit (`finish_reason: length`). Informational, not a
    /// failure — the run continues exactly as usual, and a steer is the
    /// user's way to ask the model to go on.
    TurnTruncated {
        /// The turn that ended truncated.
        turn_id: String,
    },
    /// The outer loop finished successfully. `durable` is flag 8's
    /// verdict: false means the write-behind log still holds this
    /// session's entries (a `persist.degraded` notice explains; they
    /// flush and recover on later commits) — the run's output exists
    /// in memory and the log's clean prefix, not yet fully on disk.
    RunFinished {
        /// The final assistant text.
        output: String,
        /// Whether every commit reached the disk at terminal time.
        durable: bool,
        /// The run's start, milliseconds since the Unix epoch.
        started_at_ms: u64,
        /// The finish's time, milliseconds since the Unix epoch.
        completed_at_ms: u64,
    },
    /// An outer loop failed: a provider stream error, or an open/persist
    /// failure (see `kind`). Not a command outcome (commands cannot
    /// fail); the mailbox keeps draining, so later messages still run.
    /// (Persist degrade is not this: it rides the `persist.degraded`
    /// notice/clear pair and `run_finished.durable` — flag 8.)
    RunFailed {
        /// The failure, in display form.
        message: String,
        /// The failure's class (an open string: unknown kinds display
        /// generically). See [`RunFailedKind`]'s
        /// well-known values.
        kind: String,
        /// The run's start, milliseconds since the Unix epoch.
        started_at_ms: u64,
        /// The failure's time, milliseconds since the Unix epoch.
        completed_at_ms: u64,
    },
    /// A notice: the backend's one channel for everything a user
    /// should see that is not conversation — operational reports,
    /// recovered degradations, and blocking conditions. Severity
    /// (`level`) and lifetime are the producer's ruling; placement
    /// and transient aging are the frontend's. A blocking condition
    /// (`Error`) pins until its [`SessionEvent::NoticeCleared`];
    /// operational reports and recovered degradations (`Info`/`Warn`)
    /// are transient — the frontend ages them on its own clock.
    /// `id` names the condition at its emitter (stream-stamped =
    /// per-session, unstamped = per-process): a repeat replaces,
    /// a clear targets it. `run_failed` stays its own event (a run
    /// terminal, not a notice).
    Notice {
        /// The condition's id at its emitter (see the well-known
        /// values on [`NoticeId`]).
        id: String,
        /// The producer-assigned severity.
        level: NoticeLevel,
        /// The display text.
        text: String,
    },
    /// A pinned condition ended — emitted by the same producer, at
    /// the moment the condition stops being true (a world refresh
    /// made models usable, the log flush recovered). Only `Error`
    /// notices ever clear; transients simply age out.
    NoticeCleared {
        /// The cleared condition's id.
        id: String,
    },
    /// Replay began: the backend is re-emitting the session's active
    /// chain as finalized live events — the same shapes a live run
    /// produces, ids included verbatim, deltas whole. `total` is the
    /// number of events the pass will emit between this and
    /// `replay_end` (v19's name; the count is the progress
    /// denominator — a frontend may track it, or ignore the pass
    /// whole).
    ReplayBegin {
        /// The pass's event count (the progress denominator).
        total: u64,
    },
    /// The replay pass ended: every event it announced has been emitted.
    ReplayEnd,
    /// A `checkout` succeeded: the session's active chain now ends at
    /// `entry_id` (inclusive). Followed immediately by a full replay
    /// pass bracketing the rewound chain — the pass is the re-render
    /// (`base_id: null` = the frontend drops everything it holds; the
    /// reserved suffix upgrade flips it to `Some` and shrinks the
    /// pass behind the same bracket).
    CheckedOut {
        /// The entry the chain now ends at — the command's target.
        entry_id: String,
        /// Where the frontend may stop dropping: `null` = full
        /// re-render (today's only mode).
        #[serde(default)]
        base_id: Option<String>,
    },
    /// The session catalog, announced once at startup, after the boot
    /// session's announcements (its notes, then its skills catalog):
    /// every stored session, newest first, from a
    /// header-only listing (lazy loading — only the boot session is
    /// loaded). Minimal by ruling; a plain object fields can grow
    /// into. A brand-new session has no file yet and is absent.
    SessionsAvailable {
        /// Every stored session, newest first.
        sessions: Vec<AvailableSession>,
    },
    /// A session's skills catalog (v20): every skill the four-source
    /// discovery merged over that session's own cwd — one discovery
    /// per session build, the same facts the session's prompt
    /// catalog carries. **Stamped with the session's stream** and
    /// announced as each session becomes visible (the boot attach,
    /// `new_session`, `open_session`); fold per stream — a subagent
    /// child is a full session host in its own cwd and announces
    /// its own catalog. Only announced when discovery found at
    /// least one skill (no empty announcements). Skill
    /// *invocation* needs no wire shape: the model calls the
    /// `skill` tool, which is an ordinary `tool_call`/`tool_result`
    /// pair on the asking session's stream.
    SkillsAvailable {
        /// Every discovered skill.
        skills: Vec<AvailableSkill>,
    },
    /// The extension catalog, announced once at startup right after
    /// `skills_available` (v9): every discovered extension with its
    /// provenance and standing, plus the load-time conflict reports
    /// (extension-replaces-core, extension-vs-extension refusals).
    /// **Unstamped, backend-level** — one backend process has one
    /// extension host. Only announced when discovery found at least
    /// one extension (a refusal is a discovered extension too — it
    /// reports as dead with its reason).
    ExtensionsAvailable {
        /// Every discovered extension, alive or dead.
        extensions: Vec<AvailableExtension>,
        /// The name-assembly's conflict reports — the mandatory
        /// replaces-core signal and the peer-refusal notices
        /// (EXTENSIONS.md's naming ruling).
        conflicts: Vec<ExtensionConflict>,
    },
    /// The usable model catalog, announced once at startup right
    /// after `extensions_available` (v21): every usable provider
    /// (key resolvable via auth.toml/`api_key_env`, or declared
    /// `keyless = true`) with its models. **Unstamped,
    /// backend-level** — one backend process has one model
    /// registry. Unlike the skills/extension catalogs it is
    /// **unconditional**: emitted even when empty, so the frame's
    /// absence means "protocol older than v21", never "no models";
    /// `providers: []` is the legal "no usable models at this
    /// backend" state. Pure picker data (v22: the login/logout
    /// view's data moved to `providers_available`; the v21
    /// `missing_keys` half is gone). Re-announced when the world
    /// changes — a `login`/`logout` landed (the re-announcement,
    /// paired with `providers_available`'s in one act, is the
    /// command's ack), config reload when it lands; a
    /// re-announcement replaces the catalog wholesale — last-wins
    /// fold.
    ModelsAvailable {
        /// Every usable provider, in alphabetical id order; models
        /// in config-file order.
        providers: Vec<AvailableProvider>,
    },
    /// The provider catalog, announced once at startup right after
    /// `models_available` (v22): EVERY configured provider, usable
    /// or not, with its winning key source — the login/logout
    /// view's data. **Unstamped, backend-level**, and
    /// **unconditional** like its picker sibling (one version
    /// later): absence of the frame means "protocol older than
    /// v22", never "no providers"; `providers: []` is the legal
    /// no-config state. Re-announced together with
    /// `models_available` on every world change — one act, both
    /// frames, last-wins fold.
    ProvidersAvailable {
        /// Every configured provider, in alphabetical id order.
        providers: Vec<crate::model::ProviderStatus>,
        /// The downloaded catalog's channel state at this boot
        /// (v26) — why the provider list is what it is (freshly
        /// updated, cached, offline, …) and its version.
        /// Announce-if-cheap: the frontend decides whether to
        /// render it.
        catalog: crate::model::CatalogChannelStatus,
    },
    /// A session became visible in this backend: the boot session
    /// (emitted at spawn, ahead of the catalog and any replay), a
    /// `new_session` (a fresh session, `resumed: false`), or an
    /// `open_session`. One announcement shape for
    /// every path (2026-09 ruling — the handshake ack shrank to
    /// protocol-level facts so the boot session is announced exactly
    /// like every other; a frontend keeps ONE "session became
    /// visible" handler). Stamped with the session's own stream.
    SessionOpened {
        /// The session id (its event stream stamp).
        id: String,
        /// The session's file path (materializes at its first user
        /// message for a fresh session). **Empty for an ephemeral
        /// session** — in memory only, nothing to open or replay.
        path: String,
        /// The session's working directory (v16) — where its tools
        /// run and where `.tabit/sessions` rooted. The boot
        /// session's is the backend's cwd; a subagent child's is its
        /// own spawn cwd.
        cwd: String,
        /// Whether the session continues an existing chain.
        resumed: bool,
        /// The parent session's id when this session is a subagent
        /// child (v5): a child announces through the same door, and a
        /// frontend branches on this — parent sessions update their
        /// facts, children render nested or not at all. Absent for
        /// every user-facing session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
        /// The parent's tool-call correlation id whose execution
        /// spawned this session (v7, additive): the same
        /// `internal_call_id` the `ToolCall`/`ToolResult` events
        /// carry, so a frontend pairs the announce with the exact
        /// open tool call — exact under concurrent subagent calls,
        /// where arrival order cannot disambiguate. Absent whenever
        /// `parent` is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_call: Option<String>,
    },
    /// A child session's stream ended permanently (v23): **this
    /// session will never emit again — discarding its frontend state
    /// is safe.** The LAST frame on the session's stream, and
    /// exactly one per session: synthesized by the spawner-side wire
    /// when the child's pipe reaches EOF (never by the session
    /// itself — birth is self-announced, `session_opened` crossing
    /// its lineage at the source; death is vouched by the
    /// spawner-side wire, because a crash path cannot announce
    /// itself and one synthesis point cannot duplicate). The cascade
    /// is the backend's: process death is subtree death (tree-kill
    /// is the substrate), so a dying child closes every session
    /// whose frames crossed its lane, descendants included — a
    /// frontend discards exactly the sessions it receives closes
    /// for, with no tree inference. **Children only**: a user-facing
    /// session never gets one (its death is the backend process's
    /// own — the pipe closing is the signal), and run completion is
    /// NOT death — a completed subagent parked for `followup` emits
    /// nothing until its process actually exits. Never replayed: a
    /// resumed session is a live session again.
    SessionClosed {
        /// The closing session's id — the same id the frame's stream
        /// stamp carries.
        id: String,
    },
    /// The session's current model selection (v24 — renamed from
    /// `model_changed`, and now uniform): announced live whenever a
    /// session becomes visible — at creation (`new_session`, the
    /// fresh boot), ahead of every replay pass (`open_session`,
    /// re-replay, checkout) — and at every `model` command (a state
    /// write at receive). State is announced, never reconstructed
    /// from history. Never emitted for a session with no selection
    /// (the zero-config boot announces none until the first `model`
    /// command lands one, v21 amended).
    ModelSelected {
        /// Provider id from tabit config.
        provider: String,
        /// Model id within the provider.
        model: String,
        /// Active thinking level name, when the model defines levels.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking_level: Option<String>,
        /// The model's context window in tokens, when config states
        /// one (v11) — a context meter's denominator.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_window: Option<u64>,
        /// The model's display name, when config states one (v11);
        /// frontends fall back to the model id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Per-million-token pricing, when config states it (v11).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<crate::model::Cost>,
    },
    /// A provider-native output item rig does not model, preserved
    /// verbatim for forwarding.
    NativeItem {
        /// The turn the item belongs to.
        turn_id: String,
        /// The raw item.
        item: Value,
    },
    /// A tool or hook asked the user a question; answered by
    /// `SessionCommand::InteractionResponse`. The vocabulary is
    /// routing-generic (v4): `ui_type` names the widget the frontend
    /// should render — `native:*` types render in every conforming
    /// frontend (see `templates`), extension types (`ext:<id>:*`)
    /// render where the extension's widgets live — and `payload` is
    /// opaque cargo the asker shaped however it wants. Several may be
    /// open at once (concurrent chains, any answer order). Never
    /// persisted, never replayed; the durable record is the tool
    /// result.
    InteractionRequest {
        /// Backend-minted request id (UUIDv7, like every protocol id).
        id: String,
        /// The widget type (`templates` owns the native names).
        ui_type: String,
        /// The ask, opaque to the core.
        payload: serde_json::Value,
    },
    /// An interaction request settled — answered, retracted, or dead
    /// (v17). The first answer lands and the rest are dropped by the
    /// hub's id routing; this event is how every *other* holder of the
    /// card learns it is no longer needed (with one frontend, run
    /// terminals sufficed as the close signal; with more channels
    /// answering, a card can die long before any terminal). Id-only by
    /// ruling: the answer itself is indirectly visible wherever its
    /// asker surfaces it (the tool result, typically). Fire-and-forget
    /// from every settle site; stamped like the request it closes.
    InteractionSettled {
        /// The settled request's id.
        id: String,
    },
    /// A compaction invocation began (v15): the envelope for every
    /// following compaction event until `compaction_end` or
    /// `compaction_failed`. No id — the session's stream stamp scopes
    /// it (invocations are serial per session by construction), and
    /// the events inside are contiguous and ordered. A multi-pass
    /// invocation emits one `compaction_step` per pass inside.
    CompactionBegin,
    /// A summary text delta inside the open pass (positional: the
    /// deltas between steps belong to the pass that next commits, or —
    /// after a `compaction_retried` — were the discarded attempt's,
    /// which drop).
    CompactionDelta {
        /// The delta text.
        text: String,
    },
    /// One pass of the invocation committed: the summary is durable
    /// as a compaction entry. Spend like any request's (v15): the
    /// fresh report and the recorded dollars meter exactly like
    /// `completion_call`s — a frontend's totals are one fold over
    /// both event kinds.
    CompactionStep {
        /// The pass's entry id — minted at pass start, durable at
        /// commit; a checkout anchor and the replay marker's
        /// correlation.
        id: String,
        /// The summarization request's usage — the fresh server
        /// report.
        usage: Usage,
        /// The dollars the request cost, recorded at commit (the
        /// invoice ruling — same semantics as `completion_call.cost`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<f64>,
    },
    /// A violating attempt was discarded and the request resent (v15)
    /// — the compaction sibling of `turn_retried`. The attempt's
    /// deltas drop; the invocation continues.
    CompactionRetried,
    /// The invocation completed: the model-visible context is now
    /// `[summary] + retained tail`; everything before the cut stays in
    /// the file (checkout there yields the full-history branch) and is
    /// visible again on the next replay pass.
    CompactionEnd {
        /// The final context length: the last pass's summary output
        /// plus the retained tail's delta sum — the base the next
        /// turn's context starts from.
        tokens_after: u64,
    },
    /// The invocation failed or was cancelled: its committed steps
    /// stand, nothing further commits, the context is their result.
    /// Not a run terminal — the run (if any) continues, and the
    /// automatic doors retry when the conditions next hold.
    CompactionFailed {
        /// Why, in display form.
        message: String,
    },
}

/// One stored session in the startup `sessions_available` catalog.
/// Minimal by ruling (fields grow when a consumer needs them); the
/// header-only listing keeps startup cheap with many sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableSession {
    /// The session id — also its event stream stamp.
    pub id: String,
    /// Creation time (RFC 3339, from the file header).
    pub created_at: String,
    /// Entries in the session file (all branches and markers).
    pub entry_count: u64,
    /// The session file's path on the host (v16) — `open_session` by
    /// id is the wire way in; this is display and debugging.
    pub path: String,
    /// The project directory the session ran in (v16) — derived from
    /// the store's root (every catalog entry is file-backed, so the
    /// derivation is total).
    pub cwd: String,
}

/// One discovered skill in the startup `skills_available`
/// announcement: the same facts the prompt catalog carries, for a
/// frontend's own listing (the invocation itself rides the ordinary
/// `tool_call` event when the model uses the `skill` tool).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableSkill {
    /// The skill's invocation name (the `skill` tool's `name`).
    pub name: String,
    /// The trigger description (the SKILL.md frontmatter).
    pub description: String,
    /// The SKILL.md's path on the host.
    pub location: String,
    /// Which discovery level supplied the entry: `user` (home) or
    /// `workspace` (cwd).
    pub level: String,
}

/// One discovered extension in the startup `extensions_available`
/// announcement (v9): the provenance a frontend needs to attribute
/// without the model ever seeing a prefix — the flat model-facing
/// names live in the tools; this carries who serves them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AvailableExtension {
    /// The package's identity (its directory under the extensions
    /// root).
    pub name: String,
    pub version: String,
    /// One line from the manifest.
    pub description: Option<String>,
    /// The package's directory on the host — the provenance.
    pub dir: String,
    /// `alive` or `dead`: handshakes that refused (version, unknown
    /// hook point), packages that failed the scan, and processes that
    /// died since all stand as dead.
    pub status: String,
    /// Why a dead extension is dead.
    pub reason: Option<String>,
    /// The tools it declared at the handshake (empty when dead).
    pub tools: Vec<AvailableExtensionTool>,
    /// The hook points it subscribed to.
    pub hooks: Vec<String>,
}

/// One declared tool in [`AvailableExtension`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableExtensionTool {
    pub name: String,
    pub description: String,
}

/// One load-time name-assembly report, riding the
/// `extensions_available` announcement: the replaces-core signal is
/// mandatory (the backend must make the replacement clear), and a
/// peer refusal names the incumbent so the user can resolve by
/// disabling one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionConflict {
    pub kind: ExtensionConflictKind,
    /// The extension whose declaration triggered the report.
    pub extension: String,
    pub tool: String,
    /// The incumbent's name (peer refusals; core replacements name
    /// the core implicitly).
    pub incumbent: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionConflictKind {
    /// The extension's tool replaced the core tool of the same name.
    ReplacesCore,
    /// The extension's tool was refused: another extension already
    /// holds the name. The newcomer is named; the user resolves by
    /// disabling one.
    RefusedPeer,
}

/// The whole announcement payload — the snapshot a backend carries
/// from its one boot-time assembly.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtensionsCatalog {
    pub extensions: Vec<AvailableExtension>,
    pub conflicts: Vec<ExtensionConflict>,
}

/// One discarded queued message, handed back by
/// [`SessionEvent::MessagesDiscarded`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscardedMessage {
    /// The entry id the message carried from accept time.
    pub id: String,
    /// The message text, for salvage as a draft.
    pub text: String,
}

/// The structured outcome of one tool execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ToolResultStatus {
    /// The tool body ran and returned normally.
    Success,
    /// No successful run of the body: an execution error, a refusal, a
    /// runtime skip, or a synthetic failure report. The detail is the
    /// event's `content`.
    Failed {
        /// The tool's exit status, when it reported one numerically
        /// (bash: the process exit code).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i64>,
    },
}

impl SessionEvent {
    /// The register announcement: a `model_selected` carrying a
    /// selection and its resolved facts — at session creation, at
    /// every receive-time write (the `model` command's own outcome),
    /// and before every replay pass (a session becoming visible
    /// always tells its model). One construction site for both the
    /// weak notice path and the worker's strong sends.
    pub fn model_selected(selection: &ModelSelection, facts: crate::model::ModelFacts) -> Self {
        Self::ModelSelected {
            provider: selection.provider.clone(),
            model: selection.model.clone(),
            thinking_level: selection.thinking_level.clone(),
            context_window: facts.context_window,
            name: facts.name,
            cost: facts.cost,
        }
    }

    /// A transient notice: an operational report (`Info`) or a
    /// recovered degradation (`Warn`). The frontend ages these out
    /// on its own clock — nothing ever clears them.
    pub fn notice_transient(id: &str, level: NoticeLevel, text: impl Into<String>) -> Self {
        debug_assert!(
            level != NoticeLevel::Error,
            "blocking conditions pin — they take notice_condition"
        );
        Self::Notice {
            id: id.to_string(),
            level,
            text: text.into(),
        }
    }

    /// A pinned blocking condition (`Error`): emitted when the
    /// condition becomes true, cleared by [`SessionEvent::notice_cleared`]
    /// from the same emitter when it stops being true.
    pub fn notice_condition(id: &str, text: impl Into<String>) -> Self {
        Self::Notice {
            id: id.to_string(),
            level: NoticeLevel::Error,
            text: text.into(),
        }
    }

    /// The clear for a pinned condition.
    pub fn notice_cleared(id: &str) -> Self {
        Self::NoticeCleared { id: id.to_string() }
    }
}

/// A notice's producer-assigned severity (FRONTEND.md's notice
/// model): `Info` reports standard operations; `Warn` says the
/// program probably did not behave as expected but recovered and
/// continues; `Error` says the program cannot continue until the
/// condition resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warn,
    Error,
}

/// A startup notice, pre-wire: what the session-assembly act derived
/// (a preference degradation, the zero-config state), typed so the
/// host's announce act can emit it as the right `Notice` — a pinned
/// condition for the zero-config state, a transient `Warn` for a
/// preference degradation. Carried out of the registry by value
/// rather than as a `SessionEvent` so the assembly layer (which owns
/// no sink) stays wire-free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupNotice {
    /// The condition's id (a [`NoticeId`] value).
    pub id: &'static str,
    /// The severity the producer ruled.
    pub level: NoticeLevel,
    /// The display text.
    pub text: String,
}

impl StartupNotice {
    /// A transient preference-degradation notice (`Warn`).
    pub fn preference(text: impl Into<String>) -> Self {
        Self {
            id: NoticeId::MODEL_PREFERENCE,
            level: NoticeLevel::Warn,
            text: text.into(),
        }
    }

    /// The zero-config condition (`Error`, pinned until the world
    /// becomes usable).
    pub fn model_unusable(text: impl Into<String>) -> Self {
        Self {
            id: NoticeId::MODEL_UNUSABLE,
            level: NoticeLevel::Error,
            text: text.into(),
        }
    }

    /// The announce-act projection into the wire event.
    pub fn into_event(self) -> SessionEvent {
        SessionEvent::Notice {
            id: self.id.to_string(),
            level: self.level,
            text: self.text,
        }
    }
}

/// The well-known notice ids (FRONTEND.md). Open on purpose: an
/// unknown id from a newer backend still folds generically (a notice
/// with an id nobody clears pins forever only if it is an `Error` —
/// the producer's ruling, honored verbatim).
pub struct NoticeId;

impl NoticeId {
    /// No usable model at this backend (the zero-config state).
    /// Stream-stamped; cleared by the world-refresh act when usable.
    pub const MODEL_UNUSABLE: &'static str = "model.unusable";
    /// A model preference degraded (`default_model`, a resumed
    /// session's model) — a transient `Warn`.
    pub const MODEL_PREFERENCE: &'static str = "model.preference";
    /// A `model` command failed validation — a transient `Warn`.
    pub const MODEL_COMMAND: &'static str = "model.command";
    /// A `login`/`logout` failed. Unstamped, backend-level; cleared
    /// by the next successful login/logout.
    pub const AUTH_FAILED: &'static str = "auth.failed";
    /// A session command failed (an unknown target, an unreadable
    /// session file, a failed listing) — a transient `Warn`.
    pub const SESSION_COMMAND: &'static str = "session.command";
    /// A startup failure the process exits on. Unstamped; pinned —
    /// the transcript is the right home too (the dock dies with the
    /// process), so frontends print it as well as pin it.
    pub const STARTUP: &'static str = "startup";
    /// A `checkout` command failed — a transient `Warn`.
    pub const CHECKOUT: &'static str = "checkout";
    /// The session log refuses to flush; records stay queued.
    /// Stream-stamped; cleared when the flush recovers.
    pub const PERSIST_DEGRADED: &'static str = "persist.degraded";
    /// A `compact` command failed — a transient `Warn`.
    pub const COMPACTION_FAILED: &'static str = "compaction.failed";
    /// An extension is dead at boot — a transient `Warn`.
    pub const EXTENSION_DEAD: &'static str = "extension.dead";
    /// A turn hit the provider output limit — a transient `Warn`.
    pub const TURN_TRUNCATED: &'static str = "turn.truncated";
}

/// The well-known `run_failed { kind }` values (an open string: a
/// backend may grow a kind, and a frontend that does not know it
/// displays the message generically instead of failing). The taxonomy
/// is what the failure paths actually produce — not the
/// provider/budget/stopped sketch the v8 contract once promised (the
/// deferral's named dependency, the write-behind producer, shipped
/// without the field; v10 lands the real one, the codex-review ruling
/// 2026-09).
pub struct RunFailedKind;

impl RunFailedKind {
    /// The provider stream errored mid-run (transport, auth at request
    /// time, a typed server rejection) — the common case.
    pub const PROVIDER: &'static str = "provider";
    /// The run could not open: the selection validated against config
    /// but could not be constructed in this environment. Retrying
    /// needs a model switch, not a resend.
    pub const MODEL: &'static str = "model";
    /// The session log refused to flush before the run started (the
    /// degraded-buffer guard) — the run never began.
    pub const PERSIST: &'static str = "persist";
    /// An internal failure class with no more specific name. Anything
    /// unknown to the frontend displays generically anyway.
    pub const ENGINE: &'static str = "engine";
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;

impl SessionEvent {
    /// The wire tag of one event kind — the `type` field's value. The
    /// match is exhaustive by construction: a new variant breaks this
    /// compile until it is tagged, so the mapping cannot silently rot
    /// (the constants below and the serialization round-trip tests pin
    /// the rest).
    #[must_use]
    pub const fn tag(&self) -> &'static str {
        match self {
            SessionEvent::RunAborted { .. } => tags::RUN_ABORTED,
            SessionEvent::UserMessage { .. } => tags::USER_MESSAGE,
            SessionEvent::MessageQueued { .. } => tags::MESSAGE_QUEUED,
            SessionEvent::MessagesDiscarded { .. } => tags::MESSAGES_DISCARDED,
            SessionEvent::TurnStarted { .. } => tags::TURN_STARTED,
            SessionEvent::TurnCommitted { .. } => tags::TURN_COMMITTED,
            SessionEvent::TextDelta { .. } => tags::TEXT_DELTA,
            SessionEvent::ReasoningDelta { .. } => tags::REASONING_DELTA,
            SessionEvent::ToolCall { .. } => tags::TOOL_CALL,
            SessionEvent::ToolResult { .. } => tags::TOOL_RESULT,
            SessionEvent::TurnRetried { .. } => tags::TURN_RETRIED,
            SessionEvent::CompletionCall { .. } => tags::COMPLETION_CALL,
            SessionEvent::TurnTruncated { .. } => tags::TURN_TRUNCATED,
            SessionEvent::RunFinished { .. } => tags::RUN_FINISHED,
            SessionEvent::RunFailed { .. } => tags::RUN_FAILED,
            SessionEvent::Notice { .. } => tags::NOTICE,
            SessionEvent::NoticeCleared { .. } => tags::NOTICE_CLEARED,
            SessionEvent::ReplayBegin { .. } => tags::REPLAY_BEGIN,
            SessionEvent::ReplayEnd => tags::REPLAY_END,
            SessionEvent::CheckedOut { .. } => tags::CHECKED_OUT,
            SessionEvent::SessionsAvailable { .. } => tags::SESSIONS_AVAILABLE,
            SessionEvent::SkillsAvailable { .. } => tags::SKILLS_AVAILABLE,
            SessionEvent::ExtensionsAvailable { .. } => tags::EXTENSIONS_AVAILABLE,
            SessionEvent::ModelsAvailable { .. } => tags::MODELS_AVAILABLE,
            SessionEvent::ProvidersAvailable { .. } => tags::PROVIDERS_AVAILABLE,
            SessionEvent::SessionOpened { .. } => tags::SESSION_OPENED,
            SessionEvent::SessionClosed { .. } => tags::SESSION_CLOSED,
            SessionEvent::ModelSelected { .. } => tags::MODEL_SELECTED,
            SessionEvent::NativeItem { .. } => tags::NATIVE_ITEM,
            SessionEvent::InteractionRequest { .. } => tags::INTERACTION_REQUEST,
            SessionEvent::InteractionSettled { .. } => tags::INTERACTION_SETTLED,
            SessionEvent::CompactionBegin => tags::COMPACTION_BEGIN,
            SessionEvent::CompactionDelta { .. } => tags::COMPACTION_DELTA,
            SessionEvent::CompactionStep { .. } => tags::COMPACTION_STEP,
            SessionEvent::CompactionRetried => tags::COMPACTION_RETRIED,
            SessionEvent::CompactionEnd { .. } => tags::COMPACTION_END,
            SessionEvent::CompactionFailed { .. } => tags::COMPACTION_FAILED,
        }
    }

    /// Whether `kind` names a real event kind (a wire tag).
    #[must_use]
    pub fn is_known_tag(kind: &str) -> bool {
        tags::LIST.contains(&kind)
    }
}

/// The wire tags as constants — the watch-list vocabulary (the
/// subscription keys name event kinds; these are their spellings).
pub mod tags {
    pub const RUN_ABORTED: &str = "run_aborted";
    pub const USER_MESSAGE: &str = "user_message";
    pub const MESSAGE_QUEUED: &str = "message_queued";
    pub const MESSAGES_DISCARDED: &str = "messages_discarded";
    pub const TURN_STARTED: &str = "turn_started";
    pub const TURN_COMMITTED: &str = "turn_committed";
    pub const TEXT_DELTA: &str = "text_delta";
    pub const REASONING_DELTA: &str = "reasoning_delta";
    pub const TOOL_CALL: &str = "tool_call";
    pub const TOOL_RESULT: &str = "tool_result";
    pub const TURN_RETRIED: &str = "turn_retried";
    pub const COMPLETION_CALL: &str = "completion_call";
    pub const TURN_TRUNCATED: &str = "turn_truncated";
    pub const RUN_FINISHED: &str = "run_finished";
    pub const RUN_FAILED: &str = "run_failed";
    pub const NOTICE: &str = "notice";
    pub const NOTICE_CLEARED: &str = "notice_cleared";
    pub const REPLAY_BEGIN: &str = "replay_begin";
    pub const REPLAY_END: &str = "replay_end";
    pub const CHECKED_OUT: &str = "checked_out";
    pub const SESSIONS_AVAILABLE: &str = "sessions_available";
    pub const SKILLS_AVAILABLE: &str = "skills_available";
    pub const EXTENSIONS_AVAILABLE: &str = "extensions_available";
    pub const MODELS_AVAILABLE: &str = "models_available";
    pub const PROVIDERS_AVAILABLE: &str = "providers_available";
    pub const SESSION_OPENED: &str = "session_opened";
    pub const SESSION_CLOSED: &str = "session_closed";
    pub const MODEL_SELECTED: &str = "model_selected";
    pub const NATIVE_ITEM: &str = "native_item";
    pub const INTERACTION_REQUEST: &str = "interaction_request";
    pub const INTERACTION_SETTLED: &str = "interaction_settled";
    pub const COMPACTION_BEGIN: &str = "compaction_begin";
    pub const COMPACTION_DELTA: &str = "compaction_delta";
    pub const COMPACTION_STEP: &str = "compaction_step";
    pub const COMPACTION_RETRIED: &str = "compaction_retried";
    pub const COMPACTION_END: &str = "compaction_end";
    pub const COMPACTION_FAILED: &str = "compaction_failed";

    /// Every tag, one per kind — registration validation reads this.
    pub const LIST: &[&str] = &[
        RUN_ABORTED,
        USER_MESSAGE,
        MESSAGE_QUEUED,
        MESSAGES_DISCARDED,
        TURN_STARTED,
        TURN_COMMITTED,
        TEXT_DELTA,
        REASONING_DELTA,
        TOOL_CALL,
        TOOL_RESULT,
        TURN_RETRIED,
        COMPLETION_CALL,
        TURN_TRUNCATED,
        RUN_FINISHED,
        RUN_FAILED,
        NOTICE,
        NOTICE_CLEARED,
        REPLAY_BEGIN,
        REPLAY_END,
        CHECKED_OUT,
        SESSIONS_AVAILABLE,
        SKILLS_AVAILABLE,
        EXTENSIONS_AVAILABLE,
        MODELS_AVAILABLE,
        PROVIDERS_AVAILABLE,
        SESSION_OPENED,
        SESSION_CLOSED,
        MODEL_SELECTED,
        NATIVE_ITEM,
        INTERACTION_REQUEST,
        INTERACTION_SETTLED,
        COMPACTION_BEGIN,
        COMPACTION_DELTA,
        COMPACTION_STEP,
        COMPACTION_RETRIED,
        COMPACTION_END,
        COMPACTION_FAILED,
    ];
}
