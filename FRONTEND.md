# FRONTEND.md — the tabit frontend contract

This is the contract for anyone building a UI on top of the tabit
backend: what the backend provides, what it expects from you, and the
invariants your UI can rely on. Read this document alone; you should
not need the codebase to design a frontend. It is also the frontend
protocol's one home — contract and design record both (owner ruling
2026-09-26; the extension protocol's superset lives in EXTENSIONS.md).

The protocol's **changelog** lives at the bottom of this doc: every
`PROTOCOL_VERSION` bump or frontend-observable change (wire or
behavior) gets an entry in the same commit. (The rule rode the
deleted GUI's CHANGELOG.md until 2026-09; this doc is its home.)

This doc owns the **mechanics** — wire format, lifecycle, the event
vocabulary's semantics, invariants. The interpretation layer — how to
render a specific tool's `details` cargo, the interaction template
payloads — lives in **TOOLS.md**, its companion since the shapes grew
past one doc (2026-09 ruling).

Wire shapes below are the **v29 contract**. v3 was the multi-session
host — session-addressed commands, `new_session`/`open_session` on the
channel, the `"main"` stream alias retired (the stream stamp is the
session id). v4 made backend-level frames **unstamped** (§6) and
generalized interaction requests to `ui_type` + opaque payloads (§8).
v7 shipped compaction (§5/§6); v8 added the `skills_available`
startup announcement (§6); v9 added `extensions_available` — the
extension catalog with provenance and the load-time conflict reports
(§6); v10 deleted the `session_created` interim (`session_opened`
with `resumed: false` is the one announcement), typed `run_failed`
with a `kind`, and put Unix-ms timestamps on the turn brackets and
run terminals; v11 put the resolved model facts on `model_changed`
(`context_window`, `name`, `cost` — optional, absent means the config
does not state one); v12 made per-turn usage complete
(`completion_call` carries the full five-field `Usage`) and deleted
`run_finished`'s aggregated usage — per-turn is the home, sums are
the frontend's; v13 put the recorded dollars on `completion_call`
(`cost` — computed once at the spend from the rates in effect and
recorded verbatim, so history survives rate changes); v14 put the
compaction pass's facts on
`compaction_finished` (usage, cost, `tokens_after`); v15 reshaped the family
into the invocation envelope — `compaction_begin` → `compaction_step` × N →
`compaction_end`/`compaction_failed`, with `compaction_retried` for discarded
attempts; v16 made the session's world visible — `session_opened` and the
catalog rows carry `cwd` (rows also `path`), and `compact.directives` became
real free text (appended to the summarization instruction for that
invocation); v17 added `interaction_settled { id }` — the settle close
for interaction cards (§8); v18 rode the routing generalization —
stamped events may carry `origin` (the speaking extension, on
re-emitted emissions), and `interaction_response.session` became
optional (omitted only on the backend's routed-back answers to
extension asks; frontends keep echoing the card's stamp); within v18,
event frames may also carry `ttl` — the node net's internal hop budget,
serialized verbatim because a node does not know (and must not know)
who reads its stdio: the consumer ignores the field (its absence means
an older backend); v19 made children **report first** — the first line
on any child pipe is the child's self-report
(`report { protocol_version }`), the initialize/ack handshake is gone
(the spawner is the version check and owns the kill), and a resumed
boot auto-replays (§3); v20 made `skills_available` **session-level** —
stamped with the session's stream and announced as each session
becomes visible, so frontends fold skills per stream and a subagent
child in another directory announces its own catalog (§6); v21 added
`models_available` — the backend-level boot announcement of the usable
model catalog (§6) — and, amended, the zero-config boot: a nullable
`session_opened.model` and the selection-less run-open failure (§3.1),
then the `login`/`logout` backend-level commands with their world
refresh, the catalog's `missing_keys` half, and the `auth.failed` notice
(§5, §6); v22 added `providers_available` — the backend-level,
unconditional announcement of every configured provider with its
winning auth source, the login/logout view's data (§6) — and removed
`missing_keys` from `models_available`, which returns to pure picker
data (§5, §6; §3.2's first-run predicate re-derives from
`providers_available`). v23 added `session_closed` — the wire-level
child-death announcement, synthesized by the spawner-side wire as the
last frame on a dead child's stream (§6). v24 made the model
announcement uniform: `model_changed` is renamed `model_selected` (it
announces the current selection, initial or switched), a fresh
session announces it at creation like every other visibility path,
and `session_opened.model` is removed — one home for one semantic.
v25 split the user message's text: `user_message.text` is the
authored text (was: the fold), and `user_message.expanded` carries
the full model-visible fold when door expansions (skills,
attachments) touched the message — absent otherwise.
v26 surfaces the catalog channel: a transient
`catalog_status` control frame announces an in-flight catalog check
(the boot bounded-waits on it, PROVIDERS.md), and the resolved state
plus cache version ride `providers_available`'s new `catalog` block.
v27 replaced the `error` event with `notice { id, level, text }` and
`notice_cleared { id }`: producers own severity and condition lifetime,
while frontends own presentation and transient aging (§6). v28 added
required message provenance and weak human/reminder input to subagent
children (§4/§5). v29 adds the native `tree_select` interaction template
(§8). Each version
landed as one protocol-version bump with no compatibility period;
always check the report's `protocol_version`. (`tabit-core --list`
prints a human table — there is no JSON listing edge.)

## Getting started: your first frontend

The sections below are the contract; this is the path through it —
the order you actually build in. Wire lines are shown as the JSONL
you read and write on the child's stdio (one frame per line; the
`type` tag is the frame's identity throughout).

1. **Spawn the backend.** `tabit-core --json`, spawned by you, in
   the project directory (sessions live under its
   `.tabit/sessions`; config resolves from the same world — a
   config-less first run is not an error: the boot announces
   `session_opened`, empty `models_available` /
   `providers_available` catalogs, no `model_selected`, and a
   teaching note (§3.2)). Session
   flags you may add: `--continue` (resume the newest stored
   session), `--session <path>`, `--model provider/model`,
   `--max-turns <n>`, `--ephemeral` (in memory, nothing persists).
   You own the lifecycle: you picked the binary, you kill it.
2. **Read the first line — the report.**
   `{"type":"report","protocol_version":29}`. Protocol facts only.
   **You are the version check**: a version you do not speak is
   yours to kill and clean up (§3). After the report there is no
   handshake state — your commands may flow from your first line
   onward.
3. **Collect the boot's addresses.** The boot announcements follow
   (common order, not a contract — build on stamps and kinds, never
   position): `session_opened` carries the boot session's id (your
   command address), then any selection notices (`notice { id: "model.unusable" | "model.preference", … }`
   — the zero-config teaching note rides here), then its
   `skills_available`, then the
   backend-level `sessions_available`, `extensions_available`,
   `models_available`, and `providers_available` catalogs, then the
   session's `model_selected` (when it has a selection) — for a
   resumed boot leading
   the replay bracket (`replay_begin` … `replay_end`).
4. **Send your first message.**
   `{"type":"message","session":"<the id>","text":"hello","origin":"human"}`. Idle,
   it starts a run (acknowledged in milliseconds by `user_message`);
   mid-run, it steers at the next turn boundary (acknowledged by
   `message_queued`). Everything the run does arrives as stamped
   events on the session's stream: `text_delta`/`reasoning_delta`,
   `tool_call`/`tool_result` pairs, turn brackets,
   `completion_call` (per-turn usage), and exactly one terminal —
   `run_finished`/`run_failed`/`run_aborted`. §6 is the vocabulary;
   §4 is the model behind it.
5. **Render by identity, not order.** Dispatch on each frame's
   `type` and stream stamp. The backend's stdout is protocol —
   never mine it for diagnostics; capture its **stderr** instead
   (that is the crash-report path, §3.7).
6. **Answer cards.** A permission gate or an extension asking the
   user crosses as `interaction_request { id, ui_type, payload }` —
   render the template (TOOLS.md), then answer with
   `{"type":"interaction_response","session":"<id>","id":"<the
   request id>","payload":{"selected":["Allow"]}}`. §8 is the card
   law; the settle close (`interaction_settled`) follows.
7. **Drive the rest through commands.** `abort` (running: preempts
   and stops the subtree), `new_session`/`open_session` (the
   multi-session host), `checkout` (rewind/branch), `model`
   (switch), `compact` (manual compaction), `login`/`logout`
   (provider keys, backend-level) — the full table with
   their timing laws is §5. Subagent children are command-addressed
   the same way: any id you saw stamped on a frame is an address.
8. **Shut down by closing stdin.** Close stdin and the backend
   dies: an in-flight run aborts (its terminal still flushes),
   queued messages discard, the process exits. Exit codes: `0`
   broken pipe, `1` startup failure (the report, then one unstamped
   `notice { id: "startup", level: "error" }` carrying the reason —
   display it; a config reason carries the first-run setup guide), `101`
   an internal crash (display the stderr report — that is what the user
   sends back).

The tabit-core source is itself a frontend of the simplest kind:
`crates/tabit-core/src/print.rs` drives exactly this loop in one
file (one message, rendered events, cards answered from stdin), and
`crates/tabit-app/examples/host_cards.rs` is the same shape reduced
to a page. Building in-process instead? That is EMBEDDING.md's
world, not this one.

## 1. Architecture: two processes, one pipe

You spawn the backend; you never link it as a library.

```
tabit-core --json [--continue | --session <path>] [--model <ref>]
```

- **stdout** carries protocol lines to you; **stdin** takes protocol
  lines from you; **stderr** carries human-oriented diagnostics you may
  ignore (never protocol data) — but capture it for crash reports.
- **One backend process hosts many sessions.** The spawn flags select
  the **boot session** — `--continue` resumes the project's newest
  (nothing to resume → fresh, announce `resumed: false` — §3.1),
  `--session <path>` a specific file, neither a fresh one — and the
  backend announces the catalog (`sessions_available`) right after
  its report. Creating, listing, opening, and switching sessions are
  channel commands (`new_session`, `open_session`; §5) — never process
  tricks. One connection per backend process (ruled scope).
- **Spawn environment.** Sessions live at `<cwd>/.tabit/sessions`
  — the directory the backend was started in; there is no
  project-root discovery (do not assume a git repo). Spawn the
  backend in the project directory. `--model <ref>` is `provider/model` or a bare model id
  when unambiguous; `--max-turns <n>` also exists (and applies to
  sessions created later in the same process). The backend binary is
  `tabit-core` — installed alongside the frontend (a sibling binary),
  so "can't find the backend" is not a failure mode in the supported
  flow.
- **Local or remote, same edge.** Locally the backend is a child
  process; remotely it is the same child spawned on the far side of
  `ssh` with stdio forwarded. Nothing in the protocol distinguishes
  the two.
- **Crash isolation is the point.** Internal backend errors panic by
  design — the process dies loudly rather than running broken. Your UI
  must survive that (see §3 and §10).

### Responsibilities (who owns what)

- **The backend owns all conversation truth**: sessions (creation,
  loading, the catalog), the log and its tree, replay, run state,
  queueing, ids, model selection. A frontend is a projection plus
  input routing — every projection is rebuildable from a replay pass.
- **The frontend owns the process lifecycle, for recovery only**:
  spawning the backend, classifying death, explaining it, and the
  user-triggered respawn (which re-reads config). The backend never
  respawns itself; the frontend never manages sessions through the
  process (spawning or killing backends to create or switch) — session
  lifecycle is command-driven on the channel.
- **The transport owns ordering**: ack-before-events, one ordered
  stream per connection; frontends never reorder frames.

## 2. Wire format

Every line in both directions is one UTF-8 JSON object, LF-terminated.
Discrimination is by `type` tag; no JSON-RPC envelope, no request ids,
no command responses — commands are fire-and-forget and their outcomes
arrive as events. Input tolerance: blank lines are skipped, a trailing
`\r` is trimmed (CRLF-safe). Output is strict LF. There is **no line
size limit** — tool output can be large; buffer accordingly.

```
← {"type":"report","protocol_version":29}
← {"type":"session_opened","stream":"019…","id":"019…","path":"…","cwd":"…","resumed":true}
← {"type":"sessions_available","sessions":[
     {"id":"019…","created_at":"2026-08-22T…","entry_count":14,"path":"…","cwd":"…"}, … ]}
← {"type":"model_selected","stream":"019…","provider":"…","model":"…","context_window":200000,"name":"…","cost":{"input":1.0,"output":4.0,"cache_read":0.1,"cache_write":0.4}}
← {"type":"replay_begin","stream":"019…","total":14}
← … the transcript as finalized events …
← {"type":"replay_end","stream":"019…"}
→ {"type":"message","session":"019…","text":"who are you?","origin":"human"}
← {"type":"user_message","stream":"019…","entry_id":"019…","text":"who are you?"}
← {"type":"turn_started","stream":"019…","id":"019…","started_at_ms":1763312345678}
← {"type":"text_delta","stream":"019…","turn_id":"019…","text":"I'm "}
← {"type":"text_delta","stream":"019…","turn_id":"019…","text":"tabit."}
← {"type":"turn_committed","stream":"019…","id":"019…","completed_at_ms":1763312347890}
← {"type":"run_finished","stream":"019…","output":"I'm tabit.","durable":true,"started_at_ms":1763312345000,"completed_at_ms":1763312348000}
```

The example's send lands while the session is idle (after
`replay_end`), so it is acknowledged directly by `user_message` — no
`message_queued` exists for idle sends (§5); a send while a run is
live is the queued case.

Every event frame is **flat**: the event's `type` and payload fields
sit next to `stream`. The `stream` stamp is the **session id** that
produced the event (the boot session's id is in the announce) — the
`"main"` alias is gone. Events from several open sessions interleave
on the connection; attribute by stamp. A frame with **no `stream`** is
a backend-level fact (§6 — the backend-level catalogs and notices):
fold it connection-level, never session-attributed. **Route
frames by stamp** (render the sessions you are viewing, ignore the
rest) and **skip unknown event `type`s** — both are
forward-compatibility paths (new event types from a newer backend can
arrive without this frontend understanding them).

**On unknown events and streams: report, don't swallow.** Skipping is
the wire rule (never fail, never render); silently *discarding* is a
debugging trap — a frontend older than its backend loses features
with no trace. Log the raw line (or surface a quiet "unsupported
frame" indicator) when you meet an unknown `type` or `stream`. Two
strategies: clients built against the `tabit-protocol` crate recompile
with every protocol change — parse failures are loud by design, and
the handshake's version gate means a matched pair never exchanges
unknown frames; hand-rolled clients should parse leniently (to a JSON
value, switch on `type` when recognized) and log the rest.

## 3. Handshake, lifecycle, exit codes

1. **The backend speaks first** (owner ruling 2026-09-25, the report
   model): its very first line is `report { protocol_version }` —
   protocol-level facts only, nothing else. **You** are the version
   check: a backend whose report names a version you do not speak is
   yours to kill and clean up (you own the lifecycle — you picked the
   binary). There is no `initialize`, no ack, no handshake state:
   after the report, everything is the event stream, and **your
   commands may flow from your first line onward** — before or after
   the report; the pipe buffers whatever arrives early. **There is no
   "next frame" guarantee after the report**: the boot's own startup
   sequence (`session_opened` with the boot's facts — the session ids
   you address commands by arrive here, never in the report — then
   its selection notices (§6) if any, then the
   boot session's `skills_available` when its discovery found
   something (v20, stamped with the boot's stream), then the
   backend-level catalogs (`sessions_available`, then
   `extensions_available`, then `models_available`, then
   `providers_available`), then the session's
   `model_selected` (when it has a selection) — for a resumed boot
   leading the replay pass,
   then live traffic) is today's common order, not a contract; other
   participants' frames
   (an extension's, origin-stamped) may interleave anywhere, in
   arrival order. Build on the events' own identities (stamps,
   kinds), never on their position after the report. `resumed: false`
   after you asked the backend to resume means the store was empty
   and the backend **started fresh — an absorbed miss, not an
   error**; show a small note.
2. **Startup failures** (a broken config/auth file, a session
   unreadable, an explicit `--model` naming a ref config does not
   know) cross as the report, then one unstamped
   `notice { id: "startup", level: "error" }` event carrying the reason, then the
   process exits nonzero. Config/auth reasons carry the first-run
   setup guide (written for the user — display it); everything else
   is a plain reason. Recovery is manual: the user fixes the file and
   you respawn the backend (config is not re-read per request by
   design). **Zero config is not a startup failure** (the 2026-10
   ruling reversal): a backend with no `providers.toml` — or no
   *usable* model (every configured provider lacks a key) — boots
   normally: no `model_selected` arrives (the session has no
   selection), `models_available`
   announces empty, a pinned notice rides as `notice { id: "model.unusable", level: "error" }`,
   and the first message's run fails at open with
   `run_failed { kind: "model" }` (§6). Which fix applies branches
   on `providers_available` (§6) — the predicate a first-run flow
   branches on (v22): **`providers_available` empty means no config
   at all** — `login` validates its provider against config, so it
   has nothing to write to; the only fix is writing `providers.toml`
   and restarting the backend (config is not re-read per request).
   **`auth: "none"` entries present means config exists but keys are
   missing** — `login` fixes it in-app, no restart. Only
   non-interactive death was ever the problem.
3. **Replay is default-on for a resumed boot** (owner ruling
   2026-09-25): a backend launched with `--continue`/`--session`
   re-emits its resident chain automatically right after the startup
   announcements — `replay_begin { total }`, the chain as finalized
   live events, `replay_end` (the count is a progress denominator;
   use it or ignore it). A fresh boot replays nothing. On request,
   any time: `open_session` of an already-open session re-replays it
   (the door's idempotent path).
4. An unparseable line or an empty/whitespace-only `message` text
   gets `protocol_error { message }`; **the connection stays open**.
   `message` texts are free-form otherwise (multi-line is fine — the
   wire is line-delimited JSON, and JSON escapes embedded newlines).
5. `protocol_error` reasons are free text for humans — display them,
   never branch on them.
6. To shut down: **close stdin**. Closing stdin is frontend death
   (ruled 2026-08 — the core dies with the frontend, regardless of
   state): an in-flight run is **aborted** (its `run_aborted` terminal
   still flushes before the stream ends), queued messages are
   discarded, and the backend exits. Interrupted results synthesize
   on the next open, exactly like a crash; the log stays durable.
7. **Exit codes: 101 is the one reliable crash signal.** `1` means a
   startup failure (the report and the startup notice above; display the
   reason) or a bad-flags exit with **no frames** (stderr message).
   `101` is an **internal error**: the process crashed itself — a
   panic in any task or thread ends the process, so a crashed backend
   never lingers as a zombie. Display the stderr report and ask the
   user to send it back. `0` covers one non-clean end: a broken pipe.
   Otherwise **detect crashes as EOF without a terminal event for the
   in-flight run**; capture stderr as the explanation — stderr is the
   **internal**-failure path (panics, the report the user sends
   back); external errors arrive as events (§6) and never require
   mining stderr.

## Reload: the frontend recipe (respawn-reload)

There is no `reload` command on the wire, by design (ruling 2026-10).
A live session's world — skills, extensions, models, merged config —
is assembled once at boot and is process-lifetime state; a mid-life
world swap is semantically ill-defined (an in-flight run's prompt was
assembled from the old world and stays stable by design). So the
honest reload is a new process, and it is **entirely the frontend's**
to perform:

1. Abort / close the backend (stdin EOF is enough).
2. Respawn `tabit-core --json` against the **same session file**.
3. The boot re-scans the world fresh — config, auth, the provider
   catalog, extensions (re-handshaked), the ladder skills — and the
   resume replay projects the conversation back. Reload done.

What survives: everything durable — the conversation, usage,
compaction state — because durability lives in the session log, not
the process. What dies: any in-flight run (killed mid-flight; the
one-blob commit law means the log holds no half-finished turn, so a
`continue` re-runs cleanly) and any **parked subagents** (they are
subprocess children and die with the parent's EOF; their own session
logs persist on disk, and a follow-up after reload spawns a fresh
child). A backend-internal reload that survives in-flight work, and
reattach-on-followup for parked children (the child session id rides
the subagent result cargo, so a respawn-resume one level down is
reconstructible), are both deferred until a scenario respawn-reload
genuinely cannot serve.

## 4. The model: runs, turns, steers, and the tree

- A **run** (outer loop) starts when a message is drained while idle:
   model turn → maybe tool calls → tool results → next model turn …
   until a turn with no tool calls. `run_finished` / `run_aborted` /
   `run_failed` end a run; **exactly one terminal per run** — persist
   degrade is not a second terminal, it rides `run_finished.durable`
   and the `persist_*` kinds (§6). A prompt that cannot be made
   durable never starts a run at all: the batch still enters the
   conversation and is acknowledged (`user_message` events — the
   messages are kept), then the refusal lands as
   `run_failed { kind: "persist" }`.
- A **message sent while a run is live is a steer**: acknowledged
   immediately (`message_queued`), enters the conversation at the next
   turn boundary (`user_message`). Never lost — the only exits from
   pending are draining and discard. **A run failure does not clear
   pending**: after `run_failed` the mailbox keeps draining; a queued
   strong message starts the next run.
- **Provenance determines idle strength (v28).** Every `message` carries
   `origin: "human" | "agent" | "system_reminder"`; this is tabit
   metadata, not the provider role (all remain provider `user` messages).
   Root-session input and agent input to a child are **strong**. Human or
   system-reminder input to a child is **weak**. Active runs drain both.
   At idle, any strong message opens one run with the whole queued
   sequence; an all-weak batch is returned with `messages_discarded`
   and opens no run. Thus a weak correction followed by a strong message
   is included ahead of it, while a weak message alone after the final
   turn is handed back rather than starting a surprise run.
- **abort** preempts the run at the next await and discards what was
   queued **at abort time** — the `messages_discarded` notice is
   immediate, emitted at the abort site **ahead of the run's
   `run_aborted` terminal**. Messages arriving *after* the abort are
   not killed by it — they queue normally; strong input starts the next
   run and all-weak child input is returned at idle admission.
- The session is an **append-only tree** of entries. You render the
   **active chain**; `checkout` moves the leaf to any entry in the
   tree — including one on an abandoned branch — and the next append
   becomes a new branch (`git checkout <hash>`, not "rewind n").
- **You hold the active branch only.** The rest of the tree is backend
   truth.

## 5. Commands

All commands are total — there is no rejection. Outcomes are events.
Session-scoped commands **always name their session** (the boot id is
in the announce; sessions you learn from `sessions_available`/
`session_opened` — subagent children included). A command naming an unknown or unloaded session
yields `notice { id: "session.command", level: "warn" }` — an **unstamped, backend-level**
frame (the routing failure belongs to no session; the message names
the id — §6).

**Children are command-addressable (v6, route-all):** a subagent
child is a full session host in its own process, and a command
addressing it is forwarded as one wire line — every command consumes
exactly as on any session, because there is no child-specific
consumption anywhere. `message` steers a live child (switching to a
subagent view and steering it is normal usage; the `message_queued`
ack arrives on the child's own stream); `abort` stops that child's
subtree without killing the parent's run. Deep trees route hop by
hop through learned tables; the address is any id you saw stamped on
a frame. Intermediate nodes do not classify messages: the target
session's mailbox applies the origin + parent-lineage rule exactly once
(§4), so deep routing does not change strength.

| command | when | effect |
|---|---|---|
| `message { session, text, origin }` | any time | `origin` is required: `human`, `agent`, or `system_reminder`. Running: steers at the next turn boundary, acknowledged by `message_queued { id, text }`. Idle: strong input starts a run (direct `user_message` acknowledgment); an all-weak batch is returned with `messages_discarded` and starts none (§4). Frontends use `human` for user input; parent delegation uses `agent`. |
| `continue { session }` | any time | parks the intent to start a run over the session's existing conversation with **no new message** — the go-ahead after a terminal you want retried (the repaired-overflow retry parks this same intent, §6). Served at the session's next beat — a run in flight finishes first. A no-op on an empty conversation. |
| `abort { session }` | any time | running: preempts (`run_aborted`); discards messages queued at abort time (`messages_discarded`, omitted when none) **and any pending checkout** (§7 — no `checked_out` follows it; reset pending-rewind UI here). **Subtree stop (v6):** aborting a session stops its in-flight subagent descendants (every descendant's terminal flushes on its own stream; instances are never destroyed) — the cascade rides the run token each tool already holds, and aborting a child by id stops that child's subtree and leaves the parent's run alive. Children with no active tool call (the future background mode) survive aborts. Post-abort messages queue normally; strong input starts the next run and all-weak child input is returned at idle admission. Idle: no run to cancel — but anything queued is still discarded (`messages_discarded`, omitted when none). |
| `new_session` | any time | creates a fresh session (same config, tools, and `--model`/`--max-turns` as the boot); its `session_opened` follows — stamped with the new session's own stream, `resumed: false` (v10: one announcement shape for every path). Nothing replays (it is empty). Never waits on any session — lifecycle writes no session's file. |
| `open_session { id }` | any time | loads the session if needed and streams a replay pass stamped with the id — the pass is the acknowledgment. Idempotent: an open session re-replays. Unknown id or unreadable file → unstamped, backend-level `notice { id: "session.command", level: "warn" }`. Creating, loading, and switching never wait on the session you are leaving; the one wait is the opened session's **own** in-flight run — its pass arrives at that run's terminal (its live streaming renders immediately; only committed history waits). |
| `checkout { session, entry_id }` | any time | moves that session's chain to the entry (any entry in the file— an off-chain target is a branch switch); see §7. A target inside an open tool roundtrip (the assistant's tool-call entry, or a mid-batch result) is not a representable chain-end: it **resolves forward** to the first closed position — the batch's last tool result — and `checked_out` reports the landing, which may differ from the ask (2026-09; was: a loud refusal). **On receipt:** the target is verified (unknown entry → immediate `notice { id: "checkout", level: "warn" }`, nothing else happens) and the still-pending messages are discarded (`messages_discarded`, handed back as drafts). The rewind itself: a run in flight is aborted first (`run_aborted` — the user rewinding has declared its continuation obsolete), then the rewind applies at the session's pause point; idle → applies immediately. |
| `model { session, provider, model, thinking_level? }` | any time | switches that session's model — the **register write**, never a chain move (§7). A **state write at receive**: the ref is validated against config (unknown provider/model → immediate `notice { id: "model.command", level: "warn" }`, nothing moves), then the entry and the live selection land at once and `model_selected` follows immediately — even mid-run (a run in flight finishes untouched on the model it bound at run open; the next run uses the new one). Validation is **config-existence only, never usability**: a `model` command naming an `auth: "none"` provider validates, lands, and announces `model_selected` — then fails at the next run open (`run_failed { kind: "model" }`), when construction finds no key. The picker rule follows: **never offer an `auth: "none"` provider without logging it in first** (§6) — `models_available`'s usable-only list is the pickable set. On a session that booted selection-less (no `model_selected` has announced one) this is how the first selection lands. Not intent: abort never touches it, rapid switches each land (last wins). Durability: no later than the next turn (the write-behind log's prompt barrier flushes the buffer — this switch included — before any turn starts); a hard death in the window loses the switch, and resume announces the register that survived. |
| `interaction_response { session, id, payload }` | after an `interaction_request` | answers a pending request; the payload is shaped by the asking template's convention (§8) — always an answer, never a dismissal. |
| `compact { session, directives? }` | any time | **manual compaction (v7)**: runs the context-summarization pass now — the same machinery as the automatic doors, forced regardless of thresholds and guarded only by the short-history skip (a history shorter than the retained-tail budget → `compaction_failed { message }` saying so; nothing runs). A session with no usable model answers `compaction_failed { message }` the same way. Idle: runs at the session's next beat. Running: **parks** — compaction never aborts a run (it does not move the chain, nothing is made obsolete) — and runs when the run ends. Outcomes: the `compaction_*` bracket (§6). `directives` (v16) is the user's free-text guidance for this invocation — appended to the summarization instruction, never persisted, never replayed: "focus on details relevant to task X which we will start next". Abort clears a parked compact (drop-all-pending-intent — no bracket follows). |
| `login { provider, api_key }` | any time | **(v21) backend-level, session-less** (like `new_session`): store `api_key` for `provider` in auth.toml — a surgical write (comments, order, and other providers' entries survive; a missing file is created owner-only, 0600 on unix), then refresh the world: the catalogs re-fold and the re-announced `models_available` + `providers_available` pair is the ack (one re-announcement act, both frames, last-wins), and every open session's next run open builds against the new key (a run in flight finishes on the agent it bound at open — by construction, never disturbed). An unknown provider, an empty/whitespace `api_key` (a typo, not a credential — storing it would flip the provider usable and meet the user as a 401), or an unwritable auth file is an unstamped `notice { id: "auth.failed", level: "error" }` — no write, no re-announcement (cleared by the next successful login/logout). The key is **not verified** at login — the next run open validates (a verify-at-login refinement is parked). Logging in a provider **already usable via `api_key_env`** succeeds all the same: the key is stored, and auth.toml then **wins over the environment** (the resolve order is auth.toml first, `api_key_env` second), so the provider's row flips from `env` to `stored` in the re-announced `providers_available` (its `models_available` row is unchanged) — and a later `logout` restores env-derived usability rather than dropping the provider (see `logout`). **Redaction:** `api_key` crosses the wire once and lands only in auth.toml — it never enters the session log, the model context, or any frame the backend emits. The command acts on the backend process that receives it; a subagent child is its own host with its own world. |
| `logout { provider }` | any time | **(v21) backend-level**: remove the provider's auth.toml key and refresh the world (the same re-announced catalog pair as the ack). **Total**: an unknown provider or an absent key is an idempotent no-op — still acked. The re-announcement reflects reality: when the provider's `api_key_env` still supplies a key, it stays usable and keeps its `models_available` row, and its `providers_available` row reports `env` — logout removed the auth.toml entry, not the environment. A session on that provider keeps its register; its next run open fails with `run_failed { kind: "model" }` until a `model` command or a new login lands. |

`checkout` needs no idle-care — the backend aborts the run for it and
applies the rewind at the pause point (§7), so sending it any time is
safe; holding it client-side until the terminal is still polite (your
user sees the rewind apply sooner). `model` needs even less: it is a
state write that happens entirely at receive — no parking, no pause
point — so send it any time and expect `model_selected` (or a
`model.command` notice) back at once. A switch that validated but fails
to construct in the environment surfaces as the next run's `run_failed`
(the run's message names the provider) — the register keeps the choice;
whether a picker needs a distinct "didn't take" signal is an open
question (§11).

**Skill invocation in message text (manual invocation, 2026-09):** a
message may carry the invocation tag `<skill name="commit"/>` — the
exact self-closing form, any number of them, anywhere in the text.
The UX is yours (typical: the user types `/commit`, confirms against
`skills_available`, and you format the tag — keeping the user's edit
painless); the backend expands at the message door: the text passes
verbatim with the tags in place as anchors, and each resolvable tag's
skill body is **appended after the message** (never in-place — a
hundred-line body mid-sentence is unreadable), frontmatter stripped,
in the same format the `skill` tool returns:

```
<skill name="commit">
…SKILL.md body…

[Skill base directory: …]
</skill>
```

Unresolvable tags — no such skill in *that session's* catalog, or an
unreadable file — are left as-is: the message is never rejected
("write to /tmp, redirect errors to /dev/null" contains no tag and is
never a fetch attempt). The log and the model's request carry the
expanded message — what the model saw is what replay shows — while
the `user_message` event splits the two (v25): `text` is the
authored message (the tag the anchor), `expanded` the whole fold
(the same split on replay). No arguments by design (pi's prompt-template is
the future direction if that ever changes), and the bare leading
`/name` shorthand is not recognized (deferred until the tag path is
stable).

**Attachments in message text (2026-10):** a message may also carry
the attachment tag `<attachment path="…"/>` — the exact self-closing
form, any number of them, anywhere in the text. The UX is yours
(typical: the user pastes an image, you write it to a temp file and
format the tag at the caret — the backend owns the contract, you own
the paste); the backend expands at the same message door, after any
skill expansion: the text passes verbatim with the tags in place as
anchors, and each resolvable tag appends, in tag order, a label (the
file's BASENAME — the tag already anchors the full path) and the
image itself as a base64 content part. The model reads the message in
full and correlates parts to tags by name.

Raster images only — PNG/JPEG/GIF/WebP — sniffed from the bytes and
verified by decode; the extension is never trusted. Unresolvable tags
(a missing or unreadable file, a non-image, a corrupt image) are left
as-is: the message is never rejected. Oversized images are downscaled
at the door, before anything is stored or sent (long edge ≤ 1568px,
≤ 5 MB post-encode), so the log and the request hold exactly what the
model saw.

**The wire stays text.** `message { session, text, origin }` carries the tags
as plain text; image bytes never cross the wire. The `user_message`
event's `text` is the authored message (the tags in place); its
`expanded` is the model-visible fold — the authored text, then each
basename label — so the transcript shows the attachment by name; you
may render the tag as an attachment chip.
Draft salvage of a discarded queued message is therefore text (the
parts were never on the wire) — re-attaching means re-sending with the
tag.

**Capability is never gated (owner ruling 2026-10):** the backend
sends image parts unconditionally. The `input` modalities
`models_available` announces are advisory picker-display data, never
an admission check — a provider stack knows its own capability better
than user config does (vision preprocessing upstream of a text-only
model makes pastes just work), and a declared text-only default would
mostly fire as false refusals on undeclared but capable models. A
server that truly cannot carry the content fails the request through
the existing provider-error path (`run_failed { kind: "provider" }`,
§6) — history carries forward; a model switch or a `checkout`
repairs.

## 6. Events

The `report` (the backend's first line), `catalog_status` (v26 —
transient, emitted only when a catalog network check is in flight,
between `report` and the catalogs; the resolved state rides
`providers_available.catalog`), and `protocol_error` are unstamped
control frames; everything else is an event — stamped when
a session produced it, **unstamped when the backend did** (the
backend-level catalogs, and every `session.command` notice — fold
those connection-level).

**Queueing and transcript**

| event | payload | when |
|---|---|---|
| `message_queued` | `id`, `text` | a `message` accepted while a run is live (a steer that waits). `id` is the message's entry id, minted here. `text` is the **authored text** — the message's first part, tags intact; the door's expansion (skill bodies, attachment labels) never rides it. Idle sends never produce this event. |
| `user_message` | `entry_id`, `text`, `expanded?` | the message drains into a run (opening batch or steer boundary) and becomes history. Consecutive `user_message`s = an opening batch. `text` is the **authored** text — what the user typed, tags intact (v25; the first-part law made wire-visible). `expanded` (v25) is the message as the model saw it — the full fold, authored text plus the door's expansions — present only when an expansion changed anything; render `expanded ?? text`, recall `text` into the editor. |
| `messages_discarded` | `messages: [{ id, text }]` | a clear site: abort (what was queued at abort time — the notice is immediate, at the abort site, ahead of `run_aborted`) or checkout (what was submitted before the checkout; §7, ahead of `run_aborted` and `checked_out`). Omitted when nothing was pending. Salvage as drafts; the backend keeps no copy. Each `text` is the **authored text** — the message's first part, tags intact — so a salvaged draft re-sent re-expands fresh at the door (no duplication). |
| `turn_started` | `id`, `started_at_ms` | a model turn begins; `id` is the turn's entry id, minted here and reused at commit. `started_at_ms` is the turn's start, Unix milliseconds (live runs stamp at emission; replay stamps from the turn entry's recorded time, so a replayed bracket's two stamps coincide). |
| `text_delta` | `turn_id`, `text` | assistant text; appends within the turn. Full-text exactly once in replay. |
| `reasoning_delta` | `turn_id`, `id`, `reasoning` | model reasoning; `id` correlates blocks within the turn (several may interleave; same-id deltas append). Full-text once per block id in replay. |
| `tool_call` | `turn_id`, `name`, `call_id`, `internal_call_id`, `arguments` | the model issued a complete tool call, before execution. `arguments` is the raw JSON string, or `null` when unparseable. |
| `interaction_request` | `id`, `ui_type`, `payload` | a tool gate (permission) or a tool body asks the user; `ui_type` names the widget and `payload` is its cargo (§8 templates own the shapes). Several may be open at once. Answer with `interaction_response`; a run terminal closes the unanswered (§8). |
| `interaction_settled` | `id` | a pending request settled — answered, retracted, or dead (v17). Id-only, fire-and-forget; close the card. Terminals remain the belt-and-suspenders close (§8). |
| `compaction_begin` | — | **(v15)** a compaction invocation began — the envelope for every compaction event until `compaction_end` or `compaction_failed`. No id: the stream stamp scopes it (invocations are serial per session), and events inside are contiguous and ordered. May arrive mid-run (between turns) or at idle. A door that finds nothing worth folding stays silent — no envelope. |
| `compaction_delta` | `text` | a summary text delta inside the open pass (positional: deltas between steps belong to the pass that next commits; after a `compaction_retried`, the pending deltas were the discarded attempt's and drop). |
| `compaction_step` | `id`, `usage`, `cost?` | **(v15)** one pass committed: the summary is durable as a compaction entry. `id` is the pass's entry id (born early, like turn ids) — a checkout anchor and the replay marker's correlation. `usage` is the summarization request's fresh report and `cost` its recorded dollars: spend that meters exactly like a `completion_call`'s — a frontend's totals are one fold over both event kinds. Multi-pass invocations emit one step per pass. |
| `compaction_retried` | — | **(v15)** a violating attempt was discarded and the request resent (`turn_retried`'s sibling): the attempt's deltas drop, the invocation continues. |
| `compaction_end` | `tokens_after` | **(v15)** the invocation completed (including an oversized exit — its passes stand): the model-visible context is now `[summary] + retained tail`, and `tokens_after` is the final length (the last pass's summary output plus the retained tail's delta sum — the base the next turn starts from). Everything before the cut stays in the file; the next replay pass still renders it, with the envelope at the boundary; checkout to a pre-compaction entry yields the full-history branch. |
| `compaction_failed` | `message` | the invocation failed or was cancelled: committed steps stand, nothing further commits. Not a run terminal — the run (if any) continues, and the automatic doors retry when the conditions next hold. |
| `tool_result` | `turn_id`, `entry_id`, `name`, `internal_call_id`, `content`, `status`, `details?` | one tool body finished; its result committed. `content` is exactly the text the model saw — already capped at the source, failure text included; render it verbatim. `status` is structure only: `success` or `failed { exit_code? }`; the detail is in `content`, not `status`. `details`, when present, is derived presentation cargo owned by the tool named in `name` — dispatch on `name`, degrade to `content` when absent or unknown. The per-tool shapes are TOOLS.md's (today's producers: `edit`'s diff + outcomes, `bash`'s truncation/spill, `subagent`'s child-session facts, `skill`'s invocation identity). |
| `completion_call` | `turn_id`, `usage`, `cost?` | one model request finished; its usage is final — the fresh server report (v12). The full five-field `Usage` rides here per request (cache legs included); anything aggregated (a run, a session) is your sum over these — aborted and failed runs count too. v13 adds `cost`: the dollars the turn cost, computed once at the spend from the rates then in effect for the model that served the call, and **recorded verbatim at commit** (the invoice ruling — spend already happened; a later rate cut does not rewrite it). Absent when the provider reported nothing or the model carries no rate card; the same value rides the session file, so replays after resume show exact history. `model_selected.cost` still carries the current rates, for what future turns will cost. |
| `turn_truncated` | `turn_id` | the committed turn ended truncated: the provider cut generation at its output limit (`finish_reason: length`). Informational, never a failure — the run continues exactly as usual (steers drain into the next turn; the run may end normally). Show it as a note; a steer is how the user asks the model to go on. |
| `turn_committed` | `id`, `completed_at_ms` | the turn is durable history. Same id as `turn_started`; `completed_at_ms` is the commit's time, Unix milliseconds (replay: the entry's recorded time). |
| `turn_retried` | `turn_id` | the turn was discarded before commit (e.g. malformed tool-call arguments); drop its provisional groups — a fresh `turn_started` follows. |
| `native_item` | `turn_id`, `item` (opaque JSON) | a provider-native output the backend does not model. **Live-only**: never replayed, never an anchor. Render or skip. |

**Steer boundary ordering.** A steer's `user_message` lands strictly
between turns: after the previous turn's `turn_committed` and
`completion_call`, before the next `turn_started` (or, if it resets a
retry, before the fresh `turn_started` that follows `turn_retried`).

**Tool rendering.** `tool_result.content` is a faithful copy of what
the model saw — render it verbatim, collapsed by default (a 500-line
read is real content). Specialized views (a diff view for `edit`, a
command block for `bash`) are a view-side dispatch on the tool name,
matched in one module with a generic name+args+result card as the
fallback; the reducer never learns tool names. The dispatch extracts
when `tool_result.content` first lands on the wire, not before — no
dead structure ahead of the data. What each tool's specialized view
consumes (its `details` cargo) is TOOLS.md's table of shapes.

**Run terminals** (exactly one per run)

| event | payload | meaning |
|---|---|---|
| `run_finished` | `output`, `durable`, `started_at_ms`, `completed_at_ms` | the run completed. `output` is the **final turn's** text (your accumulated deltas are authoritative for everything else); `durable: false` means the write-behind log still holds entries (a `persist.degraded` notice explains; they flush on later commits — nag about disk space, don't fail). The timestamps are Unix milliseconds — the run's start and finish (the turn brackets carry per-turn times). |
| `run_aborted` | `output`, `started_at_ms`, `completed_at_ms` | aborted. `output` is the final response's text **if it had arrived** — empty for a mid-stream abort. Do not rely on it: the uncommitted turn's text lives only in the deltas you accumulated. Timestamps as on `run_finished` (the abort's time is the completion). |
| `run_failed` | `message`, `kind`, `started_at_ms`, `completed_at_ms` | the failure in display form, with its class in `kind` (an open string: unknown values display generically). Well-known kinds: `provider` (the provider stream errored mid-run — transport, auth at request time, a typed rejection; the common case), `model` (the run could not open — the session has no selection at all (a zero-config boot, §3.1), or the selection validates but cannot be constructed here; retry needs a model switch or a config fix, not a resend), `persist` (the session log refused to flush before the run started — it never began), `engine` (the internal residual, incl. a subagent child process dying). Persist degrade is *not* this; it rides the `persist.degraded` notice and `durable`. Pending messages are not cleared — they drain into the next run. |

**Session navigation and configuration**

| event | payload | when |
|---|---|---|
| `sessions_available` | `sessions: [{ id, created_at, entry_count, path, cwd }]` | once, after the boot session's announcements (notes, then its stamped `skills_available` when it has skills — §3.1's order): every stored session, newest first. **Unstamped, backend-level.** Minimal by ruling — a plain object, fields grow when
   needed (v16 added `path` and `cwd`: a frontend never lists the
   directory to learn either). A brand-new session has no file yet and is absent until it records. |
| `skills_available` | `skills: [{ name, description, location, level }]` | **(v20) session-level**: stamped with the session's stream, announced right after each `session_opened` (boot, `new_session`, `open_session`) — every skill that session's own discovery merged (home `~/.agents`/`~/.tabit` + workspace `.agents`/`.tabit` skills dirs over the session's cwd, plus the process's extension contribution), the same facts that session's prompt catalog carries — `level` is `user` or `workspace` (which source won — the process's extension contribution folds as `user`). Fold skills state **per stream** (v20): a subagent child is a full session host in its own cwd and announces its own stamped catalog, which must not clobber another session's list. Only announced when the session discovered at least one skill — with per-stream folding, absence is unambiguous. Skill *invocation* is no new wire shape: the model calls the `skill` tool, an ordinary `tool_call`/`tool_result` pair on the asking session's stream; the user invokes one manually with the message-text tag (§5). |
| `extensions_available` | `extensions: [{ name, version, description?, dir, status, reason?, tools: [{ name, description }], hooks: [string] }]`, `conflicts: [{ kind, extension, tool, incumbent? }]` | **(v9)** once, in the boot announcements (§3.1): every discovered extension with its provenance (`dir`) and standing — `status` is `alive` or `dead` (a refused handshake, a failed scan, or death since; `reason` carries why). **Unstamped, backend-level** (one process, one extension host); only announced when at least one extension was discovered — a refusal counts as discovered. **A boot-time snapshot** (2026-09 ruling): a mid-run extension death does not re-announce — stderr carries the report and the catalog stands until the next backend start. `conflicts` are the boot's name-assembly reports: `kind: "replaces_core"` (an extension tool replaced the core tool of the same name — the signal is mandatory; how loudly you present it is your call) and `kind: "refused_peer"` (the newcomer was refused, `incumbent` names the extension that holds the name). Extension tool *invocation* is no new wire shape: an ordinary `tool_call`/`tool_result` pair, attributed by the model-facing name. |
| `models_available` | `providers: [{ id, name?, models: [{ id, name?, context_window?, max_tokens?, cost?, reasoning, input: [string], thinking_levels: [string] }] }]` | **(v21)** once at boot, right after `extensions_available`: every **usable** provider from config, with its models — a provider with no resolvable key (auth.toml/`api_key_env`) and no `keyless = true` declaration is not runnable and does not appear (its models go with it; no `usable` flag crosses the wire to fold). Pure picker data (v22 — the login/logout view moved to `providers_available`; the v21 `missing_keys` half is gone). **Unstamped, backend-level** (one process, one model registry). **Always emitted, even when empty**: absence of the frame means the backend speaks a protocol older than v21, never "no models"; `providers: []` is a legal state meaning "no usable models at this backend", deliberately cause-agnostic. An empty list means no run can open at this backend: surface it as a setup-state warning rather than letting the user type into a session whose first run fails at open — the signal is mandatory; how loudly you present it is your call. Providers arrive in alphabetical id order, models in config-file order; display sorting is yours. Per model: `name` is the display name (absent = fall back to `id`); `context_window`/`max_tokens` are token counts, **absent when the config does not state them** (never zero); `cost` is the same `{ input, output, cache_read, cache_write }` shape `model_selected` carries; `reasoning` says the model produces reasoning output; `input` lists the accepted modalities as lowercase strings (`"text"`, `"image"`); `thinking_levels` carries the dial's ordered **names** (never the request-merge maps behind them), empty when the model has no dial — and `thinking_level: null` is always a legal selection (the provider/model default), so a picker cycles null → the announced names. Announced at boot and **re-announced when the world changes** — a `login`/`logout` landed (§5; the re-announcement, paired with `providers_available`'s in one act, is the command's ack). Wider world changes ride respawn-reload (the Reload section above §4). a re-announcement replaces the catalog wholesale (last-wins fold). |
| `providers_available` | `providers: [{ id, name?, auth }]`, `catalog: { state, version? }` | **(v22)** once at boot, right after `models_available`: **every configured provider, usable or not**, with its winning key source — the login/logout view's data (`models_available` stays the picker's). `auth` is `"stored" | "env" | "keyless" | "none"` — the winner in resolution order: a stored auth.toml key beats the provider's `api_key_env` variable, which beats a declared `keyless = true`, which is all that remains before `"none"`. The order is the law: a **keyless provider WITH a stored key reports `stored`** — the key genuinely rides requests (`keyless` is a fallback declaration, not a prohibition; the explicit user act wins). Consumer law: **login widgets target `auth: "none"`**; **logout is offered on `auth: "stored"`**; **`env` is display-only** — the app cannot unset a persistent environment variable, so render no logout for those (the row survives `logout` unchanged, reporting `env` still). **Unstamped, backend-level. Always emitted, even when empty** (the `models_available` law, one version later): absence of the frame means the backend speaks a protocol older than v22, never "no providers"; `providers: []` means no providers configured at all (§3.2's first-run predicate). Providers arrive in alphabetical id order. Re-announced together with `models_available` on every world change — one act, both frames, last-wins fold. **`catalog` (v26)**: the downloaded catalog channel's state at this boot — `"checking"` never appears here (that's the transient control frame below); `"disabled"` (auto_update off / no config path), `"cached"` (within TTL, or a child session — children never refresh, the parent's boot owns the network), `"fresh"` (checked, current), `"updated"` (a new catalog applied THIS boot), `"pending"` (the check outlived the boot budget; downloading, applies next boot), `"offline"` (check failed; cache used); `version` is the cache's catalog version, absent when no cache exists. Announce-if-cheap: render it as a picker footnote, a boot-status line, or not at all. |
| `session_opened` | `id`, `path`, `cwd`, `resumed`, `parent?`, `parent_call?` | a session became visible in this backend — the boot (at spawn, right after the report), a `new_session`, an `open_session`, **or a subagent child** (v5). `cwd` (v16) is the session's working directory — where its tools run and where its `.tabit/sessions` roots; the boot session's is the backend's cwd, a subagent child's its own spawn cwd. `resumed: false` is a fresh session (v10: one announcement shape for every path); after you asked for a resume it means the store missed — an absorbed miss, not an error (§3.1). `parent`/`parent_call` mark a subagent child (the parent session's id, and the spawning tool call's correlation id for exact pairing under concurrent subagent calls); absent for every user-facing session. The frame carries **no model** (v24): the selection's one home is the stamped `model_selected` that follows. **Stamped with the session's own stream.** `path` is empty for an ephemeral session (in memory only; subagent children are ephemeral today). A frontend branches on `parent`: user sessions update their session facts, children render nested (or not at all) — a child announcement must never overwrite the active session's facts. The child's whole run streams on its own stamp; the spawner's transcript sees only the subagent `tool_call`/`tool_result` pair. `parent_call` pairs the child with the spawning tool call's `internal_call_id`, exact under concurrent subagent calls; absent whenever `parent` is. |
| `session_closed` | `id` | **(v23)** a child session's stream ended permanently: **this session will never emit again — discarding its state is safe.** `id` is the session id the stream stamp carries. The LAST frame on the stream, exactly once — guaranteed by construction: the close is synthesized by the spawner-side wire when the dead child's pipe reaches EOF (every frame the pipe carried has crossed already), never emitted by the session itself. The asymmetry is the ruling: birth is self-announced (`session_opened` carries its lineage from the source), death is **vouched by the spawner** — a crash path cannot announce itself, and one synthesis point cannot duplicate. **The cascade is the backend's**: process death is subtree death, so a dying child closes every session whose frames crossed its pipe, descendants included — you receive one `session_closed` per dead session and discard exactly those; no tree inference required. **Children only**: a user-facing session never gets one (its death is the backend process's own — the pipe closing is the signal, §3), and **run completion is not death** — a completed subagent parked for follow-ups emits nothing until its process actually exits (the pool's kill, the abort's cascade, a crash). Never replayed: a resumed session is live again. |
| `checked_out` | `entry_id`, `base_id` | checkout succeeded — `entry_id` is **where the chain ends** (the landing): a mid-roundtrip ask resolved forward to the batch's last tool result, so it may differ from what you sent. `base_id` is `null` today: drop everything and rebuild from the replay pass that follows. A non-null `base_id` is the reserved suffix mode (keep through `base_id`, apply the pass) — treat any non-null value as "rebuild from the pass" and you stay correct. |
| `model_selected` | `provider`, `model`, `thinking_level`, `context_window?`, `name?`, `cost?` | **(v24 — renamed from `model_changed`)** the session's **current model selection** — a session preference: the file's last `model_change`, latest in time wins (a rewind never moves it). Announced live whenever the session becomes visible — **creation included** (the fresh boot, `new_session`: right after `session_opened`, v24's uniform ruling; the selection's one home — `session_opened` no longer carries it), ahead of every replay pass (a resumed boot, `open_session`, re-replay, after `checked_out`) — idempotent, the value repeats — and at every `model` command (a state write at receive; §5). **Never inside a pass** (state is announced, not reconstructed), and **never for a session with no selection** (a zero-config boot announces no `model_selected` until the first `model` command lands one). v11: the announcement also carries the model record resolved against config — `context_window` (tokens; a context meter's denominator), `name` (a display name; fall back to the model id), and `cost` (`{ input, output, cache_read, cache_write }`, USD per million tokens). Each field is optional and **absent means the config does not state it** (never zero); a register stale against an edited config announces the ids with no facts, and the next validated switch repairs it. **The register can sit outside both catalogs** — a key-less register (post-`logout`, an explicit `--model` on a key-less provider) reports `auth: "none"` in `providers_available` and appears in no `models_available` row; a register stale against an edited config is nowhere. Keep the current register visible even when no catalog row matches it (never drop the user's current state); a picker may mark absence without synthesizing a selectable row. A validated `model` command repairs it. |

**Session discard.** Two classes, two rules. A **user-facing session**
(no `parent`) is durable: discard its state any time — re-entry
(`open_session`) replays it, and it never closes. A **child session**
(`parent` set) is process state: keep it while frames arrive, discard
it at `session_closed`. `session_closed` crosses for every session
that died, descendants included — a frontend discards exactly the
sessions it receives closes for; no tree inference required. The
vouch is recursive: each death is announced by the living spawner
one level up, and the root session's close is the backend pipe's
EOF itself (§3) — the OS vouches where no living process can. So
the complete rule is two lines: discard on `session_closed`; at
the pipe's close, discard everything.

**Notices (v27): one channel, severity and lifetime from the
producer.** Anything a user should see that is not conversation rides
`notice { id, level, text }`. The producer owns *meaning* — what
happened, how severe, when a condition ends; the frontend owns
*presentation* — where notices render and how long a transient stays
visible (its own turn clock, never wall time: a notice survives the
user being away for hours).

- `level: "info"` — a standard operation reported (harmless).
- `level: "warn"` — the program probably did not behave as expected
  but recovered and continues (a model fallback, a rejected command).
- `level: "error"` — the program cannot continue until the condition
  resolves (no usable model, the log refuses to flush). **An error
  notice pins until its `notice_cleared { id }`**, emitted by the same
  producer when the condition stops being true — never by the
  frontend, which cannot know. Info/warn are transient: they age out
  on the frontend's clock; nothing clears them.

`id` names the condition **at its emitter**: a stream-stamped notice
is a per-session condition (each session's `model.unusable` clears
independently); an unstamped one is per-process. A repeat notice with
the same id replaces (updates text, never stacks). Well-known ids:
`model.unusable` (the zero-config condition; stamped; cleared by the
world-refresh act when usable), `model.preference` (a `default_model`
or resumed-model degradation — transient warn), `model.command` (a
`model` command named a ref config does not know — transient warn),
`auth.failed` (a login/logout failed; unstamped; cleared by the next
successful login/logout), `session.command` (a session command failed
— transient warn), `checkout` (the target does not exist — transient
warn), `persist.degraded` (the log refuses to flush; stamped; cleared
when the flush recovers), `startup` (the process exits — see §3.2;
the transcript is the right home too, since the dock dies with the
process). Unknown ids fold generically — the level and the clear are
the contract, not the id's spelling.

**The transcript is conversation.** Lifecycle notices live in the
dock (a status region, a pinned line — presentation is yours); they
are not transcript entries. A minimal frontend renders notices on its
one line surface (print mode: stderr); a rich one docks them and ages
transients by completed turns. External errors never travel as
stderr — stderr is the internal-failure report (§3.5); you never
mine it for user-facing meaning.

**Write-behind persistence (shipped).** Commits are
memory-first: the resident state (tree, head, context) is the
in-session truth and the file is its write-behind mirror — always a
clean prefix of commit order. Entering a run, the buffer retries
whatever a previous failure stuck; a still-refusing flush blocks the
start (`run_failed`, the mailbox's messages handed back as drafts) —
no turn runs twice on a memory-only write. The gate's one accepted
trade: a session with no user message yet has nothing owed to the
disk, so its first turn runs in memory against a dead disk and the
degrade announces at the turn's own commit. `model_change` and the
`checkout`/`aborted` side records ride the buffer (the marker
classification ruling): durable no later than the next user message's
commit, and a hard death in the window loses them — hand-redoable,
and resume announces whichever register survived.

**Replay** (brackets; content is finalized events from the catalog
above — full-text deltas, same ids as live)

| event | payload | when |
|---|---|---|
| `replay_begin` | `total` | a replay pass begins (a resumed boot's automatic pass, an `open_session` re-replay, or after `checked_out`). `total` = **events** to come between the brackets (the progress denominator). |
| `replay_end` | — | the pass ends; live traffic (or quiescence) follows. |

`usage` objects are protocol-owned:
`{ input_tokens, output_tokens, total_tokens, cached_input_tokens,
cache_creation_input_tokens }` (u64; `total = input + output`; the
cache fields are accounting breakdowns aligned with the backend's
cost model). The engine tracks richer fields (reasoning, tool-use,
per-TTL splits); they stay engine-internal and never reach the wire.

Session stats (whatever surface carries them — today the session
summary surface, later a `stats` command) are **cumulative over the
whole session file**: every committed assistant turn on every branch
(abandoned spend is still spend) plus every `discarded` attempt (a
hook-vetoed or defective turn retried — the tokens were spent, so the
log bills them; flag 22). Stats never roll back on a checkout or
rewind; the register, not the branch, owns attribution.

## 7. Replay and checkout: how transcript state moves

**Startup replay.** A resumed boot replays automatically (owner
ruling 2026-09-25): right after the startup announcements, the
session's `model_selected` (§6 — absent when the session has no
selection), then `replay_begin { total }` → the
active branch's nodes as finalized events in branch order
(`user_message` per user node; per assistant node: `turn_started`,
full-text deltas, its `tool_call`s and `tool_result`s,
`completion_call`, `turn_committed`) → `replay_end`. On request, any
time: `open_session` of an already-open session re-replays it. Branch
siblings are excluded by construction; ids are the log's ids, identical
to what a live consumer of the same history saw; no `model_selected`
ever appears inside the brackets (state is announced live, not
reconstructed). One honesty note:
the chain may contain **synthesized tool results** (the backend repairs
a tool batch interrupted by a crash or abort — the model context needs
the roundtrip closed).

**Switching sessions.** Send `open_session { id }`. The full-re-render
rule (ruled; pi-proven): clear your view of the target session
optimistically, then apply the pass that follows (`replay_begin` →
finalized events → `replay_end`, stamped with the id). It is the same
shape as startup replay — one transcript-rebuild path in your code,
and the seam a future streamed suffix replaces. Switching never waits
on the session you are leaving; if the opened session's own run is in
flight, its live streaming renders immediately and its pass (the
committed history) arrives at that run's terminal. Runs you switch
away from keep running backend-side; their events keep arriving on
their own stamp — keep reading, attribute, and re-replay when you
switch back.

**Checkout.** Send `checkout { session, entry_id }` any time. Idle: it
applies immediately. Running: it **aborts the run first** (ruled
2026-08 — the user rewinding has declared the run's continuation
obsolete; there is no "stop now" composition to remember, the command
is its own) and the checkout executes at the session's pause point.
The success sequence on that session's stream: `messages_discarded`
(only if messages were pending — see the watermark rule below), then
`run_aborted` (only if a run was in flight), then
`checked_out { entry_id, base_id: null }`, then the `model_selected`
announcement (idempotent — the rewind never moved the register; same
code path as every pass), then the replay brackets.

1. **Drop everything you hold for that session** (`base_id` is `null`
   — full re-render, the same rule as switching sessions) and apply
   the `replay_begin` … `replay_end` pass: the rewound chain
   through its **tip** (the tip may sit past `entry_id` by
   repair entries — the honesty note from startup replay).
2. The aborted run's own epilogue preceded the rewind: its
   `run_aborted` terminal lands first. Interrupted tool calls are
   repaired log-side (synthesized results close the dangling
   roundtrip) — you meet them **inside the replay pass**, not as
   events before it; the pass replaces whatever of the run entered
   history.

**What a checkout discards — the watermark rule.** A checkout
discards exactly the messages **submitted before it** (each carries a
born-early id; `messages_discarded` hands back the texts). Messages
you send *after* a checkout are input for the new branch: they stay
queued and run against the rewound chain. So you never need to
synchronize with the backend's pause point — but if you want a
message to be the new branch's first turn, sending it after you see
`checked_out` is the way to make that deterministic.

**When the discard happens: on receipt.** The still-pending messages—
exactly the ones `message_queued` announced that have not drained—
are cleared the moment the checkout is accepted, and handed back
immediately as drafts. Their fate is decided right there, not by the
finishing run's internal timing: a message you sent before the
checkout either already entered the conversation (you saw its
`user_message`— the rewind drops it with everything else after the
target) or it comes back as `messages_discarded`. Messages sent after
the checkout are input for the new branch: they queue normally and
run against the rewound chain. (One narrow race: an idle send
immediately followed by a checkout can still have its message grabbed
by the worker's batch— both outcomes leave it out of the new
branch, visibly.)

**Multiple checkouts.** Checkouts that pile up before the pause point
**collapse to the last one**— only it executes and emits
(`messages_discarded` for what was pending at its receive, one
`checked_out`, one pass); superseded checkouts emit nothing, not even
an error. Checkouts spaced across idle beats (one fully applies
before you send the next) execute one at a time. An unknown entry
errors on receipt— it never parks, so it is never superseded
either.

**Abort drops a pending checkout.** Abort is drop-all-pending-intent:
messages and any checkout still waiting for the pause point. No event
marks the discarded checkout— no `checked_out` will follow; treat
the abort as canceling it, and resend the checkout after the abort if
you still want the rewind.

**Replay vs. messages.** A pass never holds messages: they keep
flowing while a pass is parked, and at the session's beat the pass is
served **before** the next message batch— a read requested after a
message still answers ahead of it. A message's inclusion in a pass is
decided solely by whether it drained before the beat (drained → in
the pass; queued → it renders live right after `replay_end`).

**Valid cut points** (ruled). The atomic unit is the tool roundtrip:
an assistant turn and its complete result batch commit and rewind
together — you cannot cut in-between (commits are whole-batch, so a
file holding tool calls without their results is unrepresentable;
only the tail can tear mid-batch, and a detected tear fails the open
with a named error — there is no repair pass).
Checkout targets — and `base_id` values — are therefore
`user_message` entries and committed assistant turns. Side records
(`model_change`, checkout, abort) are not tree nodes: they carry no
entry id, so they can never be named as a target.

## 8. Interaction requests

One generic ask, v4-shipped: any backend asker — a tool gate
(permission), a tool body (ask-the-user tools), a hook — questions
the user through one frame pair, routed by id, payloads opaque to the
core (the core's interaction vocabulary is routing only). Concurrent
chains may hold several open requests at once; answer them in any
order.

```
← {"type":"interaction_request","stream":"019…","id":"019…","ui_type":"native:select_one",
   "payload":{"title":"Run command?","body":"rm -rf target",
     "options":[{"label":"Allow"},{"label":"Always allow"},{"label":"Deny"}],"free_text":true}}
→ {"type":"interaction_response","session":"019…","id":"019…",
   "payload":{"selected":["Deny"],"text":"never delete build dirs"}}
```

- `interaction_request { id, ui_type, payload }` — an event, stamped
  with the asking session's stream — which may be a session you have
  not seen announced (an extension's hidden child asking through its
  owner): render the card anyway; the stamp is attribution, not a
  promise the session is known. `id` is backend-minted (UUIDv7,
  born at acknowledgment); `ui_type` names the widget; `payload` is
  the asker's cargo.
- `interaction_response { session, id, payload }` — a command,
  session-addressed like every command. **Always an answer**: the
  frontend never expresses dismissal; that is backend-derived (see
  the closing rule).
- **`ui_type` namespaces.** `native:*` renders in every conforming
  frontend; `ext:<id>:*` types arrive with extensions. **Unknown
  types: report, don't swallow** — surface a notice, never fabricate
  an answer.
- **Templates** (`tabit-protocol::templates` owns the names and
  payload schemas; they are prebuilt asks, not core types). Three
  widgets cover the native surface: `native:select_one` and
  `native:select_any`, sharing the one `SelectAnswer` answer shape,
  and v29's `native:tree_select`, whose answer carries selected
  leaf/group range ids. The select pair also accepts an optional
  read-only `display` block (currently a `DisplayBlock::Tree` forest)
  shown with the question: it never contributes to the answer. The card
  is one cursor — ↑ from the first option enters the tree's last visible
  row, ↓ from its last row returns to the first option, ←/→ fold or walk
  the hierarchy, space folds a group, and enter in the tree returns to
  the choices. Folding is frontend-local (all groups start expanded
  unless the block's optional `collapsed` group-id list names them), and
  a malformed block — including a collapsed id that is not a group —
  rejects the card rather than being silently dropped. **Their request/answer payload schemas and
  the built-in askers that use them are TOOLS.md's** (the
  interaction-shapes half of the doc split — this section keeps the
  mechanics). Print mode renders trees in line-oriented form and accepts
  space-separated leaf/group range ids.
- A `free_text` answer is delivered to the model when present (a
  denial reason shapes the retry), not just logged.

**Closing rule:** a request settles exactly once — the first
`interaction_response` to arrive lands and every racing duplicate is a
logged no-op on the backend (send it, never block on the race); the
run terminals (`run_finished` / `run_aborted` / `run_failed`) close
every still-pending request. Every settle site also emits
`interaction_settled { id }` (v17) — fire-and-forget, id-only (the
answer itself is indirectly visible wherever its asker surfaces it,
the tool result typically). With one frontend the terminals sufficed
as the close signal; with more channels able to answer (co-frontends),
a card can die long before any terminal, and this event is how the
other holders learn to drop it. Requests never settle twice and never
replay; the durable record of an interaction is the tool result — the
answer or denial the model saw.

## 9. Invariants you may rely on

- **The message ledger.** Every `message_queued { id }` ends in
  exactly one of `user_message { entry_id: id }` or an entry in
  `messages_discarded` — never both, never neither, across abort,
  checkout, the prompt barrier, and run failure.
- **The turn ledger.** Every `turn_started { id }` ends in
  `turn_committed { id }`, or is discarded (`turn_retried { turn_id }`
  or a run terminal without commit). Discarded ids are never reused.
  Uncommitted turns never enter history: after abort or failure or
  restart, replay shows committed turns only.
- **One live turn at a time** per stream. Deltas arrive strictly in
  transcript order; a run's terminal arrives after all of its events.
- **Ids are backend-minted UUIDv7 strings.** You never generate ids;
  you learn them from events and replay anchors (`user_message`,
  `turn_started`, `turn_committed`, `tool_result.entry_id`).
  (`model_selected` carries no wire id yet.)
- **Ordering is total per stream.** One connection, one ordered
  stream; events of one session arrive in order, a run's terminal
  after all of its events. Events of *different* sessions interleave
  arbitrarily — attribute by stamp, never by position.
- **Idle/running is derivable**: running from the first `user_message`
  of a run until its terminal; idle otherwise. Startup (after
  `replay_end`) is idle. A queued-while-idle message keeps you idle
  until it drains.
- **Recovery is replay.** After a backend crash or restart, a
  resumed boot's automatic pass gives you the active chain with the
  same ids.
  Only pending messages are lost (they were never history — salvage as
  drafts before restarting if you want them); committed-but-unflushed
  entries can be lost to a force-stop (the write-behind window — model
  output, never user input; see §6's durability notes). Caveat: a
  fresh session's
  file materializes only at its **first user message** — if the
  backend died before any message drained, there is nothing on disk;
  restart falls back to a fresh session (a new id). Restarting with
  `--session`/`--continue` preserves the session's model (the file's
  last `model_change` wins over config defaults — your latest choice,
  even one recorded on a branch you later rewound away) — no need to
  re-pass `--model`.

## 10. Limits and non-features (honest list)

- **No consumer backpressure yet.** A slow reader grows backend memory
  up to an arbitrarily high tripwire cap (breach = a runaway producer
  bug; the backend dies loudly). Keep reading. No line-size limits
  either way.
- **No replay pagination.** The whole active chain arrives per pass,
  however large. Cursors are a future addition.
- **No unload or residency limits.** Opened sessions stay loaded for
  the process's life (lazy loading bounds *startup*; LRU unload is
  deferred). The model and provider catalogs are the
  `models_available`/`providers_available` boot announcements (§6)
  — config-derived, still no pull-command, with an
  in-band re-announcement arriving when login/logout land. World
  changes beyond auth (new extensions, skills, providers) ride the
  respawn-reload recipe (see the Reload section above §4) — there is
  no in-process world reload.
  `sessions_available` is announced once at startup,
  sessions created in-band announce themselves (`session_opened`),
  and sessions appearing on disk from elsewhere need a restart
  (`tabit-core --list`, a human table, exists for CLI inspection).
- **Event timestamps: the brackets carry them (v10).** `turn_started`/
  `turn_committed` and the run terminals carry Unix-ms stamps (§6);
  other events carry none — entries keep their wall-clock times in the
  session file (§10).
- **One consumer.** Events go to the single connected frontend; no
  fan-out, no second attach.

## 11. Open questions (known and unsettled)

1. **Backpressure.** What a stalled reader should experience — needed
   before long-running frontend use.
2. **The picker's "didn't take" signal.** A `model` switch that
   validated but failed to construct surfaces only as the next run's
   `run_failed` (§5) — whether a picker needs a distinct signal is
   unsettled.

Settled since the review: bad-flag exits stay
exit-1-with-stderr-no-frames while session startup failures reject
with plain-reason frames (§3.1 — the death-classification pin); cut points follow the roundtrip-unit rule
(§7); synthesized tool results carry no marker (§7); all
non-terminal conditions ride the `notice` carrier (§6).
Model discovery is config-derived, announced at boot and re-announced
when the world changes (`models_available`, §6); `--model` refs resolve at startup and no
discovery pull-command is shipped. The write-behind log with its prompt
barrier shipped (§6).

## Changelog

Every `PROTOCOL_VERSION` bump or frontend-observable change (wire
or behavior) gets an entry here in the same commit. (History before
v19 rode the deleted GUI's CHANGELOG.md — git history holds it.)

- **v29 (2026-12)** — native tree selection (§8): `native:tree_select`
  carries an ordered forest of tagged leaf/group nodes with optional
  detail on the card and every node. Selection entries name leaf or
  group ids; a group id is a compressed range selecting every
  descendant leaf, not an independently selectable group. Multiple
  roots are legal, duplicate/overlapping ranges are idempotent, and
  answers use the same range vocabulary. Frontends derive group
  tri-state and may compress fully selected groups in answers. Extension
  modification authorization uses this card for its ask subset, with all
  ask paths initially selected and per-path allow/deny outcomes.
- **v28 (2026-11)** — message provenance and weak child input (§4/§5):
  `message` gains required `origin` (`human` / `agent` /
  `system_reminder`). Root input and parent-agent input to children stay
  strong; human and system-reminder input to children is weak. Active
  runs drain both. At idle, only strong input opens a run; an all-weak
  batch returns through `messages_discarded`. This keeps user steering
  of ongoing subagent runs while preventing independent user-owned child
  runs and their pool/result-correlation ambiguity. Provenance is not
  persisted by this version and does not alter the provider role.
- **v27 (2026-11)** — the notice model (§6): `error { kind, message,
  pending? }` retires for `notice { id, level, text }` +
  `notice_cleared { id }`. The producer owns severity and lifetime:
  `error` pins until the producer's `notice_cleared` (a condition);
  `info`/`warn` are transient (the frontend ages them on its own turn
  clock). The zero-config teaching note becomes the pinned
  `model.unusable` condition (cleared by the world-refresh act);
  persistence's degrade/recover pair becomes `persist.degraded` +
  clear. The transcript is conversation; notices dock. Fatal startup
  failures ride `notice { id: "startup", level: "error" }`.
- **v26 (2026-10)** — the catalog channel's boot status (PROVIDERS.md):
      the transient `catalog_status { state: "checking" }` control frame
      when a network check is in flight (emitted only then — a TTL-fresh
      boot is silent and instant), and `providers_available.catalog
      { state, version? }` carrying the resolved outcome (`disabled` /
      `cached` / `fresh` / `updated` / `pending` / `offline`). The boot
      bounded-waits on the check, so `updated` means THIS boot's catalog
      is the new one.
    - **v23 (2026-10)** — `session_closed { id }`: the child-death
  announcement (§6). The last frame on a dead child session's
  stream, exactly once, synthesized by the spawner-side wire at the
  pipe's EOF — birth is self-announced (`session_opened`), death is
  vouched. The cascade is backend-side: a dying child closes every
  session whose frames crossed its pipe, descendants included, so a
  frontend discards exactly the sessions it receives closes for —
  no tree inference. User-facing sessions never close (their death
  is the process's, §3); run completion is not death (a parked
  subagent emits nothing until its process exits).
- **v19 (2026-09)** — the report model: the backend's first line is
  its self-report (`report { protocol_version }`); the spawner is
  the version check and owns the kill; client lines are bare
  commands from the first line; startup failures are the report,
  one unstamped `notice { id: "startup", level: "error" }`, and a nonzero exit;
  replay is default-on for resumed boots (`replay_begin { total }`
  … `replay_end`), on request via `open_session` of an open
  session.
- **v20 (2026-09)** — `skills_available` is session-level: stamped
  with the session's stream, announced per session as it becomes
  visible (was: one unstamped backend-level catalog at startup).
  Frontends fold skills state per stream; a child's catalog no
  longer touches another session's list.
- **v21 (2026-10)** — `models_available`: the backend-level,
  unstamped boot announcement of the usable model catalog (§6) —
  every provider with a resolvable key or `keyless = true`, its
  models carrying the facts config states (context window, max
  tokens, cost, reasoning, input modalities, the thinking dial's
  ordered names). **Always emitted, even empty**: `providers: []`
  means no usable models at this backend (a setup state, not a
  silent absence), and the frame's absence now means "protocol older
  than v21", never "no models". Amended 2026-10 (the first-run
  ruling reversal): **zero config boots** — a backend with no
  `providers.toml` or no usable model no longer dies at startup;
  no
  `model_selected` is announced until the first `model` command lands
  one, and a selection-less run fails at open with
  `run_failed { kind: "model" }` (§3.1, §6). Amended again 2026-10
  (still v21): the **`login`/`logout` backend-level commands** (§5) —
  the surgical auth.toml write plus the world refresh (every open
  session's next run open builds against the new world; an in-flight
  run keeps its bound agent; the re-announced catalog is the ack) —
  the catalog's **`missing_keys`** half (the login widget's targets),
  and the **`auth.failed` notice** (§6).
- **v22 (2026-10)** — `providers_available`: the backend-level,
  unstamped, **unconditional** announcement of every configured
  provider with its winning key source — `auth` is
  `"stored" | "env" | "keyless" | "none"`, the resolution order's
  winner (a stored auth.toml key beats the `api_key_env` variable,
  which beats the `keyless = true` fallback declaration; a keyless
  provider WITH a stored key reports `stored` — the explicit act
  wins). Emitted at boot right after `models_available` and
  re-announced with it on every world change (one act, both frames,
  last-wins fold). Absence of the frame means protocol older than
  v22, never "no providers"; `providers: []` is the no-config state.
  Consumer law: login targets `auth: "none"`, logout is offered on
  `auth: "stored"`, `env` is display-only (the app cannot unset a
  persistent environment variable). **Breaking:**
  `models_available.missing_keys` is **removed** — the picker
  catalog is usable-only, and the first-run predicate re-derives
  from `providers_available` (§3.2): empty means no config at all
  (write providers.toml, restart); `auth: "none"` entries mean
  `login` fixes it in-app.
- **2026-09 (no bump — checkout execution semantics)** — a
  `checkout` target inside an open tool roundtrip (the assistant's
  tool-call entry, or a mid-batch result) resolves **forward** to the
  first closed position — the batch's last tool result — instead of
  failing; `checked_out.entry_id` reports the landing, which may
  differ from the ask. The unknown-entry immediate error is
  unchanged (§5).
- **2026-09 (no bump — message-text semantics, no wire shape)** —
  manual skill invocation: a message may carry the invocation tag
  `<skill name="…"/>`; the backend expands at the message door,
  appending each resolvable tag's skill body after the message (the
  `skill` tool's result format, frontmatter stripped; tags stay in
  place as anchors). Unresolvable tags pass through untouched —
  messages are never rejected for them. No arguments; the bare
  leading `/name` shorthand is not recognized. See §5.
- **2026-10 (no bump — message-text semantics, no wire shape)** —
  attachments: a message may carry the attachment tag
  `<attachment path="…"/>`; the backend expands at the message door
  (after the skill expansion), appending per resolvable tag, in tag
  order, the file's basename as a label and the image as a base64
  content part — raster only (PNG/JPEG/GIF/WebP, sniffed, never the
  extension), downscaled at the door (long edge ≤ 1568px, ≤ 5 MB).
  Unresolvable tags pass through untouched. The wire carries none of
  it: `user_message` events join the text parts (tags + labels), the
  log and the model's request carry the parts. See §5. **The
  first-part law:** door expansion (skills, attachments) only ever
  appends parts — part[0] IS the authored text, structurally — and
  `message_queued`/`messages_discarded` hand back that authored text
  (tags intact, no expansion), so a salvaged draft re-sent re-expands
  exactly once.
- **2026-10 (no bump — contract clarifications)** — the zero-config
  fix paths split on the catalog predicate a first-run flow branches
  on (§3.1): both `providers` and `missing_keys` empty means no
  config at all — write providers.toml and restart (`login` has
  nothing to validate against); `missing_keys` non-empty means
  config exists but nothing is usable — `login` fixes it in-app.
  The two backend teaching messages (the boot's selection note, the
  selection-less run-open failure) now follow the same predicate.
  Plus wording repairs: `models_available`'s re-announcement (§11),
  the already-usable-via-`api_key_env` login case and the resolve
  order (§5), the current-selection-outside-the-catalog rendering
  rule (§6, `model_changed`), the `model` command's
  existence-only validation and the picker rule (§5), the boot
  sequence's selection notes and `model_changed` (§3.1, the
  getting-started walkthrough), and the catalogs' plural (§2, §6).
- **2026-10 (no bump — login validation)** — `login` rejects an
  empty/whitespace `api_key` with a `notice { id: "auth.failed" }` instead
  of storing it (a stored empty key only surfaced later as a
  provider 401, off the teaching path). §5.
