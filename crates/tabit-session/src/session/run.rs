//! The outer loop: pump, one-run orchestration, the engine drive, and
//! the item-to-event fold — plus the run's report types and the event
//! fan-out every emission goes through.

use super::mailbox::SessionSteers;
use super::wire::{result_details, result_text, user_message_event, wire_status, wire_usage};
use super::{Session, TOOL_CONCURRENCY};
use crate::entry::{FileRecord, SideKind, SideRecord};
use crate::error::SessionError;
use crate::lock::lock;
use futures::StreamExt;
use std::sync::Arc;
use tabit_engine::agent::{Agent, MultiTurnStreamItem, StreamingError};
use tabit_engine::completion::Message;
use tabit_engine::streaming::{StreamedUserContent, StreamingChat};
use tabit_protocol::SessionEvent;
use tokio_util::sync::CancellationToken;

/// How an outer loop ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// The run produced a final response.
    Completed,
    /// The user aborted the run mid-flight; `output` holds whatever
    /// assistant text had arrived.
    Aborted,
    /// The run failed (provider error, or a persistence failure after a
    /// completed response — `RunFailed` events carry the messages).
    Failed,
}

/// One outer loop's outcome and artifacts.
#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    /// How the run ended.
    pub outcome: RunOutcome,
    /// The final assistant text.
    pub output: String,
    /// Everything the run emitted, in order.
    pub events: Vec<SessionEvent>,
}

impl Session {
    /// Run `prompt` through the mailbox and summarize everything that
    /// ran. Failures are loud in two places: the [`SessionEvent::RunFailed`]
    /// events and `outcome == RunOutcome::Failed` (there is no `Err`
    /// return — frontends and direct callers see the same stream).
    pub async fn prompt(&mut self, prompt: impl Into<Message>) -> RunSummary {
        self.prompt_with(prompt, &mut |_| {}).await
    }

    /// [`Session::prompt`] with a live observer: `on_event` receives each
    /// event as it is produced. The prompt enters the mailbox first, so
    /// anything submitted alongside it joins the same batch.
    pub async fn prompt_with(
        &mut self,
        prompt: impl Into<Message>,
        on_event: &mut (dyn FnMut(SessionEvent) + Send),
    ) -> RunSummary {
        self.mailbox
            .push(prompt.into(), tabit_protocol::MessageOrigin::Human);
        self.pump(on_event).await
    }

    /// Submit a user message to the mailbox. While an outer loop is in
    /// flight the message steers it (injected at the next turn boundary);
    /// otherwise [`Session::pump`] runs it as the next prompt. Always
    /// accepted — the mailbox is the one door every message enters, which
    /// is what makes "no message is ever lost" structural.
    pub fn submit(&self, text: impl Into<String>) {
        self.mailbox.push(
            Message::user(text.into()),
            tabit_protocol::MessageOrigin::Human,
        );
    }

    /// Drain the mailbox to quiescence and summarize. Every drain point
    /// takes everything queued at that instant: at idle entry the whole
    /// batch becomes one run's opening input; mid-run the engine drains
    /// the queue as steers at each turn boundary. A failed run emits
    /// [`SessionEvent::RunFailed`] and the next batch still runs; an
    /// aborted run **stops the pump** — the discard already happened at
    /// the abort site, and anything parked behind the run (a checkout)
    /// must execute at the pause point before a later message runs, so
    /// the pump returns and the caller's beat decides. A message that
    /// arrives after the abort queues normally; the beat's next pump
    /// serves it — same wire behavior, through the pause point. The
    /// drive loop for frontends ([`crate::SessionHost`]'s workers).
    pub async fn pump(&mut self, on_event: &mut (dyn FnMut(SessionEvent) + Send)) -> RunSummary {
        // A pump may drain at any instant from here to its end: submit
        // acknowledgments switch to `message_queued` (FRONTEND.md §5).
        self.mailbox.run_started();
        tracing::debug!("run: open");
        let mut total = RunSummary {
            outcome: RunOutcome::Completed,
            output: String::new(),
            events: Vec::new(),
        };
        loop {
            let continuing = self.mailbox.take_continue();
            let can_continue =
                continuing && !crate::lock::read(&self.conversation).messages().is_empty();
            match self.mailbox.admit_idle(can_continue) {
                super::mailbox::IdleAdmission::Empty if !can_continue => break,
                super::mailbox::IdleAdmission::Empty | super::mailbox::IdleAdmission::Run => {}
                super::mailbox::IdleAdmission::Reject(discarded) => {
                    self.mailbox.notice_discarded(discarded);
                    continue;
                }
            }
            // Strong admission leaves the queue intact: the engine's
            // first CONVERGE drains and folds the whole batch before the
            // first turn. An empty continue runs over existing history.
            let run = self.run_one(on_event).await;
            // The last terminal decides the outcome; events
            // accumulate across runs.
            total.output = run.output;
            total.events.extend(run.events);
            total.outcome = run.outcome;
            if matches!(run.outcome, RunOutcome::Aborted) {
                break;
            }
        }
        self.mailbox.run_ended();
        tracing::debug!(outcome = ?total.outcome, "run: closed");
        total
    }

    /// One outer loop for a drained batch: stage the input, drive the
    /// engine to completion, conclude the run. Exactly one terminal event
    /// comes out (`run_finished`/`run_aborted`/`run_failed`), plus a
    /// trailing `run_failed` when durability checks fail after a terminal.
    ///
    /// The phases are named methods so each concern changes in one place:
    /// input staging (the v2 prompt barrier lands in [`Self::stage_input`]),
    /// the agent-cache check ([`Self::ensure_agent`] — the point-of-use
    /// freshness rule; a selection that cannot construct fails the run
    /// here), request assembly ([`Self::open_run`] — where the UUIDv7
    /// turn-id mint is injected), the item fold ([`Self::drive`] — where
    /// announced turn ids stamp events; v2 replay reuses the same ids
    /// verbatim from the log), and the terminal/durability epilogue
    /// ([`Self::conclude`] — where the write-behind log lands;
    /// `messages_discarded` does not land here at all, the abort site
    /// emits it immediately through the mailbox's notice channel).
    async fn run_one(&mut self, on_event: &mut (dyn FnMut(SessionEvent) + Send)) -> RunSummary {
        // Run-scoped machinery: a fresh abort token for this loop; steers
        // arrive through the run-agnostic mailbox.
        let run_token = {
            let mut slot = lock(&self.abort);
            *slot = CancellationToken::new();
            slot.clone()
        };
        let mut sink = EventSink::new(on_event);
        // The run's bracket timestamps (v10): every terminal and turn
        // bracket stamps Unix ms; the run's start is captured once
        // here and threaded to the emission sites.
        let run_started_ms = crate::ids::now_unix_ms();
        // The degraded-buffer guard (flag 8's second amendment): retry
        // the buffered log before anything drains in — a still-refusing
        // flush blocks this start (the first failed drain ran in
        // memory; no run proceeds twice on it). An unborn session's
        // probe skips under the no-orphan gate: nothing was ever owed
        // to the disk, so there is nothing to recover — the trade the
        // gate buys (a fresh session's first turn runs against a full
        // disk and degrades at its own commit instead).
        let guard_outcome = crate::lock::lock(&self.buffer).enqueue(&[]);
        if let Err(error) = &guard_outcome {
            self.drain_persist_transitions();
            self.fail_before_engine(
                tabit_protocol::RunFailedKind::PERSIST,
                run_started_ms,
                format!(
                    "the session log is undrained and still refuses to flush: {error} \
                     — the message is kept; free the log and retry to answer it"
                ),
                &mut sink,
            );
            return RunSummary {
                outcome: RunOutcome::Failed,
                output: String::new(),
                events: sink.events,
            };
        }
        self.drain_persist_transitions();
        // The agent-cache check at run open — the single point of use.
        // A session with no selection at all (the zero-config boot) or
        // a selection that validates against config but cannot be
        // constructed in this environment (client build trouble, the
        // only residual class: config is immutable per process) fails
        // here, before any turn: the frontend sees the queued
        // `user_message`s (the failed open's drain acknowledges them)
        // then `run_failed` — the same shape a provider stream error
        // takes.
        let (agent, selection) = match self.ensure_agent() {
            Ok(pair) => pair,
            Err(error) => {
                self.fail_before_engine(
                    tabit_protocol::RunFailedKind::MODEL,
                    run_started_ms,
                    format!(
                        "{error} — the message is kept; switch the model and retry to \
                         answer it"
                    ),
                    &mut sink,
                );
                return RunSummary {
                    outcome: RunOutcome::Failed,
                    output: String::new(),
                    events: sink.events,
                };
            }
        };
        // The run's turn-cost channel: the drive's CompletionCall arm
        // computes each call's dollars from the bound selection and
        // writes them here; the engine's turn commit takes the value
        // onto the durable entry — one computation, three sinks (the
        // ledger add, the completion_call event, the log entry).
        let turn_costs = tabit_engine::TurnCostSlot::default();
        let stream = self
            .open_run(&run_token, &agent, &selection, &turn_costs)
            .await;
        let mut driven = self
            .drive(
                stream,
                &run_token,
                &selection,
                run_started_ms,
                &turn_costs,
                &mut sink,
            )
            .await;
        driven = self.overflow_intercept(driven).await;
        let (outcome, output) = self.conclude(driven, run_started_ms, &mut sink);
        RunSummary {
            outcome,
            output,
            events: sink.events,
        }
    }

    /// The overflow intercept (ENGINE.md's compaction amendment): a
    /// typed context-overflow failure routes to the compaction box —
    /// with the window the error itself reported — before the
    /// terminal lands. A repaired context sets a continue intent: the
    /// failed turn folded nothing (the conversation still ends at the
    /// pre-failure roundtrip), so the pump's next run re-answers the
    /// same turn over the compacted context. An unrepairable one
    /// (cannot shrink, the empty prefix) leaves the failure standing
    /// and `run_failed` reports it.
    async fn overflow_intercept(&mut self, driven: DriveOutcome) -> DriveOutcome {
        if driven.aborted {
            return driven;
        }
        let Some(failure) = &driven.failure else {
            return driven;
        };
        let Some(overflow) = overflow_of(failure) else {
            return driven;
        };
        if self.compact_after_overflow(&overflow).await {
            // The retry is visible, not hidden: this run still fails
            // (its request was rejected), and the continue intent
            // starts the next run over the compacted context — the
            // compaction bracket in between explains why.
            self.mailbox.continue_run();
        }
        driven
    }

    /// A run that cannot start its engine: the queued batch is still
    /// acknowledged and recorded — the engine's opening drain (the
    /// first CONVERGE in `drive.rs` is the twin), run by the session
    /// because the engine cannot — then the failure. Without this a
    /// failed open would leave its batch queued and the pump would
    /// spin on it forever; with it the failure takes the same shape a
    /// provider error does: `user_message` events, then `run_failed`.
    /// The only other pre-drain failure (a zero turn budget) is
    /// rejected when the session is built.
    fn fail_before_engine(
        &mut self,
        kind: &'static str,
        started_at_ms: u64,
        message: String,
        sink: &mut EventSink<'_>,
    ) {
        for (id, queued) in self.mailbox.take_all() {
            // Commit first, then announce — the engine's CONVERGE idiom;
            // the helper is synchronous, so no suspension can interleave,
            // but one ordering lives in the codebase, not two.
            let event = user_message_event(id.clone(), &queued);
            crate::lock::write(&self.conversation).fold_with_id(queued, id);
            sink.emit(event);
        }
        if let Some(hub) = &self.interaction {
            hub.clear_pending();
        }
        sink.emit(SessionEvent::RunFailed {
            message,
            kind: kind.to_string(),
            started_at_ms,
            completed_at_ms: crate::ids::now_unix_ms(),
        });
    }

    /// Assemble the engine request for one run: the abort token and
    /// interaction capability in the tool context, the permission gate,
    /// and steering over the run-agnostic mailbox. `agent`/`selection`
    /// are the run-open snapshot pair [`Self::ensure_agent`] guaranteed
    /// — a mid-run register write reaches the next run's open, never
    /// this one. The conversation is the shared cell — the loop's
    /// folds ARE the durable commits; the session never folds.
    async fn open_run(
        &self,
        run_token: &CancellationToken,
        agent: &Arc<Agent>,
        selection: &tabit_protocol::ModelSelection,
        turn_costs: &tabit_engine::TurnCostSlot,
    ) -> tabit_engine::agent::StreamingResult {
        let mut tool_context = tabit_engine::tool::ToolContext::new();
        tool_context.insert(run_token.clone());
        tool_context.insert(tabit_engine::tool::SessionCwd(self.cwd.clone()));
        // The session identity, per run: process-level hook forwarders
        // (extension policies) read it per event to scope their state.
        tool_context.insert(tabit_engine::tool::SessionTag(self.id.as_str().into()));
        let interaction = self.interaction.as_ref().map(|hub| hub.capability());
        if let Some(interaction) = &interaction {
            tool_context.insert(interaction.clone());
        }
        // The host-service capability extension envelopes dispatch to:
        // `model_prompt`, billed through this session's ledger under
        // the caller's name, and `authorize_modifications`, backed by
        // the composition's write policy and this session's cwd.
        // Snapshotted at open like every per-run capability (the pair
        // under one lock — a world refresh must not tear it).
        let (world_config, world_factory) = self.world_snapshot();
        tool_context.insert(std::sync::Arc::new(
            crate::services::ExtensionServices::new(
                world_factory,
                world_config,
                selection.clone(),
                self.ledger.clone(),
                self.write_policy.clone(),
                self.cwd.clone(),
            )
            .with_interaction(interaction),
        )
            as std::sync::Arc<dyn tabit_engine::tool::services::HostServices>);
        // Subagent support, when mounted: the per-run capability is the
        // parts, the session's pool, plus THIS parent's identity,
        // snapshot at open (a mid-run model switch reaches the next
        // run's children).
        if let Some(parts) = &self.subagent_parts {
            tool_context.insert(std::sync::Arc::new(crate::subagent::SpawnContext::new(
                parts.clone(),
                self.subagent_pool.clone(),
                self.id.clone(),
                selection.clone(),
                self.cwd.clone(),
            )));
        }
        // The skills catalog (one discovery per process): the `skill`
        // tool's lookup table.
        if let Some(skills) = &self.skills {
            tool_context.insert(skills.clone());
        }
        // The cell IS the conversation (ENGINE.md, the unified
        // conversation): the run folds the session's one durable
        // manager, and the opening message — if any — arrives through
        // the steering drain at the loop's first convergence.
        let mut request = agent
            .stream_over(self.conversation.clone())
            .max_turns(self.max_turns)
            .tool_concurrency(TOOL_CONCURRENCY);
        if let Some(stack) = &self.run_hooks {
            request = request.add_hook(stack.clone());
        }
        request
            .steering(Arc::new(SessionSteers {
                mailbox: self.mailbox.clone(),
            }))
            // The pre-request door (ENGINE.md's compaction amendment):
            // an opaque leaf the engine awaits between DECIDE and
            // PREPARE; inside, the box may compact before the request
            // assembles. Ordering, not coordination — the drain at
            // CONVERGE and the history read at PREPARE sit either
            // side of it.
            .pre_request(self.pre_request_door(run_token, agent.clone(), selection.clone()))
            .turn_cost_slot(turn_costs.clone())
            .tool_context(tool_context)
            // Announced turn ids are entry ids (ENGINE.md behavior delta
            // 10): the engine mints from tabit's UUIDv7 source, so the id
            // a live `turn_started` carries is literally the id the
            // committed entry keeps in the log.
            .turn_id_source(Arc::new(crate::ids::new_entry_id) as tabit_engine::TurnIdSource)
            .await
    }

    /// Drive the engine stream to its end, folding every item into events
    /// and the durable log. Aborting the run token preempts the stream;
    /// returning drops it, which cancels in-flight tool futures (their drop
    /// guards kill process trees) — every closed roundtrip is already
    /// committed, and the interrupted one never lands (roundtrips are
    /// atomic): there is nothing dangling to repair.
    async fn drive(
        &mut self,
        mut stream: tabit_engine::agent::StreamingResult,
        run_token: &CancellationToken,
        selection: &tabit_protocol::ModelSelection,
        started_at_ms: u64,
        turn_costs: &tabit_engine::TurnCostSlot,
        sink: &mut EventSink<'_>,
    ) -> DriveOutcome {
        let mut driven = DriveOutcome {
            output: String::new(),
            aborted: false,
            failure: None,
        };
        // Tool names by correlation id: the result items carry the call's
        // internal id but not its name.
        let mut tool_names: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        // The announced id of the turn in flight: seeded by each
        // `TurnStarted`, stamps every turn-scoped event, and outlives the
        // turn's commit (its tool results arrive after `TurnCommitted`).
        let mut current_turn: Option<String> = None;
        loop {
            let item = tokio::select! {
                biased;
                _ = run_token.cancelled() => {
                    driven.aborted = true;
                    break;
                }
                item = stream.next() => match item {
                    Some(item) => item,
                    None => break,
                },
            };
            // Turn-scoped items require an announced turn; the engine
            // guarantees `TurnStarted` is the first item of every attempt
            // (ENGINE.md behavior delta 10), so arriving here without one
            // is an engine-contract violation — internal, fail loud.
            // Sanctioned crash: see the error doctrine in AGENTS.md.
            #[allow(clippy::expect_used)]
            let announce = |current: &Option<String>| {
                current
                    .clone()
                    .expect("turn-scoped stream item before any TurnStarted")
            };
            match item {
                Ok(MultiTurnStreamItem::TurnStarted { id }) => {
                    current_turn = Some(id.clone());
                    let started = crate::ids::now_unix_ms();
                    sink.emit(SessionEvent::TurnStarted {
                        id,
                        started_at_ms: started,
                    });
                    // The subagent pool ages here — the one turn
                    // boundary the session owns (session bookkeeping at
                    // an item arm, the ledger's CompletionCall billing
                    // the precedent). The previous turn's tools have
                    // all settled by now (the roundtrip boundary sits
                    // between turns), so "used this turn" is settled
                    // truth.
                    self.subagent_pool.turn_passed();
                }
                Ok(MultiTurnStreamItem::TurnCommitted { id, .. }) => {
                    // The engine's own fold is the durable commit; this
                    // is the announcement only (emission-only drive —
                    // the session never folds).
                    let completed = crate::ids::now_unix_ms();
                    sink.emit(SessionEvent::TurnCommitted {
                        id,
                        completed_at_ms: completed,
                    });
                }
                Ok(MultiTurnStreamItem::ModelTurnRetried { .. }) => {
                    let turn_id = announce(&current_turn);
                    // A defect-discarded attempt: nothing ever folded
                    // (the turn was an engine-local), so nothing to
                    // discard — the frontend drops its provisional
                    // output.
                    sink.emit(SessionEvent::TurnRetried { turn_id });
                }
                Ok(MultiTurnStreamItem::StreamUserItem(StreamedUserContent::ToolResult {
                    tool_result,
                    internal_call_id,
                    entry_id,
                })) => {
                    let turn_id = announce(&current_turn);
                    self.note_tool_result(
                        tool_result,
                        internal_call_id,
                        entry_id,
                        turn_id,
                        &mut tool_names,
                        sink,
                    );
                }
                Ok(MultiTurnStreamItem::FinalResponse(response)) => {
                    driven.output = response.output;
                    sink.emit(SessionEvent::RunFinished {
                        output: driven.output.clone(),
                        durable: self.buffer_is_clean(),
                        started_at_ms,
                        completed_at_ms: crate::ids::now_unix_ms(),
                    });
                }
                Ok(MultiTurnStreamItem::Steer { batch }) => {
                    // The whole batch is already committed (the fold and
                    // the yield share one poll); announce every pair in
                    // one synchronous loop — an abort cannot split it.
                    // The event text is the session's wire fold (text
                    // parts joined — a multi-part message, e.g. an
                    // expanded attachment, announces its text parts).
                    for (entry_id, message) in batch {
                        sink.emit(user_message_event(entry_id, &message));
                    }
                }
                Ok(MultiTurnStreamItem::CompletionCall(call)) => {
                    let turn_id = announce(&current_turn);
                    // The live ledger grows with the entries' own usage
                    // facts (the fold commits them — reload counts the
                    // same numbers; live adds only what is new).
                    {
                        // The one-number law: the dollars are computed
                        // ONCE, here at the spend point, from the run's
                        // BOUND selection (run open's snapshot — a
                        // mid-run `model` switch lands on the next run,
                        // so this run's usage and cost attribute to the
                        // model that produced them) — and the same
                        // value flows to all three sinks: the ledger
                        // add, the completion_call event, and the
                        // durable entry (the engine's turn commit takes
                        // it from the cost channel; this item always
                        // precedes that commit, and the consumer's
                        // processing resumes the stream). The log never
                        // computes — it records what the spend point
                        // computed.
                        // Dormant assumption (the config-reload
                        // follow-up, ROADMAP): the rate card is read
                        // LIVE from the world config. The
                        // bound-at-open invoice invariant holds today
                        // only because a world refresh (login/logout)
                        // swaps AUTH — the config Arc is shared, so
                        // this read cannot diverge from the run's
                        // bound world. A config reload swaps the
                        // config mid-run and breaks it: reload must
                        // snapshot the config into the run's bound
                        // pair (or re-derive the invariant) when it
                        // lands.
                        let cost =
                            crate::model::turn_cost(&self.world_config(), selection, &call.usage);
                        *crate::lock::lock(turn_costs) = cost;
                        tabit_log::lock::lock(&self.ledger).add(
                            &selection.provider,
                            &selection.model,
                            selection.thinking_level.as_deref(),
                            call.usage,
                            cost,
                        );
                        sink.emit(SessionEvent::CompletionCall {
                            turn_id: turn_id.clone(),
                            usage: wire_usage(&call.usage),
                            cost,
                        });
                    }
                    // A truncation-class finish reason is a warning, not a
                    // failure (ENGINE.md behavior delta 9): the flow
                    // continues untouched — steers drain into the next
                    // turn, the run may end normally.
                    if call.finish_reason == Some(tabit_providers::completion::FinishReason::Length)
                    {
                        sink.emit(SessionEvent::TurnTruncated { turn_id });
                    }
                }
                Ok(item) => {
                    let turn_id = announce(&current_turn);
                    if let Some(event) = stream_item_event(item, turn_id, &mut tool_names) {
                        sink.emit(event);
                    }
                }
                Err(StreamingError::Completion(error)) => {
                    driven.failure = Some(SessionError::Prompt(error.into()));
                    break;
                }
                Err(StreamingError::Prompt(error)) => {
                    driven.failure = Some(SessionError::Prompt(*error));
                    break;
                }
            }
        }
        driven
    }

    /// One executed tool call's result: staged into the open roundtrip
    /// (whose entry id rides the event — it commits, durably, when the
    /// roundtrip closes), and the event naming the tool through the
    /// correlation map its call populated. `content` is exactly the text
    /// the model saw; `status` is the execution's structured outcome.
    fn note_tool_result(
        &self,
        tool_result: tabit_providers::message::ToolResult,
        internal_call_id: String,
        entry_id: String,
        turn_id: String,
        tool_names: &mut std::collections::BTreeMap<String, String>,
        sink: &mut EventSink<'_>,
    ) {
        let content = result_text(&tool_result);
        let details = result_details(&tool_result);
        let status = wire_status(&tool_result.status);
        // The entry id rides the result item (born-early at settlement;
        // the fold_all at BatchResults reuses it, so live and replay
        // name the same node).
        sink.emit(SessionEvent::ToolResult {
            turn_id,
            entry_id,
            name: tool_names
                .get(&internal_call_id)
                .cloned()
                .unwrap_or_default(),
            internal_call_id,
            content,
            status,
            details,
        });
    }

    /// The run's epilogue: exactly one terminal (the fold already emitted
    /// `run_finished`; here `run_aborted` or `run_failed`), then the
    /// context re-derivation and durability checks that can follow a
    /// terminal with a trailing `run_failed`, then the retraction of
    /// any unanswered interaction — no asker survives the run (a racing
    /// response is then a total no-op).
    fn conclude(
        &mut self,
        driven: DriveOutcome,
        started_at_ms: u64,
        sink: &mut EventSink<'_>,
    ) -> (RunOutcome, String) {
        let DriveOutcome {
            output,
            aborted,
            failure,
        } = driven;
        self.drain_persist_transitions();
        // Nothing half-open carries across runs by construction: a
        // roundtrip folds only at BatchResults, so an aborted or
        // failed run simply never folded its in-flight turn (the
        // handler's staged local died with the drive loop).
        let mut outcome = RunOutcome::Completed;
        if aborted {
            if let Err(error) =
                crate::lock::lock(&self.buffer).enqueue(&[FileRecord::Side(SideRecord {
                    timestamp: crate::ids::now_rfc3339(),
                    kind: SideKind::Aborted,
                })])
            {
                tracing::warn!(%error, "aborted record failed to flush; queued for retry");
            }
            sink.emit(SessionEvent::RunAborted {
                output: output.clone(),
                started_at_ms,
                completed_at_ms: crate::ids::now_unix_ms(),
            });
            // The abort SITE (the command link, or the host's death
            // watcher, or a checkout) already discarded the
            // at-abort-time queue and said so immediately (flag 6);
            // messages arriving after the abort queue normally and
            // start the next run.
            outcome = RunOutcome::Aborted;
        } else if let Some(failure) = failure {
            sink.emit(SessionEvent::RunFailed {
                message: failure.to_string(),
                kind: run_failure_kind(&failure).to_string(),
                started_at_ms,
                completed_at_ms: crate::ids::now_unix_ms(),
            });
            outcome = RunOutcome::Failed;
        }
        if let Some(hub) = &self.interaction {
            hub.clear_pending();
        }
        (outcome, output)
    }
}

/// The `run_failed` kind for a drive failure: the provider stream
/// (the class every mid-run error is) or the engine residual.
fn run_failure_kind(failure: &SessionError) -> &'static str {
    match failure {
        SessionError::Prompt(_) => tabit_protocol::RunFailedKind::PROVIDER,
        _ => tabit_protocol::RunFailedKind::ENGINE,
    }
}

/// Map an engine failure's provider error to its typed overflow
/// classification, when it is one.
fn overflow_of(failure: &SessionError) -> Option<tabit_providers::completion::ContextOverflow> {
    let SessionError::Prompt(error) = failure else {
        return None;
    };
    match error {
        tabit_engine::completion::PromptError::CompletionError(inner) => {
            inner.as_context_overflow()
        }
        _ => None,
    }
}

/// The run-loop's event fan-out: every event reaches the live consumer and
/// the run's summary in one step, so no emission site can send without
/// recording (or the reverse).
struct EventSink<'a> {
    on_event: &'a mut (dyn FnMut(SessionEvent) + Send),
    events: Vec<SessionEvent>,
}

impl<'a> EventSink<'a> {
    fn new(on_event: &'a mut (dyn FnMut(SessionEvent) + Send)) -> Self {
        Self {
            on_event,
            events: Vec::new(),
        }
    }

    fn emit(&mut self, event: SessionEvent) {
        (self.on_event)(event.clone());
        self.events.push(event);
    }
}

/// What the drive loop learned before the stream ended: the run's final
/// output, and how the stream stopped (abort preemption, or the
/// provider failure that ended it).
struct DriveOutcome {
    output: String,
    aborted: bool,
    failure: Option<SessionError>,
}

/// Map an engine item to a session event; `None` means "not surfaced in
/// v1". Turn-scoped events carry the announced id of the turn in flight.
fn stream_item_event(
    item: MultiTurnStreamItem,
    turn_id: String,
    tool_names: &mut std::collections::BTreeMap<String, String>,
) -> Option<SessionEvent> {
    use tabit_engine::streaming::StreamedAssistantContent as A;
    match item {
        MultiTurnStreamItem::StreamAssistantItem(A::Text(text)) => Some(SessionEvent::TextDelta {
            turn_id,
            text: text.text,
        }),
        MultiTurnStreamItem::StreamAssistantItem(A::ReasoningDelta { id, reasoning }) => {
            Some(SessionEvent::ReasoningDelta {
                turn_id,
                id,
                reasoning,
            })
        }
        MultiTurnStreamItem::StreamAssistantItem(A::ToolCall {
            tool_call,
            internal_call_id,
        }) => {
            tool_names.insert(internal_call_id.clone(), tool_call.function.name.clone());
            Some(SessionEvent::ToolCall {
                turn_id,
                name: tool_call.function.name,
                call_id: tool_call.id,
                arguments: Some(tool_call.function.arguments.to_string()),
                internal_call_id,
            })
        }
        MultiTurnStreamItem::StreamAssistantItem(A::Unknown(item)) => {
            Some(SessionEvent::NativeItem { turn_id, item })
        }
        MultiTurnStreamItem::StreamAssistantItem(_) => None,
        MultiTurnStreamItem::ToolExecutionCommitted { .. } => None,
        MultiTurnStreamItem::StreamUserItem(_) => None,
        // `TurnStarted`/`TurnCommitted` are handled by explicit arms in
        // `drive` — they set and read the current-turn state.
        MultiTurnStreamItem::TurnStarted { .. } | MultiTurnStreamItem::TurnCommitted { .. } => None,
        // `CompletionCall` and `ModelTurnRetried` are handled by
        // explicit arms in `drive` — the usage tracking feeds the
        // discard record (flag 22).
        MultiTurnStreamItem::CompletionCall(_) | MultiTurnStreamItem::ModelTurnRetried { .. } => {
            None
        }
        MultiTurnStreamItem::FinalResponse(_) => None, // handled by the caller
        _ => None,
    }
}
