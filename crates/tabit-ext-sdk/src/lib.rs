//! The tabit extension SDK: the guest's functional layer over its
//! node. Authors register tools, consultations, and watched event
//! kinds; the SDK owns the pipe (handshake, the frozen dialect's
//! lanes, the unconditional drain) and derives the handshake's
//! declarations from the registration. The routing — whose frames
//! cross, how answers walk home, what a death sweeps — is the
//! guest's node under the SDK (the node architecture, 2026-09):
//! authors never meet the router or the channel concepts.
//!
//! The SDK is async (owner ruling 2026-09): bodies are futures, an
//! ask awaits its promise natively, and cancellation is a
//! `CancellationToken` — the wire's own leash primitive, the same
//! type the session's tools and the shared child recipe ride (owner
//! ruling, the root fix: no per-guest cancellation vocabulary of its
//! own). [`Ctx::cancelled`] is the cooperative poll over it;
//! [`Ctx::cancellation_token`] exposes the same token for async races
//! and blocking work, and an owned child takes it as its abort leash.
//! Every invocation runs
//! on its own task, so tools and hooks execute concurrently and a
//! blocked body cannot stall the pipe.
//!
//! The registries are disjoint by vocabulary (the category error is
//! structural — the two handler shapes cannot be confused):
//!
//! - **tools** — the model calls them; the body returns its result.
//! - **consultations** (`consult`) — the engine's hook points, one
//!   declaration per point ([`tabit_protocol::points`]); the handler
//!   returns the point's own answer type (a gate returns a verdict,
//!   an observer returns `()`), and the host waits for it.
//! - **watches** (`watch`) — event kinds (the frontend grammar's
//!   wire tags, [`tabit_protocol::tags`]); the handler observes,
//!   returns nothing.
//!
//! The context ([`Ctx`]) exposes the four directions: `command`
//! (any session command, frontend-grade addressing), `emit` (any
//! session event — it crosses the pipe by the stdio's local
//! subscription and surfaces origin-stamped at the host's intake),
//! `ask` (emit an interaction request, await the routed answer),
//! `complete` (one bare model completion, call-correlated),
//! `authorize_modifications` (one call-correlated batch of path
//! decisions), and `cancelled` (the cooperative abort poll).
//!
//! The wire laws this side of the pipe: a tool call, a hook, a
//! service request are asks (the taxonomy ruling) — each arriving
//! call is held on the node's ask table against the host's channel
//! and answered through it; an extension's own ask and its emissions
//! cross the stdio by that pipe's crossing policy — the locality
//! ruling (2026-09-25): the stdio subscribes every kind from the
//! LOCAL door, so own speech crosses and arrivals do not (a
//! child's cards cross only by the card surface's declared mode).
//! The SDK shares the host's wire types (the 2026-09
//! sharing ruling: one wire, one set of shapes — the docs stay the
//! contract for other languages, the conformance tests keep crate
//! and docs honest).

// serde_json's `Value` indexing returns Null for missing keys — it
// never panics — and that ergonomics is the point of this crate: the
// author-facing API stays `args["field"]`.
#![cfg_attr(test, allow(clippy::expect_used, clippy::panic, clippy::unwrap_used))]
#![allow(clippy::indexing_slicing, clippy::type_complexity)]

use std::future::Future;
use std::io::Write as _;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tabit_ext::protocol::{
    EXTENSION_PROTOCOL_VERSION, ExtFrame, HOST_TO_EXT_TAGS, HookResult, HostFrame,
    KIND_HOOK_RESULT, KIND_SERVICE_RESPONSE, KIND_TOOL_RESULT, ServiceVerb, ToolWireResult,
};
use tabit_protocol::points::HookPoint;
use tabit_protocol::{EventFrame, SessionCommand, SessionEvent, tags};
use tabit_wire::asks::Outcome;
use tabit_wire::client::ChildSpec;
use tabit_wire::node::{Channel, KIND_INTERACTION, Locality, Node, parse_shared};
use tokio::io::AsyncBufReadExt;
use tokio_util::sync::CancellationToken;

pub mod children;

pub use children::Child;

/// The SDK's one runtime (multi-thread): the pipe loop, every
/// invocation task, the ask promise bridges, and the owned
/// children's settle folds all ride it.
pub(crate) fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        #[allow(clippy::expect_used)]
        // sanctioned crash: a runtime that fails to build cannot be served around
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("the SDK runtime builds")
    })
}

/// One extension's whole declaration, built by registering tools,
/// consultations, and watches; `serve` derives the handshake from
/// it. Nothing is declared twice — the registration IS the ack.
pub struct Extension {
    tools: Vec<ToolDef>,
    consults: Vec<ConsultDef>,
    watches: Vec<WatchDef>,
    asks: Vec<ErasedWatch>,
}

impl Default for Extension {
    fn default() -> Self {
        Self::new()
    }
}

impl Extension {
    /// An empty registration.
    pub fn new() -> Self {
        Self {
            tools: Vec::new(),
            consults: Vec::new(),
            watches: Vec::new(),
            asks: Vec::new(),
        }
    }

    /// Serve one tool (see [`tool`]).
    pub fn tool(mut self, tool: ToolDef) -> Self {
        self.tools.push(tool);
        self
    }

    /// Serve tools in bulk.
    pub fn tools(mut self, tools: Vec<ToolDef>) -> Self {
        self.tools.extend(tools);
        self
    }

    /// Register one consultation (see [`consult`]).
    pub fn consult(mut self, consult: ConsultDef) -> Self {
        self.consults.push(consult);
        self
    }

    /// Register one ask answerer for arriving cards — the card
    /// surface's author arm. Cards reach this extension's node from
    /// every owned child at once (one registration covers them all —
    /// the frame's stamp attributes the child); the first
    /// registration also retires the shipped default, which crosses
    /// cards verbatim to the host (a custom beside the default would
    /// double-surface the card). Answerers stack — any may answer
    /// ([`Ctx::answer`]); the child's hub takes the first arrival,
    /// and a late answer is a tolerated no-op. Answerers hear the
    /// card and its settle (the pair — whoever surfaces a card hears
    /// it close).
    pub fn on_ask<F, Fut>(mut self, body: F) -> Self
    where
        F: Fn(Ctx, EventFrame) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let body: ErasedWatch = Arc::new(move |ctx, frame| Box::pin(body(ctx, frame)));
        self.asks.push(body);
        self
    }

    /// Register one watch (see [`watch`]).
    pub fn watch(mut self, watch: WatchDef) -> Self {
        self.watches.push(watch);
        self
    }
}

/// The result a tool body returns: the model-facing report plus the
/// optional details JSON (the engine's two-part result shape).
#[derive(Debug, Clone)]
pub struct Output {
    pub report: String,
    pub details: Option<Value>,
}

impl From<&str> for Output {
    fn from(report: &str) -> Self {
        Self {
            report: report.to_string(),
            details: None,
        }
    }
}

impl From<String> for Output {
    fn from(report: String) -> Self {
        Self {
            report,
            details: None,
        }
    }
}

impl Output {
    /// A result with structured details riding alongside the report.
    pub fn with_details(report: impl Into<String>, details: Value) -> Self {
        Self {
            report: report.into(),
            details: Some(details),
        }
    }
}

/// A tool body after erasure: the arguments plus a cloned context,
/// returning the body's future (blocking awaits, asks, emits,
/// commands — the loop keeps reading regardless).
type ErasedBody = Box<
    dyn Fn(Value, Ctx) -> Pin<Box<dyn Future<Output = Result<Output, String>> + Send>>
        + Send
        + Sync,
>;

/// One declared tool.
pub struct ToolDef {
    name: String,
    description: String,
    schema: Value,
    body: ErasedBody,
}

/// Declare a tool: the body is an async function of the arguments
/// and a cloneable context.
pub fn tool<F, Fut>(name: &str, description: &str, schema: Value, body: F) -> ToolDef
where
    F: Fn(Value, Ctx) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Output, String>> + Send + 'static,
{
    ToolDef {
        name: name.to_string(),
        description: description.to_string(),
        schema,
        body: Box::new(move |args, ctx| Box::pin(body(args, ctx))),
    }
}

/// A consultation handler after type erasure: a cloned context plus
/// the event payload, returning the point's answer serialized (the
/// host waits for it).
type ErasedConsult = Box<
    dyn Fn(Ctx, Value) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>> + Send + Sync,
>;

/// One declared consultation. The point and its answer type pair at
/// registration — [`consult::<P>`] is the only constructor, so a
/// `tool_result` consult cannot return a verdict.
pub struct ConsultDef {
    pub point: &'static str,
    body: ErasedConsult,
}

/// Declare a consultation on one hook point: the async body returns
/// the point's own answer type (`P::Answer` — a gate a
/// [`tabit_protocol::points::CallVerdict`], an observer `()`), and
/// the point's name comes with the type. There is no point-name
/// argument to get wrong.
pub fn consult<P, F, Fut>(body: F) -> ConsultDef
where
    P: HookPoint,
    F: Fn(Ctx, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<P::Answer, String>> + Send + 'static,
{
    ConsultDef {
        point: P::NAME,
        body: Box::new({
            let body = std::sync::Arc::new(body);
            move |ctx, payload| {
                let body = body.clone();
                Box::pin(async move {
                    let answer = body(ctx, payload).await?;
                    serde_json::to_value(answer)
                        .map_err(|error| format!("the answer does not serialize: {error}"))
                })
            }
        }),
    }
}

/// A watch handler after erasure: a cloned context plus the whole
/// frame — the stamp is the attribution (which session, which child),
/// and stripping it at the boundary would lose exactly that
/// (owner ruling 2026-09-25).
type ErasedWatch =
    Arc<dyn Fn(Ctx, EventFrame) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// One declared watch. The kind must name a real event kind (a
/// wire tag, [`tabit_protocol::tags`]) — a typo'd kind watches
/// nothing, so it refuses loudly at registration instead.
pub struct WatchDef {
    pub kind: String,
    body: ErasedWatch,
}

/// Declare a watch on one event kind: an async observer over the
/// whole frame (the stamp is the attribution — which session, which
/// child).
pub fn watch<F, Fut>(kind: &str, body: F) -> WatchDef
where
    F: Fn(Ctx, EventFrame) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    if !SessionEvent::is_known_tag(kind) {
        die(&format!(
            "unknown event kind `{kind}` (the spellings live in tabit_protocol::tags)"
        ));
    }
    WatchDef {
        kind: kind.to_string(),
        body: Arc::new(move |ctx, event| Box::pin(body(ctx, event))),
    }
}

/// A minimal JSON Schema for an object with the given string
/// properties (the common shape; anything richer is a hand-written
/// `serde_json::json!` schema).
#[macro_export]
macro_rules! schema_for {
    ([$($field:literal),* $(,)?]) => {{
        let mut properties = ::serde_json::Map::new();
        $( properties.insert($field.to_string(), ::serde_json::json!({"type": "string"})); )*
        ::serde_json::json!({
            "type": "object",
            "properties": properties,
            "required": [$($field),*],
        })
    }};
}

/// The handler context: the host interactions plus the abort poll.
/// Cheap to clone (one `Arc` and an optional correlation); valid for
/// the handler's invocation — the correlation it carries names the
/// call or consultation the host would cancel.
#[derive(Clone)]
pub struct Ctx {
    correlation: Option<String>,
    token: CancellationToken,
    shared: Arc<Shared>,
}

impl Ctx {
    /// A watch-shaped context: no correlation (nothing owed, nothing
    /// cancelled — the token never fires). The dispatcher builds
    /// these for observation and child-event handlers.
    pub(crate) fn watch_context(shared: Arc<Shared>) -> Self {
        Self {
            correlation: None,
            token: CancellationToken::new(),
            shared,
        }
    }

    /// This invocation's cancellation token — the wire's leash
    /// primitive, the same type the shared child recipe takes (an
    /// owned child rides it as its abort leash; there is nothing to
    /// bridge). Clone it into blocking work or a subprocess supervisor,
    /// or await [`CancellationToken::cancelled`] to race an async phase.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.token.clone()
    }

    pub(crate) fn shared_clone(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    /// The host's own executable path (the `host_facts` frame's
    /// `core_path`) — the thing owned children spawn.
    pub(crate) fn core_path(&self) -> Result<String, String> {
        sdk_lock(&self.shared.core_path)
            .clone()
            .filter(|path| !path.is_empty())
            .ok_or_else(|| "the host named no core_path at the handshake".to_string())
    }

    /// The backend's workspace directory, supplied by `host_facts.cwd`.
    /// This is distinct from the extension process's current directory,
    /// which is its package root and the base for packaged resources.
    /// Missing host facts are an error, never a reason to operate on the
    /// package instead of the user's workspace.
    pub fn cwd(&self) -> Result<std::path::PathBuf, String> {
        sdk_lock(&self.shared.cwd)
            .clone()
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from)
            .ok_or_else(|| "the host named no cwd at the handshake".to_string())
    }
}

impl Ctx {
    /// Whether the host cancelled this invocation (its token
    /// fired). THE contract for long-running bodies: poll between
    /// units of work — kill the process, close the stream, stop —
    /// and return whatever partial result is honest. A body that
    /// never checks simply finishes into the void. Watches have no
    /// cancellation (nothing is owed); their token never fires. An
    /// awaited [`Ctx::ask`] resolves `None` on the same token —
    /// polling is for the body's own phases.
    pub fn cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Await this invocation's cancellation, if it ever comes — the
    /// ask's and service request's resolve-or-cancel races. Consumers
    /// that need the same wake use [`Ctx::cancellation_token`].
    async fn cancelled_wake(&self) {
        self.token.cancelled().await;
    }

    /// Issue any session command — the frontend grammar verbatim,
    /// frontend-grade addressing (the ids arrive on watched events:
    /// `session_opened`, the boot announcement). The line crosses
    /// the pipe and routes at the host, where the sessions live;
    /// effects arrive as the events you watch. Fire-and-forget.
    pub fn command(&self, command: SessionCommand) {
        self.shared.stdio.send_command(&command);
    }

    /// Emit any session event into the shared grammar — it crosses
    /// the pipe by the stdio's local subscription (the crossing
    /// policy: this node's own speech leaves, arrivals do not) and
    /// surfaces to the frontend and subscribers, origin-stamped with
    /// this extension's id at the host's intake (attribution, not
    /// permission). Local watchers of the kind hear it too — the
    /// layer's own loopback.
    pub fn emit(&self, event: SessionEvent) {
        self.shared.node.emit(
            &self.shared.layer,
            EventFrame {
                stream: None,
                origin: None,
                ttl: None,
                event,
            },
        );
    }

    /// Ask the user: emit an `interaction_request` into the shared
    /// grammar and await the routed `interaction_response` by id.
    /// `ui_type` + opaque payload mirror the templates core tools
    /// use (`native:*` qualifies). The await resolves on the answer,
    /// on this invocation's cancellation (`None` — the card stays
    /// open; the call's completion sweeps it with its settle
    /// announced, so the card closes everywhere), and on the pipe's
    /// death (`None` too — fail closed).
    pub async fn ask(&self, ui_type: &str, payload: Value) -> Option<Value> {
        let owner = self
            .correlation
            .clone()
            .unwrap_or_else(|| "watch".to_string());
        let promise = self.shared.node.ask(&owner, None, ui_type, payload);
        tokio::select! {
            answer = promise => answer.ok(),
            // The cancellation of this invocation's run: abandon the
            // await (the host-side card settles whenever the user
            // answers it; the call's completion sweep announces any
            // card left behind).
            _ = self.cancelled_wake() => None,
        }
    }

    /// Begin an owned child over the shared spec — the spawner's
    /// preset: the host's own executable (the host IS the binary) in
    /// the given cwd. Chain the child-role knobs (model, toolset,
    /// budget, persistence) and hand the spec to
    /// [`Child::create`](crate::Child::create).
    pub fn child(&self, cwd: std::path::PathBuf) -> Result<ChildSpec, String> {
        Ok(ChildSpec::new(
            std::path::PathBuf::from(self.core_path()?),
            cwd,
        ))
    }

    /// Answer one arriving card by id — the ask table's claim: the
    /// transit entry's delivery writes the response line down the
    /// asking child's stdin. Races are the co-frontend law: the
    /// child takes the first answer to land; one that arrives after
    /// another (or after the question died) is a tolerated no-op.
    pub fn answer(&self, id: &str, payload: Value) {
        let _ = self
            .shared
            .node
            .answer(id, KIND_INTERACTION, Box::new(payload));
    }

    /// One bare model completion: complete-only, `max_tokens` capped
    /// by the host. `model` is an optional provider/model or bare-id
    /// reference; absent means the session's current model. Usage
    /// bills to the session under this extension's name and rides the
    /// result. Needs a call or consultation correlation — a watch
    /// observes, it does not spend.
    pub async fn complete(
        &self,
        prompt: &str,
        model: Option<&str>,
        max_tokens: Option<u64>,
    ) -> Result<ModelPrompt, String> {
        let mut verb = ServiceVerb::ModelPrompt {
            prompt: prompt.to_string(),
            model: None,
            max_tokens,
        };
        if let (Some(model), ServiceVerb::ModelPrompt { model: slot, .. }) = (model, &mut verb) {
            *slot = Some(model.to_string());
        }
        let result = self
            .service_request(
                verb,
                "model completions need a call correlation — a watch observes, it does not spend",
            )
            .await?;
        Ok(ModelPrompt {
            text: result["text"].as_str().unwrap_or_default().to_string(),
            input_tokens: result["usage"]["input_tokens"].as_u64().unwrap_or_default(),
            output_tokens: result["usage"]["output_tokens"]
                .as_u64()
                .unwrap_or_default(),
            total_tokens: result["usage"]["total_tokens"].as_u64().unwrap_or_default(),
        })
    }

    /// Authorize one batch of filesystem modifications. The returned
    /// decisions correspond one-for-one with `paths`, in the same
    /// order. Needs a call or consultation correlation. A missing,
    /// malformed, or wrong-length response is an error; no decision is
    /// ever synthesized, and denial is distinct from transport
    /// failure.
    pub async fn authorize_modifications(
        &self,
        paths: Vec<String>,
    ) -> Result<Vec<ModificationDecision>, String> {
        let expected = paths.len();
        let result = self
            .service_request(
                ServiceVerb::AuthorizeModifications { paths },
                "modification authorization needs a call correlation — a watch observes, it does not authorize",
            )
            .await?;
        let response: ModificationDecisionResponse = serde_json::from_value(result)
            .map_err(|error| format!("malformed authorize_modifications response: {error}"))?;
        if response.decisions.len() != expected {
            return Err(format!(
                "malformed authorize_modifications response: {} decisions for {expected} paths",
                response.decisions.len()
            ));
        }
        response
            .decisions
            .into_iter()
            .enumerate()
            .map(|(index, decision)| {
                parse_modification_decision(decision).map_err(|error| {
                    format!("malformed authorize_modifications response: decision {index}: {error}")
                })
            })
            .collect()
    }

    /// The service envelope's shared request lifecycle: correlation,
    /// mint, hold, write, and await. Cancellation abandons the guest's
    /// wait and discards the held id; a late response is then the usual
    /// tolerated miss. This does not cancel an operation already running
    /// in the host — it releases this invocation without manufacturing a
    /// result.
    async fn service_request(
        &self,
        verb: ServiceVerb,
        correlation_error: &str,
    ) -> Result<Value, String> {
        let Some(call_id) = &self.correlation else {
            return Err(correlation_error.to_string());
        };
        if self.cancelled() {
            return Err("the invocation was cancelled".to_string());
        }
        let id = uuid::Uuid::now_v7().to_string();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel::<ServiceReply>();
        let owner = call_id.clone();
        self.shared
            .node
            .hold(&owner, &id, KIND_SERVICE_RESPONSE, move |outcome| {
                if let Outcome::Answered(boxed) = outcome {
                    let _ = reply_tx.send(tabit_wire::asks::unanswer::<ServiceReply>(boxed));
                }
            });
        let frame = ExtFrame::ServiceRequest {
            request_id: id.clone(),
            call_id: call_id.clone(),
            verb,
        };
        if !self.shared.write_frame(&frame) {
            self.shared.node.discard(&id);
            return Err("the host closed the pipe".to_string());
        }
        let reply = tokio::select! {
            biased;
            _ = self.cancelled_wake() => {
                self.shared.node.discard(&id);
                return Err("the invocation was cancelled".to_string());
            }
            reply = reply_rx => reply.map_err(|_| "the host closed the pipe".to_string())?,
        };
        match reply.error {
            Some(message) => Err(message),
            None => Ok(reply.result.unwrap_or_else(|| json!({}))),
        }
    }
}

/// One envelope reply as the SDK sees it: the verb's result value
/// (absent for a dismissal) or its error message.
struct ServiceReply {
    result: Option<Value>,
    error: Option<String>,
}

/// The authorization for one requested path, in request order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModificationDecision {
    Allow,
    Deny { reason: Option<String> },
}

/// The strict success shape of `authorize_modifications`. Entries stay
/// as values until their exact per-variant fields have been checked:
/// Serde's internally-tagged unit variants otherwise ignore extras.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModificationDecisionResponse {
    decisions: Vec<Value>,
}

fn parse_modification_decision(value: Value) -> Result<ModificationDecision, String> {
    let Value::Object(mut fields) = value else {
        return Err("expected an object".to_string());
    };
    let decision = fields
        .remove("decision")
        .and_then(|value| value.as_str().map(str::to_string))
        .ok_or_else(|| "missing or non-string `decision`".to_string())?;
    match decision.as_str() {
        "allow" if fields.is_empty() => Ok(ModificationDecision::Allow),
        "allow" => Err("`allow` accepts no other fields".to_string()),
        "deny" if fields.keys().all(|key| key == "reason") => {
            let reason = match fields.remove("reason") {
                None | Some(Value::Null) => None,
                Some(Value::String(reason)) => Some(reason),
                Some(_) => return Err("`reason` must be a string or null".to_string()),
            };
            Ok(ModificationDecision::Deny { reason })
        }
        "deny" => Err("`deny` accepts only `reason`".to_string()),
        _ => Err(format!("unknown decision `{decision}`")),
    }
}

/// A completed model completion as the SDK hands it to the author.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPrompt {
    pub text: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

/// Everything the pipe and the invocation tasks share: the guest's
/// node with its two faces, the pipe's one writer, and the
/// functional layer's own state.
struct Shared {
    /// The guest's routing layer — every table and law this side of
    /// the pipe. Held asks answer through it; watches and the
    /// children's registrations ride it; emissions leave by its fan.
    node: Arc<Node>,
    /// The pipe's shared-grammar face — the host's channel. Arriving
    /// frames enter through it (the loop's intake); this extension's
    /// own speech crosses it by its local-door subscription.
    stdio: Channel,
    /// The functional layer's own face — the emission anchor (the
    /// unstamped emissions' `from`).
    layer: Channel,
    /// The pipe's one writer: every outbound line — the dialect's
    /// frames (the ack, results, envelope requests) and the shared
    /// grammar's alike — queues here, and the line pump owns stdout
    /// exclusively. No invocation ever blocks on the pipe; a dead
    /// pipe is the loop's EOF, the process's end.
    pipe: tokio::sync::mpsc::UnboundedSender<String>,
    /// The live invocations' cancellation tokens by correlation id —
    /// the host's `Cancel` frame fires the token (the wire's leash
    /// primitive; [`Ctx::cancelled`] polls it, owned children ride
    /// it), and the invocation's exit removes its entry.
    tokens: Mutex<std::collections::HashMap<String, CancellationToken>>,
    /// The host's own executable (the `host_facts` frame's
    /// `core_path`) — owned children spawn it.
    core_path: Mutex<Option<String>>,
    /// The backend's workspace directory (the `host_facts` frame's
    /// `cwd`) — the base for workspace operations, not package resources.
    cwd: Mutex<Option<String>>,
}

impl Shared {
    /// One dialect frame out (the frozen pipe's own lanes — not the
    /// shared grammar, nothing routes it): serialize, queue.
    fn write_frame<T: Serialize>(&self, frame: &T) -> bool {
        let Ok(text) = serde_json::to_string(frame) else {
            return false;
        };
        write_line(&self.pipe, &text);
        true
    }
}

/// One line out the pipe — every outbound line (the dialect's frames
/// and the shared grammar alike) queues through the one pump, so
/// ordering is the queue's and no invocation blocks on the pipe.
fn write_line(pipe: &tokio::sync::mpsc::UnboundedSender<String>, line: &str) {
    // A send fails only against a dead pump — the pipe is broken and
    // the loop's EOF is already in motion.
    let _ = pipe.send(line.to_string());
}

/// The dispatcher: speak the report (the registration derived),
/// then serve the pipe until EOF. Never returns on success
/// (the pipe's end is the end); a malformed handshake or an
/// unencodable frame exits loud.
pub fn serve(extension: Extension) -> ! {
    let Extension {
        tools,
        consults,
        watches,
        asks,
    } = extension;
    let (tools, consults, watches, asks) = (
        Arc::new(tools),
        Arc::new(consults),
        Arc::new(watches),
        Arc::new(asks),
    );
    runtime().block_on(async move {
        let node = Arc::new(Node::new(&format!("ext-{}", std::process::id())));
        // The mint-law policy for a guest: the only sender that can
        // re-register a live id on this node's tables is the host,
        // and a host that does has broken the pipe's contract — the
        // honest death, not a task-panic that wedges the call it
        // came on.
        node.on_mint_violation(|_owner, id| {
            die(&format!(
                "the host re-registered the live ask id `{id}` — the mint law, the pipe's contract"
            ));
        });
        // The pipe's one writer: the shared line pump over stdout,
        // closed by the senders' drop.
        let (pipe_tx, pipe_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        tabit_wire::process::spawn_line_writer(tokio::io::stdout(), pipe_rx, None);
        let pipe_writer = pipe_tx.clone();
        let stdio = Channel::line("host", move |line: &str| write_line(&pipe_writer, line));
        let layer = Channel::local("sdk", |_| {}, |_| {});
        // The pipe's crossing policy (the locality ruling, 2026-09-25):
        // every kind from the LOCAL door alone — this extension's own
        // speech (its emissions, its asks, their settle announces)
        // crosses, and nothing else does. Arrivals cross only by the
        // card surface's declared mode (the shipped lift subscribes
        // the pair; see [`mount_card_surface`]).
        node.subscribe_channel_all(Locality::Local, &stdio);
        let shared = Arc::new(Shared {
            node: node.clone(),
            stdio: stdio.clone(),
            layer,
            pipe: pipe_tx,
            tokens: Mutex::new(std::collections::HashMap::new()),
            core_path: Mutex::new(None),
            cwd: Mutex::new(None),
        });

        // The self-report — this extension's FIRST line on the
        // channel (owner ruling 2026-09-25: children report first,
        // spawners decide; the host version-checks and kills an
        // incompatible guest). The host's facts (`core_path`, `cwd`)
        // arrive later as `host_facts`, whenever the host sends them —
        // the core's own executable is the owned-children spawner's
        // path, and the backend's workspace directory is the general
        // extension's workspace base; both land in the shared facts then.
        let report = ExtFrame::Report {
            protocol_version: EXTENSION_PROTOCOL_VERSION,
            tools: tools
                .iter()
                .map(|tool| tabit_ext::protocol::ToolDecl {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    schema: tool.schema.clone(),
                })
                .collect(),
            hooks: consults
                .iter()
                .map(|consult| tabit_ext::protocol::HookDecl {
                    event: consult.point.to_string(),
                })
                .collect(),
            watch: watches.iter().map(|w| w.kind.clone()).collect(),
        };
        shared.write_frame(&report);

        // The watch surface: one subscription per watched kind on the
        // guest's node (the host mirrors the report's kinds across
        // the pipe; the arrivals fan here) — one registration covers
        // every child this extension ever spawns, the frame's stamp
        // carrying the attribution. Each handler runs on its own
        // task — observation never blocks the loop.
        // One registration per kind (a duplicated watch in the builder
        // is a config artifact; plain registrations no longer dedup,
        // so the surface states its once-ness here).
        let mut seen_kinds = std::collections::HashSet::new();
        for watch in watches.iter() {
            if !seen_kinds.insert(watch.kind.clone()) {
                continue;
            }
            let kind = watch.kind.clone();
            let body = watch.body.clone();
            let watch_shared = shared.clone();
            node.subscribe(&kind, Locality::Both, move |frame: &EventFrame| {
                let shared = watch_shared.clone();
                let body = body.clone();
                let frame = frame.clone();
                spawn_observation(shared, move |ctx| body(ctx, frame));
            });
        }

        // The card surface (the shipped lift and the author
        // answerers) — see [`mount_card_surface`].
        mount_card_surface(&node, &shared, asks.clone());

        // The loop: the frozen dialect's lanes first (the pipe's own
        // frames), then the shared grammar through the node's intake —
        // one door, every law. Everything the host can send arrives
        // here.
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
        loop {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                _ => std::process::exit(0), // EOF: the host closed, so are we
            };
            dispatch_line(&shared, &line, &tools, &consults);
        }
    })
}

/// The card surface, one declared policy per mode (owner ruling
/// 2026-09-25, second round — the lift and its settle are ONE unit:
/// a forwarded ask needs its forwarded settle, an intercepted one
/// needs neither): ONE node-level registration covering every owned
/// child (registration is router config, a single subscription
/// spans multiple children; the frame's stamp attributes which),
/// hearing BOTH doors — the default, no exclusion justified. A
/// child's arriving card is remote; this extension's OWN asks are
/// local speech and DO reach the answerers, distinguishable by
/// their absent stream stamp (an answerer may even answer its own
/// extension's ask — races are the first-wins law, and the author
/// controls both sides).
///
/// - **The shipped lift** (no author answerers): the stdio
///   subscribes the card PAIR at the remote door — request and
///   settle cross verbatim together, the host's frontend surfacing
///   the card and hearing it close. Riding the CHANNEL subscription
///   is what the ingress law protects: a card or settle arriving
///   FROM the host (a watch lane's mirror) is identity-skipped and
///   never bounces back — a callback lift would echo it, and the
///   echo re-registers a live ask id at the host, killing this
///   extension through the mint law. The remote-only exclusion is
///   the partition justification: the pipe's LOCAL door is owned by
///   the wildcard (own speech crosses), so Both would double-carry
///   every local frame — the two subscriptions partition the doors.
/// - **The answerer mode** (the first `on_ask` registration): the
///   PAIR is heard from BOTH doors — the default, no exclusion
///   justified: a card's close may be the origin's own announce,
///   this node's death sweep, or an arriving frame, and a subscriber
///   cannot and should not care which (the swept-close bug was
///   exactly an unjustified remote-only exclusion). Nothing crosses
///   for the card itself — the host never saw it (a swept close
///   rides the stdio's local wildcard like every local settle and
///   lands at the host as the tolerated unknown-id drop). Answerers
///   stack — any may answer ([`Ctx::answer`]), the child's hub
///   takes the first arrival, a late answer a tolerated no-op.
fn mount_card_surface(node: &Node, shared: &Arc<Shared>, asks: Arc<Vec<ErasedWatch>>) {
    if asks.is_empty() {
        node.subscribe_channel(tags::INTERACTION_REQUEST, Locality::Remote, &shared.stdio);
        node.subscribe_channel(tags::INTERACTION_SETTLED, Locality::Remote, &shared.stdio);
        return;
    }
    let surface_asks = asks.clone();
    let surface_shared = shared.clone();
    let card_surface = move |frame: &EventFrame| {
        for body in surface_asks.iter() {
            let (shared, frame, body) = (surface_shared.clone(), frame.clone(), body.clone());
            spawn_observation(shared, move |ctx| body(ctx, frame));
        }
    };
    let asks_for_settled = asks;
    let settled_shared = shared.clone();
    let settled_surface = move |frame: &EventFrame| {
        for body in asks_for_settled.iter() {
            let (shared, frame, body) = (settled_shared.clone(), frame.clone(), body.clone());
            spawn_observation(shared, move |ctx| body(ctx, frame));
        }
    };
    node.subscribe(tags::INTERACTION_REQUEST, Locality::Both, card_surface);
    node.subscribe(tags::INTERACTION_SETTLED, Locality::Both, settled_surface);
}

/// One invocation on its own task with a fresh watch context — the
/// subscription callbacks' dispatch (a blocked handler must never
/// stall the fan that called it). A panicking body is reported on
/// stderr, never fatal.
pub(crate) fn spawn_observation<Fut>(
    shared: Arc<Shared>,
    body: impl FnOnce(Ctx) -> Fut + Send + 'static,
) where
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let ctx = Ctx::watch_context(shared);
        // The body runs as its own task so a panic is reported, never
        // fatal — observation must not take the process down.
        if let Err(join) = tokio::spawn(body(ctx)).await {
            let _ = writeln!(
                std::io::stderr(),
                "tabit extension: a handler panicked: {}",
                panic_note_from_join(join)
            );
        }
    });
}

/// A task's panic as the report line (a failed handler never takes
/// the process down).
fn panic_note_from_join(error: tokio::task::JoinError) -> String {
    match error.try_into_panic() {
        Ok(panic) => panic_note(panic),
        Err(_) => "the task was cancelled".to_string(),
    }
}

fn panic_note(panic: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else if let Some(text) = panic.downcast_ref::<&str>() {
        (*text).to_string()
    } else {
        "<no message>".to_string()
    }
}

/// One inbound line: the dialect's parse (the host's own frames),
/// then the shared grammar's parse into the node's intake.
fn dispatch_line(
    shared: &Arc<Shared>,
    line: &str,
    tools: &Arc<Vec<ToolDef>>,
    consults: &Arc<Vec<ConsultDef>>,
) {
    if let Ok(host) = serde_json::from_str::<HostFrame>(line) {
        match host {
            HostFrame::ToolCall {
                call_id,
                name,
                args,
            } => {
                let (shared, tools) = (shared.clone(), tools.clone());
                tokio::spawn(async move { run_call(&shared, call_id, name, args, &tools).await });
            }
            HostFrame::Hook {
                hook_id,
                event,
                payload,
            } => {
                let (shared, consults) = (shared.clone(), consults.clone());
                tokio::spawn(async move {
                    run_consult(&shared, hook_id, &event, &consults, payload).await
                });
            }
            HostFrame::Cancel { call_id } => {
                // Fire the invocation's token (a late or unknown id is
                // the tolerated no-op — the race's loser).
                if let Some(token) = sdk_lock(&shared.tokens).get(&call_id) {
                    token.cancel();
                }
            }
            HostFrame::ServiceResponse {
                request_id,
                result,
                error,
            } => {
                // The response claims its held round-trip by id: a
                // miss is a late or unknown id — tolerated; a
                // wrong-kind answer is a contract break — the same
                // death the host gives our mirror-image breaks.
                match shared.node.answer(
                    &request_id,
                    KIND_SERVICE_RESPONSE,
                    Box::new(ServiceReply { result, error }),
                ) {
                    tabit_wire::node::AnswerOutcome::WrongKind(kind) => die(&format!(
                        "a service response answered a `{kind}` question (`{request_id}`) — a contract break"
                    )),
                    tabit_wire::node::AnswerOutcome::Delivered
                    | tabit_wire::node::AnswerOutcome::Missed => {}
                }
            }
            HostFrame::HostFacts { core_path, cwd } => {
                // The host's facts, after our report cleared its
                // check: the owned-children spawner's path and the
                // backend's workspace directory.
                *sdk_lock(&shared.core_path) = Some(core_path);
                *sdk_lock(&shared.cwd) = Some(cwd);
            }
        }
        return;
    }
    if let Some(inbound) = parse_shared(line) {
        // The shared grammar: watched events, routed answers,
        // session-addressed commands — the node's intake owns every
        // law (the answer claims the ask table; an event fans;
        // a command routes or dispatches by type).
        shared.node.intake(&shared.stdio, inbound);
        return;
    }
    if let Err(reason) = unknown_line_verdict(line) {
        die(&reason);
    }
}

/// The tail of the dispatch cascade (the line is neither a host
/// frame nor the shared grammar): the one-directional compatibility
/// law (EXTENSIONS.md) — a well-formed frame of a type this SDK
/// predates is IGNORED (the host's additions need no bump). What
/// still dies: the malformed — invalid JSON, a frame with no `type`
/// tag, or a KNOWN tag with a broken payload (a broken host is a
/// broken contract, and silence is how contract bugs hide).
fn unknown_line_verdict(line: &str) -> Result<(), String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return Err(format!("unparseable line from the host: {line}"));
    };
    let Some(tag) = value.get("type").and_then(serde_json::Value::as_str) else {
        return Err(format!("frame without a type tag from the host: {line}"));
    };
    if is_known_inbound_tag(tag) {
        return Err(format!("malformed `{tag}` frame from the host: {line}"));
    }
    Ok(())
}

/// The tags this guest can receive: the dialect's host lanes
/// ([`HOST_TO_EXT_TAGS`]) plus the shared grammar's (the commands
/// below; the events are `tabit_protocol::tags::LIST`, the
/// registration-validated list). A tag missing from this check
/// degrades to ignore, never to a wrong death.
fn is_known_inbound_tag(tag: &str) -> bool {
    HOST_TO_EXT_TAGS.contains(&tag)
        || COMMAND_TAGS.contains(&tag)
        || tabit_protocol::tags::LIST.contains(&tag)
}

/// The shared grammar's command tags (the constants themselves — a
/// renamed constant breaks the build, never silently mismatches).
const COMMAND_TAGS: &[&str] = &[
    tabit_protocol::command_tags::INTERACTION_RESPONSE,
    tabit_protocol::command_tags::MESSAGE,
    tabit_protocol::command_tags::ABORT,
    tabit_protocol::command_tags::CONTINUE,
    tabit_protocol::command_tags::NEW_SESSION,
    tabit_protocol::command_tags::OPEN_SESSION,
    tabit_protocol::command_tags::CHECKOUT,
    tabit_protocol::command_tags::MODEL,
    tabit_protocol::command_tags::COMPACT,
    tabit_protocol::command_tags::LOGIN,
    tabit_protocol::command_tags::LOGOUT,
];

/// One dispatched tool call — an arriving ask (the taxonomy law):
/// held on the node's table against the host's channel, the body's
/// outcome the answer, the delivery the result line. Panics become
/// error results — the pipe never hangs on a broken body. When the
/// call completes, its own unanswered asks die with it (each settle
/// announced — a card the body left behind closes everywhere).
async fn run_call(
    shared: &Arc<Shared>,
    call_id: String,
    name: String,
    args: Value,
    tools: &[ToolDef],
) {
    let owner = call_id.clone();
    let token = CancellationToken::new();
    let writer = shared.clone();
    let held = shared.node.try_hold(
        shared.stdio.owner(),
        &call_id,
        KIND_TOOL_RESULT,
        move |outcome| {
            if let Outcome::Answered(boxed) = outcome {
                let result = tabit_wire::asks::unanswer::<ToolWireResult>(boxed);
                let _ = writer.write_frame(&ExtFrame::ToolResult(result));
            }
        },
    );
    if !held {
        // The violation policy fired (a live id re-registered); the
        // frame dies with it.
        return;
    }
    // Registered only once the hold succeeded — a refused hold never
    // leaks a token entry.
    sdk_lock(&shared.tokens).insert(owner.clone(), token.clone());
    let ctx = Ctx {
        correlation: Some(call_id.clone()),
        token,
        shared: shared.clone(),
    };
    // The body runs as its own task: a panic becomes the error result
    // (the pipe never hangs on a broken body).
    let body = match tools.iter().find(|tool| tool.name == name) {
        None => {
            sdk_lock(&shared.tokens).remove(&owner);
            let _ = shared.node.answer(
                &owner,
                KIND_TOOL_RESULT,
                Box::new(ToolWireResult {
                    call_id,
                    error: Some(format!("this extension serves no tool `{name}`")),
                    report: String::new(),
                    details: None,
                }),
            );
            shared.node.retract_asks(&owner, "the call completed");
            return;
        }
        Some(tool) => tokio::spawn((tool.body)(args, ctx)),
    };
    let result = match body.await {
        Ok(Ok(output)) => ToolWireResult {
            call_id,
            error: None,
            report: output.report,
            details: output.details,
        },
        Ok(Err(error)) => ToolWireResult {
            call_id,
            error: Some(error),
            report: String::new(),
            details: None,
        },
        Err(join) => ToolWireResult {
            call_id,
            error: Some(format!(
                "the tool body panicked: {}",
                panic_note_from_join(join)
            )),
            report: String::new(),
            details: None,
        },
    };
    let _ = shared
        .node
        .answer(&owner, KIND_TOOL_RESULT, Box::new(result));
    sdk_lock(&shared.tokens).remove(&owner);
    shared.node.retract_asks(&owner, "the call completed");
}

/// One dispatched consultation — an arriving ask like a call. **A
/// failing handler is treated as absence** (ruled 2026-09: dead or
/// broken resolve identically — the point's declared neutral; a
/// failed *tool call* is the model-visible failure). The handler's
/// own error paths can choose otherwise; the SDK's failure handling
/// cannot.
async fn run_consult(
    shared: &Arc<Shared>,
    hook_id: String,
    event: &str,
    consults: &[ConsultDef],
    payload: Value,
) {
    let owner = hook_id.clone();
    let token = CancellationToken::new();
    let writer = shared.clone();
    let held = shared.node.try_hold(
        shared.stdio.owner(),
        &hook_id,
        KIND_HOOK_RESULT,
        move |outcome| {
            if let Outcome::Answered(boxed) = outcome {
                let result = tabit_wire::asks::unanswer::<HookResult>(boxed);
                let _ = writer.write_frame(&ExtFrame::HookResult(result));
            }
        },
    );
    if !held {
        return;
    }
    // Registered only once the hold succeeded — a refused hold never
    // leaks a token entry.
    sdk_lock(&shared.tokens).insert(owner.clone(), token.clone());
    let ctx = Ctx {
        correlation: Some(hook_id.clone()),
        token,
        shared: shared.clone(),
    };
    let answer = consult_answer(event, consults, ctx, payload).await;
    let _ = shared.node.answer(
        &owner,
        KIND_HOOK_RESULT,
        Box::new(HookResult { hook_id, answer }),
    );
    sdk_lock(&shared.tokens).remove(&owner);
    shared
        .node
        .retract_asks(&owner, "the consultation completed");
}

/// The consultation body's answer: the point's own type serialized,
/// or its declared neutral for a failing or absent handler.
async fn consult_answer(event: &str, consults: &[ConsultDef], ctx: Ctx, payload: Value) -> Value {
    let Some(consult) = consults.iter().find(|consult| consult.point == event) else {
        // No subscription: a newer host's event point this SDK
        // predates — absence, the declared neutral for the name.
        return tabit_protocol::points::neutral_wire(event);
    };
    // The body runs as its own task: a failed OR panicking handler
    // resolves as absence (the point's declared neutral).
    match tokio::spawn((consult.body)(ctx, payload)).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => {
            let _ = writeln!(
                std::io::stderr(),
                "tabit extension: the handler failed: {error}"
            );
            tabit_protocol::points::neutral_wire(event)
        }
        Err(join) => {
            let _ = writeln!(
                std::io::stderr(),
                "tabit extension: the handler panicked: {}",
                panic_note_from_join(join)
            );
            tabit_protocol::points::neutral_wire(event)
        }
    }
}

fn die(reason: &str) -> ! {
    let _ = writeln!(std::io::stderr(), "tabit extension: {reason}");
    std::process::exit(1);
}

// The lock claim is the workspace's one home (`tabit_log::lock`,
// re-exported): every claim rides the trace/timeout diagnosis
// machinery.
use tabit_log::lock::lock as sdk_lock;
#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn shared() -> Arc<Shared> {
        let node = Arc::new(Node::new("test"));
        // A pipe to nowhere: sends drop silently (nothing in these
        // tests writes, and the writer pump is serve's business).
        let (pipe_tx, mut pipe_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        pipe_rx.close();
        let pipe_writer = pipe_tx.clone();
        let stdio = Channel::line("host", move |line: &str| write_line(&pipe_writer, line));
        let layer = Channel::local("sdk", |_| {}, |_| {});
        Arc::new(Shared {
            node,
            stdio,
            layer,
            pipe: pipe_tx,
            tokens: Mutex::new(std::collections::HashMap::new()),
            core_path: Mutex::new(None),
            cwd: Mutex::new(None),
        })
    }

    /// The token wiring (owner ruling: cancellation IS the wire's
    /// CancellationToken): a registered invocation's token fires on
    /// the host's Cancel frame, the cooperative poll reads it, and a
    /// child built from that Ctx would ride it as its abort leash —
    /// the same primitive the session's tools pass, nothing bridged.
    #[tokio::test]
    async fn the_cancel_frame_fires_the_invocations_token() {
        let shared = shared();
        let token = tokio_util::sync::CancellationToken::new();
        sdk_lock(&shared.tokens).insert("call-7".to_string(), token.clone());

        let ctx = Ctx {
            correlation: Some("call-7".to_string()),
            token: token.clone(),
            shared: shared.clone(),
        };
        assert!(!ctx.cancelled(), "nothing fired yet");

        dispatch_line(
            &shared,
            &serde_json::to_string(&tabit_ext::protocol::HostFrame::Cancel {
                call_id: "call-7".to_string(),
            })
            .expect("the cancel line serializes"),
            &Arc::new(Vec::new()),
            &Arc::new(Vec::new()),
        );
        assert!(ctx.cancelled(), "the token fired and the poll reads it");
        let public_token = ctx.cancellation_token();
        assert!(public_token.is_cancelled());
        tokio::time::timeout(std::time::Duration::from_secs(1), public_token.cancelled())
            .await
            .expect("the public token wakes cancellation waiters");

        // An unknown id is the tolerated no-op — the race's loser.
        dispatch_line(
            &shared,
            &serde_json::to_string(&tabit_ext::protocol::HostFrame::Cancel {
                call_id: "gone".to_string(),
            })
            .expect("the cancel line serializes"),
            &Arc::new(Vec::new()),
            &Arc::new(Vec::new()),
        );
    }

    #[test]
    fn host_facts_supply_the_workspace_without_changing_the_package_root() {
        let shared = shared();
        let ctx = Ctx::watch_context(shared.clone());
        assert!(
            ctx.cwd()
                .expect_err("missing facts are not a package-root fallback")
                .contains("no cwd")
        );
        dispatch_line(
            &shared,
            &serde_json::to_string(&HostFrame::HostFacts {
                core_path: "C:/tools/tabit-core.exe".to_string(),
                cwd: "D:/work/project".to_string(),
            })
            .expect("host facts serialize"),
            &Arc::new(Vec::new()),
            &Arc::new(Vec::new()),
        );
        assert_eq!(
            ctx.cwd().expect("workspace cwd"),
            std::path::PathBuf::from("D:/work/project")
        );
        assert_eq!(
            ctx.core_path().expect("core executable"),
            "C:/tools/tabit-core.exe"
        );
    }

    /// The one-directional compatibility law (EXTENSIONS.md): a
    /// well-formed frame of a type this SDK predates is IGNORED — the
    /// host's additions need no bump. Returning at all is the
    /// assertion: the malformed path dies the process.
    #[test]
    fn an_unknown_frame_from_a_newer_host_is_tolerated() {
        let shared = shared();
        dispatch_line(
            &shared,
            "{\"type\":\"frame_from_a_newer_host\",\"payload\":{}}",
            &Arc::new(Vec::new()),
            &Arc::new(Vec::new()),
        );
    }

    #[tokio::test]
    async fn a_failing_consultation_is_absence_run_for_call_points() {
        let consults = [consult::<tabit_protocol::points::ToolCall, _, _>(
            |_ctx, _payload| async {
                Err::<tabit_protocol::points::CallVerdict, _>("boom".to_string())
            },
        )];
        let answer = consult_answer(
            "tool_call",
            &consults,
            Ctx::watch_context(shared()),
            json!({}),
        )
        .await;
        assert_eq!(
            answer,
            json!({"verdict": "run"}),
            "the neutral answer for a call point"
        );
    }

    #[tokio::test]
    async fn a_failing_consultation_is_absence_unit_for_result_points() {
        let consults = [consult::<tabit_protocol::points::ToolResult, _, _>(
            |_ctx, _payload| async { Err::<(), _>("boom".to_string()) },
        )];
        let answer = consult_answer(
            "tool_result",
            &consults,
            Ctx::watch_context(shared()),
            json!({}),
        )
        .await;
        assert!(answer.is_null(), "the neutral answer for a result point");
    }

    #[tokio::test]
    async fn an_unsubscribed_point_is_absence() {
        let answer =
            consult_answer("tool_call", &[], Ctx::watch_context(shared()), json!({})).await;
        assert_eq!(
            answer,
            json!({"verdict": "run"}),
            "absence is the neutral answer"
        );
    }

    #[tokio::test]
    async fn the_answer_serializes_from_the_shared_type() {
        let consults = [consult::<tabit_protocol::points::ToolCall, _, _>(
            |_ctx, _payload| async {
                Ok(tabit_protocol::points::CallVerdict::Skip {
                    message: "not tonight".to_string(),
                })
            },
        )];
        let answer = consult_answer(
            "tool_call",
            &consults,
            Ctx::watch_context(shared()),
            json!({}),
        )
        .await;
        assert_eq!(
            answer,
            json!({"verdict": "skip", "message": "not tonight"}),
            "the verdict rode the wire as its own type"
        );
    }

    /// The Both default's documented consequence, pinned: this
    /// extension's OWN asks are local speech and DO reach the
    /// answerers — distinguishable by their absent stream stamp —
    /// and an answerer may even answer one (first-wins; the author
    /// controls both sides).
    #[tokio::test]
    async fn the_extensions_own_ask_reaches_the_answerers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let shared = shared();
        let node = &shared.node;
        let (pipe_tx, mut pipe_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let pipe_writer = pipe_tx.clone();
        let stdio = Channel::line("host", move |line: &str| write_line(&pipe_writer, line));
        node.subscribe_channel_all(Locality::Local, &stdio);
        let seen = Arc::new(AtomicUsize::new(0));
        let poll = seen.clone();
        let answerer: ErasedWatch = Arc::new(move |_ctx, frame| {
            if matches!(frame.event, SessionEvent::InteractionRequest { .. })
                && frame.stream.is_none()
            {
                poll.fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(async {})
        });
        mount_card_surface(node, &shared, Arc::new(vec![answerer]));

        // The own ask: session-less (no stream stamp), local speech.
        let _promise = node.ask("call-9", None, "native:select_one", json!({}));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while seen.load(Ordering::SeqCst) < 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "the own ask never reached the answerers"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // And it still crossed to the host exactly once (the wildcard
        // owns the local door; the answerer is a callback, no
        // double-carry).
        let mut requests = 0;
        while let Ok(line) = pipe_rx.try_recv() {
            if line.contains("interaction_request") {
                requests += 1;
            }
        }
        assert_eq!(requests, 1, "the own ask crossed exactly once");
    }

    /// Review round 2's behavioral finding, pinned: the answerer
    /// hears the card's close from EITHER door — the death path's
    /// settle (the node's sweep minting it as local speech) must
    /// reach whoever surfaced the card, or an `on_ask` handler's UI
    /// holds a dead card open forever.
    #[tokio::test]
    async fn answerers_hear_the_swept_close() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tabit_protocol::StreamId;
        use tabit_wire::node::Inbound;

        let node = Arc::new(Node::new("test"));
        let (pipe_tx, mut pipe_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let pipe_writer = pipe_tx.clone();
        let stdio = Channel::line("host", move |line: &str| write_line(&pipe_writer, line));
        let layer = Channel::local("sdk", |_| {}, |_| {});
        node.subscribe_channel_all(Locality::Local, &stdio);
        let shared = Arc::new(Shared {
            node: node.clone(),
            stdio: stdio.clone(),
            layer,
            pipe: pipe_tx,
            tokens: Mutex::new(std::collections::HashMap::new()),
            core_path: Mutex::new(None),
            cwd: Mutex::new(None),
        });
        let heard = Arc::new(AtomicUsize::new(0));
        let poll = heard.clone();
        let answerer: ErasedWatch = Arc::new(move |_ctx, frame| {
            if matches!(frame.event, SessionEvent::InteractionSettled { .. }) {
                poll.fetch_add(1, Ordering::SeqCst);
            }
            Box::pin(async {})
        });
        mount_card_surface(&node, &shared, Arc::new(vec![answerer]));

        // The child's card arrives on its lane, then the lane dies:
        // the sweep announces the settle as LOCAL speech, and the
        // answerer (Both on the close) hears it.
        let lane = Channel::local("lane-1", |_| {}, |_| {});
        node.intake(
            &lane,
            Inbound::Event(EventFrame {
                stream: Some(StreamId::new("child-sess")),
                origin: None,
                ttl: None,
                event: SessionEvent::InteractionRequest {
                    id: "card-3".to_string(),
                    ui_type: "native:select_one".to_string(),
                    payload: json!({}),
                },
            }),
        );
        node.retract("lane-1", "the child died");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while heard.load(Ordering::SeqCst) < 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "the answerer never heard the swept close"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // No CARD crossed to the host. (The swept close rides the
        // stdio's local wildcard like every local settle and lands
        // at the host as the tolerated unknown-id drop — the
        // answerer heard it through Both, which is the assertion
        // above.)
        while let Ok(line) = pipe_rx.try_recv() {
            assert!(
                !line.contains("interaction_request"),
                "no card crossed: {line}"
            );
        }
    }

    /// The review round's latent break, pinned: a child's card
    /// arrives exactly as it crosses the wire — stamped with the
    /// child's session, origin carrying the CHILD's own asker (its
    /// node's ask stamped it before the card left) — and the lift
    /// carries it anyway. The origin-discriminating surface once
    /// dropped exactly this shape; the locality split makes the
    /// lift structural (remote arrivals cross, local speech does
    /// not). The settle crosses with it — the lift forwards the
    /// PAIR, never the request alone.
    #[test]
    fn a_childs_card_and_its_settle_surface_through_the_lift() {
        use tabit_protocol::StreamId;
        use tabit_wire::node::Inbound;

        let node = Arc::new(Node::new("test"));
        let (pipe_tx, mut pipe_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let pipe_writer = pipe_tx.clone();
        let stdio = Channel::line("host", move |line: &str| write_line(&pipe_writer, line));
        let layer = Channel::local("sdk", |_| {}, |_| {});
        node.subscribe_channel_all(Locality::Local, &stdio);
        let shared = Arc::new(Shared {
            node: node.clone(),
            stdio: stdio.clone(),
            layer,
            pipe: pipe_tx,
            tokens: Mutex::new(std::collections::HashMap::new()),
            core_path: Mutex::new(None),
            cwd: Mutex::new(None),
        });
        mount_card_surface(&node, &shared, Arc::new(Vec::new()));

        let lane = Channel::line("lane-1", |_| {});
        let card = EventFrame {
            stream: Some(StreamId::new("child-sess")),
            origin: Some("child-asker".to_string()),
            ttl: None,
            event: SessionEvent::InteractionRequest {
                id: "card-1".to_string(),
                ui_type: "native:select_one".to_string(),
                payload: json!({}),
            },
        };
        node.intake(&lane, Inbound::Event(card));
        let line = pipe_rx
            .blocking_recv()
            .expect("the child's card lifted to the host");
        assert!(
            line.contains("card-1"),
            "the lifted line is the card: {line}"
        );
        assert!(
            line.contains("child-sess"),
            "the stamp crossed verbatim: {line}"
        );

        // The child settles its ask: the close crosses by the same
        // declared pair — whoever carried the card carries its close.
        let settled = EventFrame {
            stream: Some(StreamId::new("child-sess")),
            origin: None,
            ttl: None,
            event: SessionEvent::InteractionSettled {
                id: "card-1".to_string(),
            },
        };
        node.intake(&lane, Inbound::Event(settled));
        let line = pipe_rx
            .blocking_recv()
            .expect("the child's settle lifted to the host");
        assert!(
            line.contains("interaction_settled"),
            "the close crossed: {line}"
        );

        // This extension's OWN ask (local speech) crosses by the
        // local subscription alone — never double-crossed by the
        // lift.
        let _promise = node.ask("call-1", None, "native:select_one", json!({}));
        let mut requests = 0;
        while let Ok(line) = pipe_rx.try_recv() {
            if line.contains("interaction_request") {
                requests += 1;
            }
        }
        assert_eq!(requests, 1, "the own ask crossed exactly once");
    }

    /// The fresh-eye review's kill path, pinned: a card the HOST
    /// mirrored down (an extension watching the ask kind) arrives ON
    /// the stdio — the ingress law skips the arrival channel, so
    /// nothing bounces back. A callback lift would echo it, and the
    /// echo re-registers a live ask id at the host: the mint law
    /// killing an extension that did nothing but watch a kind.
    #[test]
    fn a_host_mirrored_card_never_bounces_back() {
        use tabit_protocol::StreamId;
        use tabit_wire::node::Inbound;

        let node = Arc::new(Node::new("test"));
        let (pipe_tx, mut pipe_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let pipe_writer = pipe_tx.clone();
        let stdio = Channel::line("host", move |line: &str| write_line(&pipe_writer, line));
        let layer = Channel::local("sdk", |_| {}, |_| {});
        node.subscribe_channel_all(Locality::Local, &stdio);
        let shared = Arc::new(Shared {
            node: node.clone(),
            stdio: stdio.clone(),
            layer,
            pipe: pipe_tx,
            tokens: Mutex::new(std::collections::HashMap::new()),
            core_path: Mutex::new(None),
            cwd: Mutex::new(None),
        });
        mount_card_surface(&node, &shared, Arc::new(Vec::new()));

        // The mirror: the host's own card, arriving on the stdio.
        let mirrored = EventFrame {
            stream: Some(StreamId::new("host-sess")),
            origin: None,
            ttl: None,
            event: SessionEvent::InteractionRequest {
                id: "card-9".to_string(),
                ui_type: "native:select_one".to_string(),
                payload: json!({}),
            },
        };
        node.intake(&stdio, Inbound::Event(mirrored));
        assert!(
            pipe_rx.try_recv().is_err(),
            "the mirrored card did not bounce back to the host"
        );

        // A settle mirrored the same way stays put too.
        let settled = EventFrame {
            stream: Some(StreamId::new("host-sess")),
            origin: None,
            ttl: None,
            event: SessionEvent::InteractionSettled {
                id: "card-9".to_string(),
            },
        };
        node.intake(&stdio, Inbound::Event(settled));
        assert!(
            pipe_rx.try_recv().is_err(),
            "the mirrored settle did not bounce back to the host"
        );
    }

    /// The answerer mode crosses NOTHING (the owner's pairing rule:
    /// no forwarded ask, no forwarded settle — the host never saw
    /// the card, so its settle has nothing to close there). The
    /// answerers hear the pair.
    #[tokio::test]
    async fn answerer_mode_hears_the_pair_and_crosses_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tabit_protocol::StreamId;
        use tabit_wire::node::Inbound;

        let node = Arc::new(Node::new("test"));
        let (pipe_tx, mut pipe_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let pipe_writer = pipe_tx.clone();
        let stdio = Channel::line("host", move |line: &str| write_line(&pipe_writer, line));
        let layer = Channel::local("sdk", |_| {}, |_| {});
        node.subscribe_channel_all(Locality::Local, &stdio);
        let shared = Arc::new(Shared {
            node: node.clone(),
            stdio: stdio.clone(),
            layer,
            pipe: pipe_tx,
            tokens: Mutex::new(std::collections::HashMap::new()),
            core_path: Mutex::new(None),
            cwd: Mutex::new(None),
        });
        let heard = Arc::new(AtomicUsize::new(0));
        let poll = heard.clone();
        let answerer: ErasedWatch = Arc::new(move |_ctx, _frame| {
            let sink = heard.clone();
            Box::pin(async move {
                sink.fetch_add(1, Ordering::SeqCst);
            })
        });
        mount_card_surface(&node, &shared, Arc::new(vec![answerer]));

        let lane = Channel::line("lane-1", |_| {});
        node.intake(
            &lane,
            Inbound::Event(EventFrame {
                stream: Some(StreamId::new("child-sess")),
                origin: None,
                ttl: None,
                event: SessionEvent::InteractionRequest {
                    id: "card-2".to_string(),
                    ui_type: "native:select_one".to_string(),
                    payload: json!({}),
                },
            }),
        );
        node.intake(
            &lane,
            Inbound::Event(EventFrame {
                stream: Some(StreamId::new("child-sess")),
                origin: None,
                ttl: None,
                event: SessionEvent::InteractionSettled {
                    id: "card-2".to_string(),
                },
            }),
        );
        // Both dispatches ran synchronously inside intake; the pipe's
        // state is final — nothing crossed in either direction.
        assert!(
            pipe_rx.try_recv().is_err(),
            "the answerer mode crossed nothing to the host"
        );
        // The answerers heard the pair (their tasks run on this
        // test's reactor; poll briefly for both).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while poll.load(Ordering::SeqCst) < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "the answerers never heard the pair"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            pipe_rx.try_recv().is_err(),
            "still nothing crossed after the answerers ran"
        );
    }

    /// The shared surface over an OPEN pipe — the tool-lane tests
    /// read what crossed instead of dropping it.
    fn shared_with_pipe() -> (Arc<Shared>, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let node = Arc::new(Node::new("test"));
        let (pipe_tx, pipe_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let pipe_writer = pipe_tx.clone();
        let stdio = Channel::line("host", move |line: &str| write_line(&pipe_writer, line));
        let layer = Channel::local("sdk", |_| {}, |_| {});
        (
            Arc::new(Shared {
                node,
                stdio,
                layer,
                pipe: pipe_tx,
                tokens: Mutex::new(std::collections::HashMap::new()),
                core_path: Mutex::new(None),
                cwd: Mutex::new(None),
            }),
            pipe_rx,
        )
    }

    async fn next_pipe_line(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> String {
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("a line crossed the pipe")
            .expect("the pipe lives")
    }

    /// Drive one authorization through the real guest hold/intake path,
    /// answering the request that actually crossed the pipe.
    async fn authorization_with_reply(
        paths: Vec<String>,
        result: Option<Value>,
        error: Option<String>,
    ) -> Result<Vec<ModificationDecision>, String> {
        let (shared, mut pipe_rx) = shared_with_pipe();
        let ctx = Ctx {
            correlation: Some("call-auth".to_string()),
            token: CancellationToken::new(),
            shared: shared.clone(),
        };
        let expected_paths = paths.clone();
        let pending = tokio::spawn(async move { ctx.authorize_modifications(paths).await });
        let line = next_pipe_line(&mut pipe_rx).await;
        let request_id = match serde_json::from_str::<ExtFrame>(&line).expect("request frame") {
            ExtFrame::ServiceRequest {
                request_id,
                call_id,
                verb: ServiceVerb::AuthorizeModifications { paths },
            } => {
                assert_eq!(call_id, "call-auth");
                assert_eq!(paths, expected_paths);
                request_id
            }
            _ => panic!("authorization emitted the wrong frame: {line}"),
        };
        let response = HostFrame::ServiceResponse {
            request_id,
            result,
            error,
        };
        dispatch_line(
            &shared,
            &serde_json::to_string(&response).expect("response serializes"),
            &Arc::new(Vec::new()),
            &Arc::new(Vec::new()),
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), pending)
            .await
            .expect("authorization resolves")
            .expect("authorization task joins")
    }

    #[tokio::test]
    async fn modification_authorization_returns_typed_decisions_in_order() {
        let decisions = authorization_with_reply(
            vec![
                "src/lib.rs".to_string(),
                "README.md".to_string(),
                "Cargo.toml".to_string(),
            ],
            Some(json!({
                "decisions": [
                    {"decision": "allow"},
                    {"decision": "deny", "reason": "protected"},
                    {"decision": "deny"},
                ]
            })),
            None,
        )
        .await
        .expect("valid decisions");
        assert_eq!(
            decisions,
            vec![
                ModificationDecision::Allow,
                ModificationDecision::Deny {
                    reason: Some("protected".to_string()),
                },
                ModificationDecision::Deny { reason: None },
            ]
        );
    }

    #[tokio::test]
    async fn modification_authorization_requires_an_invocation_correlation() {
        let (shared, mut pipe_rx) = shared_with_pipe();
        let error = Ctx::watch_context(shared)
            .authorize_modifications(vec!["src/lib.rs".to_string()])
            .await
            .expect_err("a watch cannot authorize modifications");
        assert!(error.contains("call correlation"), "{error}");
        assert!(
            pipe_rx.try_recv().is_err(),
            "the rejected request never crossed the pipe"
        );
    }

    #[tokio::test]
    async fn modification_authorization_preserves_service_errors() {
        let error = authorization_with_reply(
            vec!["src/lib.rs".to_string()],
            None,
            Some("policy service unavailable".to_string()),
        )
        .await
        .expect_err("the service failed");
        assert_eq!(error, "policy service unavailable");
    }

    #[tokio::test]
    async fn modification_authorization_rejects_missing_and_malformed_results() {
        let error = authorization_with_reply(vec!["src/lib.rs".to_string()], None, None)
            .await
            .expect_err("a missing result is not an allow");
        assert!(
            error.contains("malformed authorize_modifications response"),
            "{error}"
        );

        let malformed = [
            json!({}),
            json!({"decisions": null}),
            json!({"decisions": [{}]}),
            json!({"decisions": [{"decision": "maybe"}]}),
            json!({"decisions": [{"decision": "deny", "reason": 7}]}),
            json!({"decisions": [{"decision": "allow", "reason": "unexpected"}]}),
            json!({"decisions": [{"decision": "allow"}], "extra": true}),
        ];
        for result in malformed {
            let error = authorization_with_reply(
                vec!["src/lib.rs".to_string()],
                Some(result.clone()),
                None,
            )
            .await
            .expect_err("malformed decisions must fail closed");
            assert!(
                error.contains("malformed authorize_modifications response"),
                "{result}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn modification_authorization_rejects_wrong_length_results() {
        for decisions in [
            vec![],
            vec![json!({"decision": "allow"}), json!({"decision": "allow"})],
        ] {
            let error = authorization_with_reply(
                vec!["src/lib.rs".to_string()],
                Some(json!({"decisions": decisions})),
                None,
            )
            .await
            .expect_err("a decision count mismatch is not an allow");
            assert!(error.contains("decisions for 1 paths"), "{error}");
        }
    }

    #[tokio::test]
    async fn cancellation_abandons_an_authorization_wait_without_accepting_a_late_answer() {
        let (shared, mut pipe_rx) = shared_with_pipe();
        let token = CancellationToken::new();
        let ctx = Ctx {
            correlation: Some("call-auth".to_string()),
            token: token.clone(),
            shared: shared.clone(),
        };
        let pending = ctx.authorize_modifications(vec!["src/lib.rs".to_string()]);
        let answer = async {
            let line = next_pipe_line(&mut pipe_rx).await;
            let request_id = match serde_json::from_str::<ExtFrame>(&line).expect("request frame") {
                ExtFrame::ServiceRequest { request_id, .. } => request_id,
                _ => panic!("authorization emitted the wrong frame: {line}"),
            };
            // Make cancellation and the reply ready together. The
            // service wait's cancellation-first bias must win.
            token.cancel();
            dispatch_line(
                &shared,
                &serde_json::to_string(&HostFrame::ServiceResponse {
                    request_id,
                    result: Some(json!({"decisions": [{"decision": "allow"}]})),
                    error: None,
                })
                .expect("response serializes"),
                &Arc::new(Vec::new()),
                &Arc::new(Vec::new()),
            );
        };
        let (result, ()) = tokio::join!(pending, answer);
        assert!(
            result
                .expect_err("cancellation wins over the simultaneous allow")
                .contains("cancelled")
        );
    }

    #[tokio::test]
    async fn an_already_cancelled_authorization_never_crosses_the_pipe() {
        let (shared, mut pipe_rx) = shared_with_pipe();
        let token = CancellationToken::new();
        token.cancel();
        let error = Ctx {
            correlation: Some("call-auth".to_string()),
            token,
            shared,
        }
        .authorize_modifications(vec!["src/lib.rs".to_string()])
        .await
        .expect_err("a pre-cancelled invocation cannot authorize");
        assert!(error.contains("cancelled"), "{error}");
        assert!(
            pipe_rx.try_recv().is_err(),
            "the cancelled request never crossed the pipe"
        );
    }

    #[tokio::test]
    async fn a_late_response_to_a_cancelled_authorization_is_a_definite_miss() {
        let (shared, mut pipe_rx) = shared_with_pipe();
        let token = CancellationToken::new();
        let ctx = Ctx {
            correlation: Some("call-auth".to_string()),
            token: token.clone(),
            shared: shared.clone(),
        };
        let pending = tokio::spawn(async move {
            ctx.authorize_modifications(vec!["src/lib.rs".to_string()])
                .await
        });
        let line = next_pipe_line(&mut pipe_rx).await;
        let request_id = match serde_json::from_str::<ExtFrame>(&line).expect("request frame") {
            ExtFrame::ServiceRequest { request_id, .. } => request_id,
            _ => panic!("authorization emitted the wrong frame: {line}"),
        };
        token.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), pending)
            .await
            .expect("cancellation releases the guest wait")
            .expect("authorization task joins");
        let outcome = shared.node.answer(
            &request_id,
            KIND_SERVICE_RESPONSE,
            Box::new(ServiceReply {
                result: Some(json!({"decisions": [{"decision": "allow"}]})),
                error: None,
            }),
        );
        assert!(
            matches!(outcome, tabit_wire::node::AnswerOutcome::Missed),
            "the cancelled request was discarded before the late allow"
        );
    }

    /// A call for an undeclared tool answers its error over the pipe
    /// and leaves no token behind — the host/extension drift shape a
    /// plain name typo reaches.
    #[tokio::test]
    async fn an_undeclared_tool_answers_its_error_and_sweeps_clean() {
        let (shared, mut pipe_rx) = shared_with_pipe();
        run_call(
            &shared,
            "call-1".to_string(),
            "missing".to_string(),
            json!({}),
            &[],
        )
        .await;
        let line = next_pipe_line(&mut pipe_rx).await;
        assert!(
            line.contains("this extension serves no tool `missing`"),
            "the error names the drift: {line}"
        );
        assert!(
            sdk_lock(&shared.tokens).is_empty(),
            "the refused call leaked no token entry"
        );
    }

    /// A body returning Err is the error result (the misnamed clash
    /// contract test pins the two-process handshake, not this arm).
    #[tokio::test]
    async fn a_failing_body_is_an_error_result_not_a_hang() {
        let (shared, mut pipe_rx) = shared_with_pipe();
        let tools = [tool("boom", "explodes", json!({}), |_args, _ctx| async {
            Err::<Output, _>("the body refused".to_string())
        })];
        run_call(
            &shared,
            "call-2".to_string(),
            "boom".to_string(),
            json!({}),
            &tools,
        )
        .await;
        let line = next_pipe_line(&mut pipe_rx).await;
        assert!(
            line.contains("the body refused") && line.contains("error"),
            "the body's error rode the result: {line}"
        );
        assert!(
            line.contains(r#""report":""#),
            "a failed body reports nothing: {line}"
        );
    }

    /// A panicking body is the error result — the pipe never hangs on
    /// a broken body (the crash-isolation ruling's call arm).
    #[tokio::test]
    async fn a_panicking_body_is_an_error_result_not_a_hang() {
        let (shared, mut pipe_rx) = shared_with_pipe();
        async fn exploding(_args: Value, _ctx: Ctx) -> Result<Output, String> {
            panic!("kaboom");
        }
        let tools = [tool("explode", "panics", json!({}), exploding)];
        run_call(
            &shared,
            "call-3".to_string(),
            "explode".to_string(),
            json!({}),
            &tools,
        )
        .await;
        let line = next_pipe_line(&mut pipe_rx).await;
        assert!(
            line.contains("the tool body panicked") && line.contains("kaboom"),
            "the panic note rode the error result: {line}"
        );
    }

    /// The answerer mode's ANSWERING half: an `on_ask` body answers a
    /// child's card by id, the response rides the transit entry home
    /// down the asking child's lane, and the answering node announces
    /// the settle it resolved (the node primitive is pinned in
    /// tabit-wire; this is the SDK surface over it).
    #[tokio::test]
    async fn an_on_ask_body_answers_the_card_and_the_response_rides_home() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tabit_protocol::StreamId;
        use tabit_wire::node::Inbound;

        let node = Arc::new(Node::new("test"));
        let (pipe_tx, mut pipe_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let pipe_writer = pipe_tx.clone();
        let stdio = Channel::line("host", move |line: &str| write_line(&pipe_writer, line));
        let layer = Channel::local("sdk", |_| {}, |_| {});
        node.subscribe_channel_all(Locality::Local, &stdio);
        let shared = Arc::new(Shared {
            node: node.clone(),
            stdio: stdio.clone(),
            layer,
            pipe: pipe_tx,
            tokens: Mutex::new(std::collections::HashMap::new()),
            core_path: Mutex::new(None),
            cwd: Mutex::new(None),
        });
        let answered = Arc::new(AtomicUsize::new(0));
        let poll = answered.clone();
        let answerer: ErasedWatch = Arc::new(move |ctx, frame| {
            let sink = poll.clone();
            Box::pin(async move {
                if let SessionEvent::InteractionRequest { id, .. } = &frame.event {
                    sink.fetch_add(1, Ordering::SeqCst);
                    ctx.answer(id, json!({"selected": ["Allow"]}));
                }
            })
        });
        mount_card_surface(&node, &shared, Arc::new(vec![answerer]));

        // The child's lane: its write callback IS the child's stdin.
        let home: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = home.clone();
        let lane = Channel::line("lane-9", move |line: &str| {
            sink.lock().expect("test lock").push(line.to_string());
        });
        node.intake(
            &lane,
            Inbound::Event(EventFrame {
                stream: Some(StreamId::new("child-sess")),
                origin: None,
                ttl: None,
                event: SessionEvent::InteractionRequest {
                    id: "card-9".to_string(),
                    ui_type: "native:select_one".to_string(),
                    payload: json!({"title": "proceed?"}),
                },
            }),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let lines = home.lock().expect("test lock").clone();
            if lines.iter().any(|l| l.contains("card-9")) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the answer never rode the child's lane: {lines:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let home = home.lock().expect("test lock").clone();
        let response = home
            .iter()
            .find(|l| l.contains("card-9"))
            .expect("the response line");
        assert!(
            response.contains("Allow"),
            "the answerer's payload rode verbatim: {response}"
        );
        assert_eq!(answered.load(Ordering::SeqCst), 1, "one ask, one answer");
        // No settle announces here, by the card-pair ruling: the
        // ORIGIN (the asking child) announces the close when the
        // answer reaches it — the answerer claims the table, never
        // the card's close vocabulary. The settle surfacing is the
        // lift tests' pin.
        assert!(
            pipe_rx.try_recv().is_err(),
            "the answer crossed nothing else to the host"
        );
    }

    #[test]
    fn the_unknown_line_verdict_ignores_only_frames_this_sdk_predates() {
        // The one-directional law: a well-formed frame of an unknown
        // type is the host-from-the-future case — ignored.
        assert!(unknown_line_verdict(r#"{"type":"future_frame","x":1}"#).is_ok());
        // The malformed still die: invalid JSON...
        assert!(unknown_line_verdict("not json").is_err());
        // ...a frame with no type tag...
        assert!(unknown_line_verdict(r#"{"x":1}"#).is_err());
        // ...and a KNOWN tag with a broken payload — a broken host is
        // a contract break, never an ignore (a host-lane tag, a
        // command tag, and an event tag each stand for their table).
        assert!(unknown_line_verdict(r#"{"type":"tool_call"}"#).is_err());
        assert!(unknown_line_verdict(r#"{"type":"message"}"#).is_err());
        assert!(unknown_line_verdict(r#"{"type":"run_failed"}"#).is_err());
    }
}
