//! The run-agnostic message mailbox: the one door every user message
//! enters, the handles frontends hold, and the engine's steering view.

use super::Session;
use super::wire::authored_text;
use crate::lock::lock;
use crate::notice::{NoticeSink, NoticeSlot};
use tabit_engine::completion::Message;
use tabit_protocol::{MessageOrigin, SessionEvent};
use tokio_util::sync::CancellationToken;

/// Whether a message may open a run at idle. Strength is derived only
/// from session lineage and provenance; producers never declare it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MessageStrength {
    Strong,
    Weak,
}

/// The target session's lineage, attached by its host before commands
/// go live. Standalone and auxiliary host sessions are Root; only a
/// subprocess boot child is Child.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SessionLineage {
    #[default]
    Root,
    Child,
}

/// One atomic idle-admission decision. Strong batches stay in the queue
/// for the engine's existing opening drain; rejected weak batches come
/// out for the discard notice.
pub(super) enum IdleAdmission {
    Empty,
    Run,
    Reject(Vec<QueuedMessage>),
}

/// A queued user message with its born-early entry id:
/// minted at accept, announced by `message_queued` when a run is live,
/// carried into the log when the message drains, restated by
/// `user_message { entry_id }` — and handed back by `messages_discarded`
/// if a clear discards it first. One id, one closed ledger: every
/// `message_queued` id ends in exactly one `user_message` or
/// `messages_discarded`.
pub(crate) struct QueuedMessage {
    pub(crate) id: String,
    pub(crate) message: Message,
    strength: MessageStrength,
}

impl QueuedMessage {
    /// The authored text (part[0], tags intact — never the door's
    /// expansion): what `message_queued` and `messages_discarded`
    /// hand back. The salvaged draft carries no expansion, so
    /// re-sending re-expands exactly once.
    pub(crate) fn authored(&self) -> String {
        authored_text(&self.message)
    }
}

/// The run-agnostic message mailbox: the one door every user message
/// enters ([`Session::submit`], or an engine drain mid-run), emptied by
/// [`Session::pump`] — as the next run's initial prompt or, while a run
/// is in flight, as a steer injected at the next turn boundary. The
/// mailbox outlives runs, so every submission has a closed ledger: it
/// drains or is returned by abort, checkout, stop, or the atomic
/// all-weak idle admission (ENGINE.md).
#[derive(Clone, Default)]
pub(crate) struct Mailbox {
    queue: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<QueuedMessage>>>,
    /// Static session lineage used by the one strength classifier.
    lineage: SessionLineage,
    /// True while a pump may drain at any instant (a run is live): the
    /// gate for submit-time `message_queued` notices. Idle sends never
    /// queue — they drain immediately, so `user_message` is the
    /// acknowledgment.
    live: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// A parked continue intent (the `continue` command): the
    /// worker's beat takes it and starts a run over the existing
    /// conversation with no new message.
    continue_pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The submit-time notice sink, attached by the resident worker at
    /// spawn (see [`crate::notice`] for the channel discipline). Absent
    /// for direct [`Session`] consumers: no frontend, no notices.
    notices: std::sync::Arc<NoticeSlot>,
    /// The session's skills catalog, attached at assembly when skills
    /// were discovered — the receive-time invocation expansion's
    /// resolver (skills.rs: a message's `<skill name="..."/>` tags
    /// append their bodies here, at the one door every user message
    /// enters). Absent = no expansion, plain queuing.
    expander: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<crate::skills::Skills>>>,
    /// Wakes the resident worker when work arrives. One permit covers any
    /// number of pushes; the queue itself is the source of truth — the
    /// signal exists only so an empty queue can be waited on.
    work: std::sync::Arc<tokio::sync::Notify>,
}

impl Mailbox {
    /// Attach the submit-time notice sink (the resident worker, at
    /// spawn): a sink over the session's channel, stamped with the
    /// session's stream.
    pub(crate) fn attach_notices(&self, sink: NoticeSink) {
        let _ = self.notices.set(sink);
    }

    /// Attach the invocation expander's catalog (the assembly, when
    /// the session discovered skills).
    pub(crate) fn attach_expander(&self, skills: std::sync::Arc<crate::skills::Skills>) {
        let _ = self.expander.set(skills);
    }

    /// A pump began: submissions from here until [`Self::run_ended`] are
    /// acknowledged with `message_queued`.
    pub(crate) fn run_started(&self) {
        self.live.store(true, std::sync::atomic::Ordering::Release);
    }

    /// The pump ended: submits queue for the next run again.
    pub(crate) fn run_ended(&self) {
        self.live.store(false, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn push(&self, message: Message, origin: MessageOrigin) {
        // Receive-time expansion (FRONTEND.md's tags), before the id is
        // minted, so the steers, the events, and the log all carry the
        // one expanded message — what the model actually sees is what
        // replay shows. One door pass, the ruling's composition: skill
        // invocation first (text parts appended after the authored
        // text — the first-part law: expansion only appends, part[0]
        // IS the authored text), then attachment parts over the
        // expanded message (attachments.rs — pure file IO, no wiring).
        // Both scans read the authored first part only, so the
        // composition order affects the appended parts' ordering,
        // never what gets expanded.
        // A message without resolvable tags passes through untouched
        // (each expansion is the identity for it). The queued
        // acknowledgment hands back the AUTHORED text (part[0], tags
        // intact) — never the expansion.
        let message = match self.expander.get() {
            Some(skills) => crate::skills::expand_invocations(message, skills),
            None => message,
        };
        let message = crate::attachments::expand_attachments(message);
        let queued = QueuedMessage {
            id: crate::ids::new_entry_id(),
            message,
            strength: classify(self.lineage, origin),
        };
        tracing::debug!("mailbox: message queued");
        // The live snapshot races the pump's own start/end — both orders
        // resolve to a consistent ledger: a notice for a message that
        // drains immediately ends in `user_message` (the GUI drops the
        // pending row on it), and an un-noticed message drains as the
        // next prompt with `user_message` as its only acknowledgment.
        let live = self.live.load(std::sync::atomic::Ordering::Acquire);
        if live {
            self.notice_queued(queued.id.clone(), queued.authored());
        }
        lock(&self.queue).push_back(queued);
        self.work.notify_one();
    }

    /// Tell the frontend a live-run submission waits. A dead or absent
    /// channel is a no-op (the frontend is gone, or there never was one).
    /// `text` is the authored text (part[0], tags intact).
    fn notice_queued(&self, id: String, text: String) {
        if let Some(sink) = self.notices.get() {
            sink.emit(SessionEvent::MessageQueued { id, text });
        }
    }

    /// Whether anything is queued (the pump's run-or-idle check, the
    /// worker's beat).
    pub(crate) fn has_queued(&self) -> bool {
        !lock(&self.queue).is_empty()
    }

    /// Classify and, for an all-weak batch, drain under the same queue
    /// lock. A strong batch is left untouched for the engine's opening
    /// drain. `can_continue` is an independent run trigger, so weak
    /// messages join it just as they join a strong message.
    pub(super) fn admit_idle(&self, can_continue: bool) -> IdleAdmission {
        let mut queue = lock(&self.queue);
        if queue.is_empty() {
            return IdleAdmission::Empty;
        }
        if can_continue
            || queue
                .iter()
                .any(|queued| queued.strength == MessageStrength::Strong)
        {
            return IdleAdmission::Run;
        }
        IdleAdmission::Reject(queue.drain(..).collect())
    }

    /// Park a continue intent. Also the overflow intercept's retry
    /// signal (run.rs): a repaired context re-answers the turn.
    pub(crate) fn continue_run(&self) {
        self.continue_pending
            .store(true, std::sync::atomic::Ordering::Release);
        self.work.notify_one();
    }

    /// Whether a continue intent is parked (the actor's beat check).
    pub(crate) fn has_continue(&self) -> bool {
        self.continue_pending
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// The beat's take of a parked continue intent.
    pub(crate) fn take_continue(&self) -> bool {
        self.continue_pending
            .swap(false, std::sync::atomic::Ordering::Acquire)
    }

    /// Discard everything queued, returning the pairs (the caller emits
    /// `messages_discarded` where its event flow allows).
    pub(crate) fn clear(&self) -> Vec<QueuedMessage> {
        lock(&self.queue).drain(..).collect()
    }

    /// The one clear-and-tell: discard everything queued and emit
    /// `messages_discarded` immediately, through the same notice
    /// channel `message_queued` rides (the abort site and the checkout
    /// handler both — one emitter, one timing; a dead or absent channel
    /// is a no-op, the frontend is gone or there never was one). The
    /// pairs carry the AUTHORED text (part[0], tags intact — the
    /// salvaged draft holds no expansion; re-sending re-expands fresh).
    pub(crate) fn clear_noticing(&self) {
        self.notice_discarded(self.clear());
    }

    /// Return one already-drained batch through the session-scoped wire.
    /// The queue lock is never held while the sink runs.
    pub(super) fn notice_discarded(&self, discarded: Vec<QueuedMessage>) {
        if discarded.is_empty() {
            return;
        }
        if let Some(sink) = self.notices.get() {
            sink.emit(SessionEvent::MessagesDiscarded {
                messages: discarded
                    .into_iter()
                    .map(|queued| tabit_protocol::DiscardedMessage {
                        text: queued.authored(),
                        id: queued.id,
                    })
                    .collect(),
            });
        }
    }

    /// The one drain take: everything queued, as id-carrying pairs (the
    /// born-early ids minted at `message_queued`). The engine's loop
    /// drains this — opening batch and mid-run steers alike — and
    /// folds each under its id; the ids ride the `Steer` items back
    /// for the `user_message` events.
    pub(super) fn take_all(&self) -> Vec<(String, Message)> {
        lock(&self.queue)
            .drain(..)
            .map(|queued| (queued.id, queued.message))
            .collect()
    }

    /// The work signal the resident worker waits on. A push before the
    /// wait stores a permit, so no wakeup can be lost.
    pub(crate) fn work_signal(&self) -> &tokio::sync::Notify {
        &self.work
    }
}

/// The one strength policy. No producer override exists: root input and
/// parent-agent input may open runs; human/reminder input to a child may
/// only steer an active one.
fn classify(lineage: SessionLineage, origin: MessageOrigin) -> MessageStrength {
    match (lineage, origin) {
        (SessionLineage::Root, _) | (SessionLineage::Child, MessageOrigin::Agent) => {
            MessageStrength::Strong
        }
        (SessionLineage::Child, MessageOrigin::Human | MessageOrigin::SystemReminder) => {
            MessageStrength::Weak
        }
    }
}

/// Submit messages to the session's mailbox from anywhere — including
/// from inside a run's event callback, where the session itself is
/// borrowed. A cheap clone of the mailbox; see [`Session::submit`] for
/// the semantics (steers the run in flight, otherwise queues for the
/// next one).
#[derive(Clone)]
pub struct MailboxHandle {
    mailbox: Mailbox,
}

impl MailboxHandle {
    /// Queue direct human input. Always accepted at transport; idle
    /// admission decides whether it opens a run or is returned.
    pub fn submit(&self, text: impl Into<String>) {
        self.submit_with_origin(text, MessageOrigin::Human);
    }

    /// Queue input with explicit provenance for the mailbox's one
    /// lineage-based strength classifier.
    pub(crate) fn submit_with_origin(&self, text: impl Into<String>, origin: MessageOrigin) {
        self.mailbox.push(Message::user(text.into()), origin);
    }

    /// Park a continue intent: the worker's next beat starts a run
    /// over the existing conversation with no new message.
    pub(crate) fn continue_run(&self) {
        self.mailbox.continue_run();
    }

    /// Whether a continue intent is parked (the actor's beat check).
    pub(crate) fn has_continue(&self) -> bool {
        self.mailbox.has_continue()
    }

    /// Whether anything is queued (the actor's idle check).
    pub(crate) fn has_queued(&self) -> bool {
        self.mailbox.has_queued()
    }

    /// The work signal the resident worker waits on.
    pub(crate) fn work_signal(&self) -> &tokio::sync::Notify {
        self.mailbox.work_signal()
    }
}

/// Cancel the run currently in flight. Cheap to hold; cancelling when no
/// run is in flight does nothing.
#[derive(Clone)]
pub struct AbortHandle {
    token: std::sync::Arc<std::sync::Mutex<CancellationToken>>,
    mailbox: Mailbox,
}

impl AbortHandle {
    /// Abort the current run, if any, and discard what was queued at
    /// abort time — one semantic, one site: the
    /// discard notice is immediate, through the mailbox's notice
    /// channel; messages arriving after this queue normally and start
    /// the next run. Aborting while idle just discards the queue.
    pub fn abort(&self) {
        tracing::debug!("abort: token cancelled, queue discarded");
        lock(&self.token).cancel();
        self.mailbox.clear_noticing();
    }
}

/// The engine-side view of the mailbox: what an outer loop drains at
/// each convergence — the opening batch and mid-run steers alike (one
/// queue, one drain; ENGINE.md's not-pre-joined rule). The engine folds
/// what it drains under the born-early ids; the session never folds.
pub(super) struct SessionSteers {
    pub(super) mailbox: Mailbox,
}

impl tabit_engine::SteeringSource for SessionSteers {
    fn drain(&self) -> Vec<(String, Message)> {
        self.mailbox.take_all()
    }

    /// The post-tool stop's queue discard (ENGINE.md, stop semantics):
    /// the stop exits through the engine, the mailbox is the session's —
    /// this is the one clear-and-tell for it, same emitter and timing
    /// as abort's (flag 6).
    fn discard_pending(&self) {
        self.mailbox.clear_noticing();
    }
}

impl Session {
    /// Attach the host-declared lineage before the worker's command
    /// channel goes live. Standalone sessions start Root by construction.
    pub(crate) fn set_lineage(&mut self, lineage: SessionLineage) {
        self.mailbox.lineage = lineage;
    }

    /// The session's mailbox as a clonable handle: submits work while a
    /// run borrows the session (frontends' actor holds one).
    pub(crate) fn mailbox_handle(&self) -> MailboxHandle {
        MailboxHandle {
            mailbox: self.mailbox.clone(),
        }
    }

    /// A handle for aborting the current outer loop. See [`AbortHandle`].
    pub fn abort_handle(&self) -> AbortHandle {
        AbortHandle {
            token: self.abort.clone(),
            mailbox: self.mailbox.clone(),
        }
    }

    /// Point the mailbox's submit-time notices at the worker's sink
    /// (`message_queued` for live-run submissions), stamped with the
    /// session's stream. Called by the session worker at spawn,
    /// alongside [`Self::attach_interaction`].
    pub fn attach_mailbox_notices(&self, sink: NoticeSink) {
        self.mailbox.attach_notices(sink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lineage_and_origin_are_the_only_classification_inputs() {
        for origin in [
            MessageOrigin::Human,
            MessageOrigin::Agent,
            MessageOrigin::SystemReminder,
        ] {
            assert_eq!(
                classify(SessionLineage::Root, origin),
                MessageStrength::Strong
            );
        }
        assert_eq!(
            classify(SessionLineage::Child, MessageOrigin::Agent),
            MessageStrength::Strong
        );
        for origin in [MessageOrigin::Human, MessageOrigin::SystemReminder] {
            assert_eq!(
                classify(SessionLineage::Child, origin),
                MessageStrength::Weak
            );
        }
    }

    #[test]
    fn idle_rejection_is_atomic_and_a_strong_batch_stays_queued() {
        let mailbox = Mailbox {
            lineage: SessionLineage::Child,
            ..Mailbox::default()
        };
        mailbox.push(Message::user("correction"), MessageOrigin::Human);
        mailbox.push(Message::user("parent follow-up"), MessageOrigin::Agent);
        assert!(matches!(mailbox.admit_idle(false), IdleAdmission::Run));
        let queued = lock(&mailbox.queue);
        let texts: Vec<String> = queued.iter().map(|queued| queued.authored()).collect();
        assert_eq!(texts, vec!["correction", "parent follow-up"]);
        drop(queued);

        let rejected = Mailbox {
            lineage: SessionLineage::Child,
            ..Mailbox::default()
        };
        rejected.push(Message::user("one"), MessageOrigin::Human);
        rejected.push(Message::user("two"), MessageOrigin::SystemReminder);
        let IdleAdmission::Reject(discarded) = rejected.admit_idle(false) else {
            panic!("an all-weak idle batch is rejected");
        };
        assert_eq!(discarded.len(), 2);
        assert!(!rejected.has_queued());

        rejected.push(Message::user("strong now"), MessageOrigin::Agent);
        assert!(
            matches!(rejected.admit_idle(false), IdleAdmission::Run),
            "a strong arrival after rejection belongs to the next check"
        );
    }

    #[test]
    fn an_explicit_continue_admits_weak_input() {
        let mailbox = Mailbox {
            lineage: SessionLineage::Child,
            ..Mailbox::default()
        };
        mailbox.push(Message::user("answer this too"), MessageOrigin::Human);
        assert!(matches!(mailbox.admit_idle(true), IdleAdmission::Run));
        assert!(mailbox.has_queued());
    }
}
