//! The session facade: owns the entry log, the model selection, and the
//! outer loop's policy, and consumes the tabit-engine item stream as its
//! driver.
//!
//! User messages enter through one door — the run-agnostic mailbox
//! ([`Session::submit`]) — and are drained by [`Session::pump`]: as the
//! next run's initial prompt, or — while a run is in flight — as a steer
//! injected at the next turn boundary. Because the mailbox outlives runs,
//! a message submitted at any instant has a closed ledger: it drains or
//! is returned by abort, checkout, stop, or all-weak idle admission.
//! Each pump iteration is one outer loop: the user
//! message commits through the prompt barrier, the tabit-engine engine runs
//! the turns (a recorder hook stages each completed turn; the roundtrip
//! commits atomically when the item stream closes it), and the item
//! stream is folded into the serializable event list a frontend
//! consumes. The recorder's resident state — the conversation tree, the
//! head, the incrementally folded context — is the in-session truth; the
//! file is its write-behind mirror and the handoff between processes,
//! parsed once at load and never re-read mid-session. Permissions and
//! extensions later plug into this same seam.
//!
//! Split by concern: [`builder`] (construction — fresh `create` and log
//! `resume`), [`mailbox`] (the message queue, its handles, the engine's
//! steering view), [`run`] (the outer loop — pump, drive, conclude, the
//! item-to-event fold), [`rewind`] (chain checkouts), [`selection`] (the
//! model register and its write path), [`persist`] (write-behind
//! durability: the cleanliness verdict and notices), [`assemble`] (agent
//! construction and the session's own assembly), [`wire`] (protocol-shape
//! translations).

pub(crate) mod assemble;
mod builder;
mod compaction_doors;
mod mailbox;
mod persist;
mod rewind;
mod run;
mod selection;
pub(crate) mod wire;
mod world;

pub use builder::{ModelFactory, SessionBuilder};
pub(crate) use mailbox::SessionLineage;
pub use mailbox::{AbortHandle, MailboxHandle};
pub use rewind::RewindSummary;
pub use run::{RunOutcome, RunSummary};
pub(crate) use selection::{ModelProbe, ModelRegister};
pub(crate) use wire::{
    authored_text, result_details, result_text, user_message_event, wire_status,
};
// The joined fold's only consumers outside wire.rs are the tests (the
// door's scans read `authored_text`; events ride `user_message_event`).
#[cfg(test)]
pub(crate) use wire::joined_user_text;
pub(crate) use world::SharedWorld;

use crate::context_manager::ContextManager;
use crate::interaction::InteractionHub;
use crate::notice::NoticeSlot;
use crate::stats::{ModelStats, SessionStats, UsageLedger};
use mailbox::Mailbox;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tabit_engine::completion::Message;
use tabit_engine::tool::DynamicTool;
use tabit_protocol::{ModelSelection, SessionEvent};
use tokio_util::sync::CancellationToken;

/// Default model-call budget for one outer loop — the main session's
/// and every subagent child's alike (one constant, no separate child
/// budget). Set beyond any legitimate run (pi's reference loop caps
/// nothing); if a run ever needs unlimited, `usize::MAX` is the value
/// — no option plumbing.
pub const DEFAULT_MAX_TURNS: usize = 1000;

/// How many of a turn's tool chains run at once (ENGINE.md's tool
/// phase: chains are independent and bounded). Named and visible —
/// a config surface arrives with the settings story.
pub const TOOL_CONCURRENCY: usize = 4;

/// A persistent, resumable conversation.
pub struct Session {
    /// The model world — config, factory, and the derived agent
    /// cache behind one shared cell ([`world`] module): the
    /// host-level world refresh (login/logout, config reload when it
    /// lands) is a state write at receive, any-thread, and readers
    /// lock-clone-release. The agent cache is a derived cache of
    /// (world, selection), never a second truth: **lazily built** at
    /// run open (a selection-less session has none to build; a
    /// selection that cannot construct here must not kill the boot —
    /// its failure is the run-open `run_failed { kind: model }`),
    /// freshness-checked at the single point of use against the
    /// selection, and cleared by the refresh.
    world: SharedWorld,
    /// The active model selection — a **shared cell, not worker
    /// state**, and **optional** (the zero-config boot: a session can
    /// be selection-less until a `model` command lands one): the
    /// endpoint writes it at receive through the [`ModelRegister`]
    /// (record + swap, one operation, any thread), and every reader
    /// derives — run open's agent derivation ([`Self::ensure_agent`]),
    /// announcements. The lazy-agent rule makes any-writer safe: the
    /// reader checks freshness, it does not trust writers to rebuild.
    selection: Arc<Mutex<Option<ModelSelection>>>,
    preamble: Option<String>,
    tools: Vec<DynamicTool>,
    max_turns: usize,
    /// The assembly's mounted hook stack (see
    /// [`SessionBuilder::hooks`]); added to every run.
    run_hooks: Option<tabit_engine::agent::HookStack>,
    /// The composition's write-path policy, used by the extension host
    /// service. Direct tool gates remain in `run_hooks` above.
    write_policy: Option<Arc<dyn tabit_engine::tool::services::WritePolicyResolver>>,
    /// The conversation's source of truth (tabit-log): owned here,
    /// forever — the engine never holds it; the handler folds at the
    /// item arms (steer drained → fold, batch settled → fold_all,
    /// final committed → fold), and the receive-time probes read it
    /// through the same cell (the shared handle below).
    conversation: Arc<std::sync::RwLock<ContextManager>>,
    /// The shared write buffer: the session's own handle for side
    /// records (the manager holds its clone; the writer lives behind
    /// it).
    buffer: crate::writer::SharedBuffer,
    /// The receive-time view of the conversation (checkout validation
    /// at receive): reads through a lock so a racing checkout sees the
    /// live tree even mid-run — the probes never mutate.
    shared_conversation: SharedConversation,
    /// The persist-state notice sink (flag 8's degraded/recovered
    /// events), attached by the worker at spawn.
    persist_notices: Arc<NoticeSlot>,
    /// The cumulative usage ledger — seeded from the file's usage
    /// facts at load, grown live by the run's completions AND by
    /// extension `model_prompt` calls (the host-service capability
    /// holds the same cell). Shared interior mutability so the
    /// extension lane can bill mid-run while the actor owns `&mut
    /// self`; stats read a locked clone.
    ledger: std::sync::Arc<std::sync::Mutex<crate::stats::UsageLedger>>,
    /// Per-run cancellation token, refreshed by every outer loop; the
    /// abort handle cancels whatever run is current.
    abort: std::sync::Arc<std::sync::Mutex<CancellationToken>>,
    /// The run-agnostic message mailbox: the one door user messages enter
    /// (see [`Session::submit`]); drained by [`Session::pump`] and by the
    /// engine's turn-boundary steering.
    mailbox: Mailbox,
    /// The session file, when the session is file-backed. `None` for
    /// an **ephemeral** session ([`SessionBuilder::ephemeral`]): it
    /// lives in memory only (a `NullBuffer` underneath — everything
    /// folds and grows; nothing persists), so there is nothing to
    /// resume, replay, or list. The subagent scratch child.
    path: Option<PathBuf>,
    /// The working directory this session runs in — the process cwd at
    /// assembly (owner ruling 2026-09-27: the header records no cwd; a
    /// resumed session adopts the caller's world, so a moved project
    /// resumes where it now lives) — mounted into every run's tool
    /// context as [`SessionCwd`](tabit_engine::tool::SessionCwd) so
    /// relative tool paths and spawned commands resolve against it (a
    /// child scopes elsewhere by being its own process, spawned with
    /// its own cwd).
    cwd: PathBuf,
    id: String,
    /// Whether this session continues an existing chain (`resume`) or
    /// started fresh (`create`) — reported in the handshake so a
    /// frontend that asked to resume can note a silent fresh start.
    resumed: bool,
    /// The interaction hub, attached by the session worker when it takes
    /// ownership (the hub needs the worker's event channel, which does
    /// not exist until spawn). `None` for direct [`Session`] consumers:
    /// the permission gate fails closed and ask-the-user tools report
    /// no frontend, in-band.
    interaction: Option<InteractionHub>,
    /// Subagent support, when the assembly mounted it
    /// ([`SessionBuilder::subagents`]): the process-wide parts; the
    /// per-run capability is minted at run open.
    subagent_parts: Option<Arc<crate::subagent::SubagentParts>>,
    /// The session's kept-alive subagent children (the `subagent`
    /// tool parks its completed children, the `followup` tool
    /// addresses them by id): always minted, aged at every parent
    /// turn boundary — an empty pool costs nothing. Session-scoped,
    /// never process-wide: one backend hosts many sessions and their
    /// children must not mix.
    subagent_pool: Arc<crate::subagent_pool::SubagentPool>,
    /// The skills catalog, when the assembly mounted it
    /// ([`SessionBuilder::skills`]): ONE DISCOVERY PER SESSION (the
    /// session-level catalog ruling, 2026-09 — the ladder runs over
    /// the session's own cwd at build, the extension contribution
    /// folded in process-level), inserted as typed tool context at
    /// run open for the `skill` tool and announced as the session
    /// becomes visible.
    skills: Option<Arc<crate::skills::Skills>>,
    /// The frontend channel's weak, pre-stamped handle for module-level
    /// emissions — anything a session subsystem emits outside a run's
    /// item fold (subagent child-event forwarding, the compaction
    /// bracket). Attached by the worker at spawn — the same attach-once
    /// discipline the notice slots keep; a dead tap means nobody is
    /// left to tell.
    event_tap: Arc<crate::notice::NoticeSlot>,
    /// The compaction box's session state (the window the wall taught,
    /// the last completion's usage) — the pass logic lives in
    /// [`crate::compaction`], the doors call into it. Shared with the
    /// pre-request leaf (an `Arc`: the leaf is minted at run open and
    /// lives inside the engine's stream).
    compaction: std::sync::Arc<crate::compaction::Compaction>,
}

/// The receive-time view of the conversation (checkout validation at
/// receive): a locked read over the session's manager — the probes
/// never mutate, and the read is the live tree even mid-run. Weak by
/// rule (2026-10, the single-writer claim): the endpoint's Worker
/// holds a probe past the worker task's wind-down (the workers map
/// and the node's channel closures never drop it), and the manager
/// owns a strong clone of the write buffer — a strong probe would
/// keep the session-file claim alive past the session's death. A
/// probe against a dead session answers "no": the worker is gone, so
/// no checkout can be served anyway.
#[derive(Clone)]
pub(crate) struct SharedConversation {
    conversation: std::sync::Weak<std::sync::RwLock<ContextManager>>,
}

impl SharedConversation {
    /// Whether `id` names a node in the tree (any branch) — the
    /// receive-time checkout validation.
    pub(crate) fn contains(&self, id: &str) -> bool {
        let Some(conversation) = self.conversation.upgrade() else {
            return false;
        };
        crate::lock::read(&conversation).contains(id)
    }
}

impl Session {
    /// The read-only conversation probe (checkout validation at
    /// receive time — see [`SharedConversation`]).
    pub(crate) fn entry_id_probe(&self) -> SharedConversation {
        self.shared_conversation.clone()
    }

    /// Attach the interaction hub. Called once by the session worker
    /// ([`crate::endpoint::spawn_worker`]) when it takes
    /// ownership — the hub is built over the worker's event channel,
    /// which exists only there.
    pub fn attach_interaction(&mut self, hub: InteractionHub) {
        self.interaction = Some(hub);
    }

    /// Attach the frontend channel module-level emissions forward
    /// through (subagent child events, the compaction bracket). Called
    /// once by the session worker at spawn — a sink over the session's
    /// channel, stamped with the session's stream.
    pub fn attach_event_tap(&mut self, sink: crate::notice::NoticeSink) {
        let _ = self.event_tap.set(sink);
    }

    /// The session id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The session file, when file-backed; `None` for an ephemeral
    /// session (nothing to resume or list).
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The session's skills catalog as its wire snapshot (empty
    /// when the assembly mounted none) — the session-level catalog
    /// ruling: each session's `skills_available` carries its own
    /// stamp and its own discovery, announced as the session becomes
    /// visible.
    pub(crate) fn skills_available(&self) -> Vec<tabit_protocol::AvailableSkill> {
        self.skills
            .as_ref()
            .map(|s| s.available())
            .unwrap_or_default()
    }

    /// The path as the wire carries it — the empty string for an
    /// ephemeral session (a frontend treats empty as "no file"; the
    /// v5 changelog states it).
    pub(crate) fn wire_path(&self) -> String {
        self.path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    }

    /// The working directory this session runs in.
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Whether this session continues an existing chain or started
    /// fresh. A frontend that asked to resume (`--continue`) reports a
    /// silent fresh start from this (the pinned startup contract: an
    /// empty store is not an error).
    pub fn resumed(&self) -> bool {
        self.resumed
    }

    /// The projected model-visible context (what the next outer loop
    /// sees) — the derived view, folded per call.
    pub fn context(&self) -> Vec<Message> {
        crate::lock::read(&self.conversation).messages()
    }

    /// Usage and cost totals — the cumulative ledger as loaded and
    /// lived: dollars are the recorded invoice facts (stamped at
    /// commit, the ruling — a later rate change never rewrites them),
    /// never re-derived from the config's current rates.
    pub fn stats(&self) -> SessionStats {
        let ledger: UsageLedger = tabit_log::lock::lock(&self.ledger).clone();
        let mut stats = SessionStats::default();
        for model_usage in ledger.per_model() {
            stats.per_model.push(ModelStats {
                provider: model_usage.provider.clone(),
                model: model_usage.model.clone(),
                thinking_level: model_usage.thinking_level.clone(),
                usage: model_usage.usage,
                cost: model_usage.cost,
            });
        }
        stats.extension_usage = ledger.extension_usage().clone();
        stats.total_usage = ledger.total_usage();
        stats.total_cost = ledger.total_cost().unwrap_or(0.0);
        stats
    }

    /// The replay pass: the active branch (the
    /// temporary path container, materialized on demand) projected into
    /// finalized live events — the same shapes a live run produces,
    /// ids verbatim from the tree, so a frontend renders history and
    /// live turns with one set of arms. A checkout re-renders over a
    /// different branch through the same door.
    pub fn replay_events(&self) -> Vec<SessionEvent> {
        crate::replay::project_events(&crate::lock::read(&self.conversation).active_branch())
    }
}
