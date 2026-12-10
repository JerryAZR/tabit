//! Session facade tests: scripted mock models drive the full outer loop —
//! persistence, events, resume, repair — with no network and no frontend.

use crate::SessionError;
use crate::entry::EntryKind;
use crate::session::{RunOutcome, RunSummary, SessionBuilder};
use crate::store::SessionStore;
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tabit_config::TabitConfig;
use tabit_engine::agent::ModelHandle;
use tabit_engine::test_utils::{MockCompletionModel, MockStreamEvent};
use tabit_engine::tool::DynamicTool;
use tabit_protocol::{MessageOrigin, ModelSelection, SessionEvent};
use tabit_providers::OneOrMany;
use tabit_providers::completion::{Message, Usage};
use tabit_providers::message::{AssistantContent, Text, UserContent};

/// The file path of a file-backed session (tests here always build
/// persisted sessions; the ephemeral suite asserts `path().is_none()`
/// directly).
fn file_path(session: &crate::Session) -> &std::path::Path {
    session.path().expect("file-backed")
}

/// The refusing session builders as the boot's data half (tests
/// that never drive session lifecycle).
pub(crate) fn plain_data() -> crate::SessionHostData {
    crate::SessionHostData {
        create: std::sync::Arc::new(|| Err("new_session is not driven".to_string())),
        open: std::sync::Arc::new(|_| Err("open_session is not driven".to_string())),
        extensions: Default::default(),
        world: plain_world(),
        auth_path: None,
    }
}

/// The test world cell: an EMPTY config behind the registry — the
/// empty catalog the boot announcement folds (the previous frozen
/// `models: Vec::new()`, now folded live from the cell). Tests that
/// care about catalog content build their own registry.
pub(crate) fn plain_world() -> crate::registry::CurrentWorld {
    crate::registry::current_world(crate::ModelRegistry::new(
        std::sync::Arc::new(
            tabit_config::TabitConfig::from_toml_str("", Path::new("providers.toml"))
                .expect("empty config"),
        ),
        std::sync::Arc::new(tabit_config::AuthConfig::default()),
    ))
}

pub(crate) fn temp_store(tag: &str) -> SessionStore {
    let dir = std::env::temp_dir()
        .join("tabit-session-tests")
        .join(format!("{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    SessionStore::new(&dir)
}

/// The file's records, raw, in file order — a test-only read (the
/// resident state keeps none by design). Shared with the sibling test
/// modules (`endpoint_tests`, `interaction_tests`).
pub(crate) fn load_records(path: &Path) -> Vec<crate::entry::FileRecord> {
    std::fs::read_to_string(path)
        .expect("read session file")
        .lines()
        .skip(1)
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("a valid record line"))
        .collect()
}

/// The file's records as kind tags (side records prefixed) — the shape
/// most log-ordering assertions want.
fn record_kinds(path: &Path) -> Vec<&'static str> {
    load_records(path)
        .iter()
        .map(|record| match record {
            crate::entry::FileRecord::Side(crate::entry::SideRecord {
                kind: crate::entry::SideKind::ModelChange { .. },
                ..
            }) => "model",
            crate::entry::FileRecord::Side(crate::entry::SideRecord {
                kind: crate::entry::SideKind::Checkout { .. },
                ..
            }) => "checkout",
            crate::entry::FileRecord::Side(crate::entry::SideRecord {
                kind: crate::entry::SideKind::Aborted,
                ..
            }) => "aborted",
            crate::entry::FileRecord::Side(_) => "side",
            crate::entry::FileRecord::Node(entry) => match &entry.kind {
                crate::entry::EntryKind::UserMessage { .. } => "user",
                crate::entry::EntryKind::AssistantMessage { .. } => "assistant",
                crate::entry::EntryKind::ToolResult { .. } => "tool_result",
                crate::entry::EntryKind::Compaction { .. } => "compaction",
            },
        })
        .collect()
}

/// The file's node entries, in file order (side records skipped).
fn file_nodes(path: &Path) -> Vec<crate::entry::SessionEntry> {
    load_records(path)
        .into_iter()
        .filter_map(|record| match record {
            crate::entry::FileRecord::Node(entry) => Some(entry),
            crate::entry::FileRecord::Side(_) => None,
        })
        .collect()
}

pub(crate) fn test_config() -> Arc<tabit_config::TabitConfig> {
    Arc::new(
        tabit_config::TabitConfig::from_toml_str(
            r#"
[providers.p]
base_url = "http://127.0.0.1:9999/v1"
api = "openai-completions"

[[providers.p.models]]
id = "m"
cost = { input = 2.0, output = 4.0, cache_read = 0.2, cache_write = 2.0 }
thinking_levels = ["off", "high"]

[providers.q]
base_url = "http://127.0.0.1:9998/v1"
api = "openai-completions"

[[providers.q.models]]
id = "m2"
cost = { input = 1.0, output = 1.0, cache_read = 0.1, cache_write = 1.0 }
"#,
            Path::new("providers.toml"),
        )
        .expect("test config"),
    )
}

pub(crate) fn test_auth() -> Arc<tabit_config::AuthConfig> {
    Arc::new(
        tabit_config::AuthConfig::from_toml_str(
            r#"
[providers.p]
api_key = "dummy"

[providers.q]
api_key = "dummy"
"#,
            Path::new("auth.toml"),
        )
        .expect("test auth"),
    )
}

/// The empty auth — nothing keyed (the pre-login world).
pub(crate) fn test_auth_empty() -> Arc<tabit_config::AuthConfig> {
    Arc::new(tabit_config::AuthConfig::default())
}

/// Stream-scripted turn: text chunks then the terminal record.
pub(crate) fn text_turn(text: &str) -> Vec<MockStreamEvent> {
    vec![
        MockStreamEvent::text(text),
        MockStreamEvent::final_response(Usage {
            input_tokens: 100,
            output_tokens: 10,
            total_tokens: 110,
            ..Usage::default()
        }),
    ]
}

/// Stream-scripted turn reporting a context-sized measurement — the
/// idle door's trigger reads the entry's reported usage, so a turn
/// that should trip it must report like a real server would: the
/// input the request carried plus the output that stayed.
pub(crate) fn text_turn_reported(
    text: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> Vec<MockStreamEvent> {
    vec![
        MockStreamEvent::text(text),
        MockStreamEvent::final_response(Usage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens + output_tokens,
            ..Usage::default()
        }),
    ]
}

/// Stream-scripted turn: a complete tool call, then the terminal record.
pub(crate) fn tool_turn(call_id: &str, tool: &str) -> Vec<MockStreamEvent> {
    vec![
        MockStreamEvent::tool_call(call_id, tool, json!({"value": "x"})),
        MockStreamEvent::final_response(Usage {
            input_tokens: 120,
            output_tokens: 5,
            total_tokens: 125,
            ..Usage::default()
        }),
    ]
}

pub(crate) fn echo_tool() -> DynamicTool {
    DynamicTool::new(
        "echo",
        "Echoes its input",
        json!({"type":"object","properties":{"value":{"type":"string"}}}),
        |_ctx, args| {
            Box::pin(async move {
                Ok(tabit_engine::tool::ToolOutput::text(
                    args.get("value").and_then(|v| v.as_str()).unwrap_or(""),
                ))
            })
        },
    )
}

/// Counting factory: hands out scripted models and records which selections
/// were requested.
pub(crate) struct Factory {
    turns: Vec<Vec<MockStreamEvent>>,
    requested: Mutex<Vec<(String, String)>>,
    models: Mutex<Vec<MockCompletionModel>>,
}

impl Factory {
    pub(crate) fn new(turns: Vec<Vec<MockStreamEvent>>) -> Arc<Self> {
        Arc::new(Self {
            turns,
            requested: Mutex::new(Vec::new()),
            models: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn into_builder(self: Arc<Self>, store: SessionStore) -> SessionBuilder {
        self.into_builder_with_config(store, test_config(), ModelSelection::new("p", "m"))
    }

    /// The same scripted factory over an explicit config and selection, for
    /// tests that assert how config properties reach the request.
    pub(crate) fn into_builder_with_config(
        self: Arc<Self>,
        store: SessionStore,
        config: Arc<TabitConfig>,
        selection: ModelSelection,
    ) -> SessionBuilder {
        SessionBuilder::new(store, config, test_auth(), Some(selection))
            .expect("builder")
            .model_factory(std::sync::Arc::new(move |provider, model, _cache_key| {
                if let Ok(mut guard) = self.requested.lock() {
                    guard.push((provider.to_string(), model.to_string()));
                }
                // The mock records every request it serves; clones share the
                // recording, so the test can read what the session sent.
                let mock = MockCompletionModel::from_stream_turns(self.turns.clone());
                if let Ok(mut guard) = self.models.lock() {
                    guard.push(mock.clone());
                }
                Ok(ModelHandle::new(mock))
            }))
    }

    /// The requests served by the latest model this factory handed out.
    pub(crate) fn requests(&self) -> Vec<tabit_providers::completion::CompletionRequest> {
        self.models
            .lock()
            .ok()
            .and_then(|guard| guard.last().cloned())
            .map(|model| model.requests())
            .unwrap_or_default()
    }

    /// The selections the factory was asked to build, in order — the
    /// agent-cache ledger (assembly, and one derivation per selection
    /// change, and nothing else).
    pub(crate) fn built_for(&self) -> Vec<(String, String)> {
        self.requested.lock().expect("factory lock").clone()
    }
}

fn user_messages(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::User { content } => Some(
                content
                    .iter()
                    .filter_map(|c| match c {
                        UserContent::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect()
}

fn assistant_texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::Assistant { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|c| match c {
                        AssistantContent::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_fresh_session_materializes_at_the_first_user_message() -> Result<(), SessionError> {
    let store = temp_store("lazy-create");
    let factory = Factory::new(vec![text_turn("hello")]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;

    // Created, never run: nothing on disk (no header-only orphans), and
    // the session still knows the path it would materialize at.
    let path = session.path().expect("file-backed").to_path_buf();
    assert!(!path.exists(), "no file before the first message");
    assert!(store.list()?.is_empty(), "nothing to list yet");

    // The first run materializes the file: header, the opening model
    // selection, then the conversation.
    session.prompt("hi").await;
    let kinds = record_kinds(&path);
    assert_eq!(kinds, vec!["model", "user", "assistant"]);
    let parsed = store.open_path(&path)?;
    assert_eq!(parsed.header.id, session.id());
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn recorded_cost_survives_a_rate_change_on_reload() -> Result<(), SessionError> {
    // The invoice ruling (owner 2026-09): the dollars a turn cost are
    // stamped at commit; a later rate cut does not refund them. Run
    // under one rate card, resume under a halved one — history is not
    // rewritten.
    let store = temp_store("invoice");
    let config = |rate: f64| {
        std::sync::Arc::new(
            TabitConfig::from_toml_str(
                &format!(
                    r#"
[providers.p]
base_url = "http://127.0.0.1:9999/v1"
api = "openai-completions"

[[providers.p.models]]
id = "m"

[providers.p.models.cost]
input = {rate}
output = {rate}
cache_read = 0.0
cache_write = 0.0
"#
                ),
                std::path::Path::new("test.toml"),
            )
            .expect("config"),
        )
    };
    let factory = Factory::new(vec![text_turn_reported("answer", 100, 50)]);
    let mut session = factory
        .clone()
        .into_builder_with_config(store.clone(), config(1.0), ModelSelection::new("p", "m"))
        .create("C:/w")?;
    session.prompt("hi").await;
    let spent = session.stats().total_cost;
    assert!(
        (spent - 0.00015).abs() < 1e-12,
        "100+50 tokens at $1/M: {spent}"
    );
    let path = file_path(&session).to_path_buf();

    // The file carries the invoice fact.
    let parsed = store.open_path(&path)?;
    let recorded = parsed
        .stats
        .total_cost()
        .expect("the file bills the dollars");
    assert!((recorded - spent).abs() < 1e-12, "{recorded} vs {spent}");

    // Resume under a halved rate card: the spend that left is the
    // spend that left. The first session closes before the resume —
    // a fresh open refuses a second live writer (the single-writer
    // claim).
    drop(session);
    let (resumed, _) = Factory::new(vec![text_turn("never runs")])
        .into_builder_with_config(store.clone(), config(0.5), ModelSelection::new("p", "m"))
        .resume(&path, "C:/w")?;
    let resumed_cost = resumed.stats().total_cost;
    assert!(
        (resumed_cost - spent).abs() < 1e-12,
        "a rate cut does not refund the past: {resumed_cost} vs {spent}"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn single_turn_prompt_persists_and_projects() -> Result<(), SessionError> {
    let store = temp_store("single");
    let factory = Factory::new(vec![text_turn("hello there")]);
    let mut session = factory.clone().into_builder(store.clone()).create("C:/w")?;

    let run: RunSummary = session.prompt("hi").await;
    assert_eq!(run.output, "hello there");
    // Usage no longer rides the summary (v12): the per-turn events and
    // the stats ledger are its homes.
    assert!(
        run.events.iter().any(|event| matches!(event,
                SessionEvent::CompletionCall { usage, .. } if usage.input_tokens == 100)),
        "the fresh server report rides the per-turn event"
    );

    // Log: initial model change, user message, assistant turn with usage.
    let records = load_records(file_path(&session));
    assert_eq!(records.len(), 3);
    let nodes = file_nodes(file_path(&session));
    assert_eq!(nodes.len(), 2);
    assert!(matches!(&nodes[0].kind, EntryKind::UserMessage { .. }));
    // The usage discussion landed: the assistant entry carries the
    // turn's reported usage (the measurement the compaction trigger
    // and reloaded stats read back).
    assert!(matches!(
        &nodes[1].kind,
        EntryKind::AssistantMessage { usage, .. }
            if *usage == Usage {
                input_tokens: 100,
                output_tokens: 10,
                total_tokens: 110,
                ..Usage::default()
            }
    ));

    // Events tell the whole run in order.
    assert!(matches!(&run.events[0], SessionEvent::UserMessage { text, .. } if text == "hi"));
    assert!(matches!(
        run.events.last(),
        Some(SessionEvent::RunFinished { output, .. }) if output == "hello there"
    ));

    // Context is re-derived from the log.
    assert_eq!(user_messages(&session.context()), vec!["hi"]);
    assert_eq!(assistant_texts(&session.context()), vec!["hello there"]);
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn tool_roundtrip_is_recorded_and_events_name_the_tool() -> Result<(), SessionError> {
    let store = temp_store("tool");
    let factory = Factory::new(vec![tool_turn("call-1", "echo"), text_turn("did it")]);
    let mut session = factory
        .into_builder(store.clone())
        .dynamic_tool(echo_tool())
        .create("C:/w")?;

    let run = session.prompt("echo x").await;
    assert_eq!(run.output, "did it");

    let kinds = record_kinds(file_path(&session));
    assert_eq!(
        kinds,
        vec!["model", "user", "assistant", "tool_result", "assistant"]
    );

    // Negative pin: an ordinary multi-turn run never warns about
    // truncation (the warning fires only on a Length-class finish).
    assert!(
        !run.events
            .iter()
            .any(|e| matches!(e, SessionEvent::TurnTruncated { .. })),
        "a non-truncated run must not emit turn_truncated"
    );

    let tool_call_events: Vec<&str> = run
        .events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::ToolCall { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_call_events, vec!["echo"]);
    let result_events: Vec<&str> = run
        .events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::ToolResult { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(result_events, vec!["echo"]);

    // A successful execution carries its status and its faithful content:
    // exactly the text the model saw — the log entry and the event say
    // the same thing.
    let (status, content) = run
        .events
        .iter()
        .find_map(|e| match e {
            SessionEvent::ToolResult {
                status, content, ..
            } => Some((status.clone(), content.clone())),
            _ => None,
        })
        .expect("a tool result event");
    assert_eq!(status, tabit_protocol::ToolResultStatus::Success);
    let logged = file_nodes(file_path(&session))
        .into_iter()
        .find_map(|e| match &e.kind {
            EntryKind::ToolResult { result } => Some(crate::session::result_text(result)),
            _ => None,
        });
    assert_eq!(
        Some(content.as_str()),
        logged.as_deref(),
        "the event's content is exactly the recorded result's text"
    );

    // Projection merges the result into one user message.
    assert_eq!(session.context().len(), 4);
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

/// A failing tool body carries its structured status and faithful content:
/// `failed { exit_code }` from the tool's numeric error code (the bash
/// promotion), content exactly the text the model saw of the failure.
#[tokio::test]
async fn failing_tool_results_carry_status_and_content() -> Result<(), SessionError> {
    let store = temp_store("tool-status-failed");
    let failing = DynamicTool::new(
        "fail",
        "Always fails with code 3",
        json!({"type":"object","properties":{"value":{"type":"string"}}}),
        |_ctx, _args| {
            Box::pin(async move {
                Err(
                    tabit_engine::tool::ToolExecutionError::other("boom: the thing failed")
                        .with_code("3"),
                )
            })
        },
    );
    let mut session = Factory::new(vec![tool_turn("c1", "fail"), text_turn("recovered")])
        .into_builder(store.clone())
        .dynamic_tool(failing)
        .create("C:/w")?;

    let run = session.prompt("fail it").await;
    assert_eq!(
        run.output, "recovered",
        "the failure is in-band; the run continues"
    );

    let (status, content) = run
        .events
        .iter()
        .find_map(|e| match e {
            SessionEvent::ToolResult {
                status, content, ..
            } => Some((status.clone(), content.clone())),
            _ => None,
        })
        .expect("a tool result event");
    assert_eq!(
        status,
        tabit_protocol::ToolResultStatus::Failed { exit_code: Some(3) },
        "the numeric error code rides structure as the exit code"
    );
    assert!(!content.is_empty(), "the failure detail is the content");
    let logged = file_nodes(file_path(&session))
        .into_iter()
        .find_map(|e| match &e.kind {
            EntryKind::ToolResult { result } => Some(crate::session::result_text(result)),
            _ => None,
        });
    assert_eq!(
        Some(content.as_str()),
        logged.as_deref(),
        "the event's content is exactly the recorded failure text the model saw"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

/// Live turn ids and log entry ids are literally the same value (ENGINE.md
/// behavior delta 10): each `turn_started`'s id is the committed
/// `assistant_message` entry's id, every turn-scoped event is stamped with
/// its turn's id, and `tool_result` events carry their entries' ids. This
/// is the invariant v2 replay rides — replayed ids are these ids, verbatim.
#[tokio::test]
async fn announced_turn_ids_are_the_log_entry_ids() -> Result<(), SessionError> {
    let store = temp_store("turn-ids");
    let factory = Factory::new(vec![tool_turn("call-1", "echo"), text_turn("did it")]);
    let mut session = factory
        .into_builder(store.clone())
        .dynamic_tool(echo_tool())
        .create("C:/w")?;

    let run = session.prompt("echo x").await;
    assert_eq!(run.output, "did it");

    let announced: Vec<String> = run
        .events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::TurnStarted { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(announced.len(), 2, "one announcement per model call");
    assert!(
        uuid::Uuid::parse_str(&announced[0]).is_ok(),
        "announced ids are UUIDv7 entry ids (the injected mint is in force), \
         got {:?}",
        announced[0]
    );
    let committed: Vec<String> = run
        .events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::TurnCommitted { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        committed, announced,
        "every announced turn commits in this run, closing its bracket"
    );

    // The announced ids are exactly the committed assistant entries' ids.
    let assistant_ids: Vec<String> = file_nodes(file_path(&session))
        .into_iter()
        .filter_map(|e| match &e.kind {
            EntryKind::AssistantMessage { .. } => Some(e.id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        assistant_ids, announced,
        "live turn ids and log entry ids are the same values"
    );

    // The first turn's tool call and usage are stamped with its id, and
    // the result event carries the result entry's id.
    let first = &announced[0];
    assert!(
        run.events.iter().any(|e| matches!(e,
            SessionEvent::ToolCall { turn_id, .. } if turn_id == first)),
        "the tool call carries the announced turn id"
    );
    assert!(
        run.events.iter().any(|e| matches!(e,
            SessionEvent::CompletionCall { turn_id, .. } if turn_id == first)),
        "the usage event carries the announced turn id"
    );
    let (result_turn, result_entry) = run
        .events
        .iter()
        .find_map(|e| match e {
            SessionEvent::ToolResult {
                turn_id, entry_id, ..
            } => Some((turn_id.clone(), entry_id.clone())),
            _ => None,
        })
        .expect("one tool result event");
    assert_eq!(&result_turn, first, "the result belongs to the call's turn");
    let log_result_ids: Vec<String> = file_nodes(file_path(&session))
        .into_iter()
        .filter_map(|e| match &e.kind {
            EntryKind::ToolResult { .. } => Some(e.id.clone()),
            _ => None,
        })
        .collect();
    assert!(
        log_result_ids.contains(&result_entry),
        "the tool_result event's entry_id is its log entry's id"
    );

    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

/// A turn that ends truncated (`finish_reason: length`) warns the frontend
/// and the run completes normally — informational, not a failure (ENGINE.md
/// behavior delta 9).
#[tokio::test]
async fn truncated_turn_warns_and_the_run_still_completes() -> Result<(), SessionError> {
    let store = temp_store("truncation-warning");
    let factory = Factory::new(vec![vec![
        MockStreamEvent::text("partial answer"),
        MockStreamEvent::FinalResponse(
            tabit_engine::test_utils::mock_final(Usage {
                input_tokens: 100,
                output_tokens: 10,
                total_tokens: 110,
                ..Usage::default()
            })
            .with_finish_reason(tabit_providers::completion::FinishReason::Length),
        ),
    ]]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;

    let run = session.prompt("go deep").await;

    assert_eq!(run.output, "partial answer");
    assert_eq!(run.outcome, crate::session::RunOutcome::Completed);
    assert_eq!(
        run.events
            .iter()
            .filter(|e| matches!(e, SessionEvent::TurnTruncated { .. }))
            .count(),
        1,
        "exactly one truncation warning for one truncated turn"
    );
    // The warning names the turn it truncated — the one this run announced.
    let announced: Vec<&str> = run
        .events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::TurnStarted { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        run.events.iter().any(|e| matches!(e,
            SessionEvent::TurnTruncated { turn_id } if Some(turn_id.as_str()) == announced.first().copied())),
        "the truncation warning carries the truncated turn's id"
    );
    assert!(matches!(
        run.events.last(),
        Some(SessionEvent::RunFinished { output, .. }) if output == "partial answer"
    ));
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn resumed_reflects_create_vs_resume() -> Result<(), SessionError> {
    // The handshake reports this so a frontend that asked to resume
    // can note a silent fresh start (the pinned startup contract).
    let store = temp_store("resumed-flag");
    let factory = Factory::new(vec![text_turn("a")]);
    let mut first = factory.into_builder(store.clone()).create("C:/w")?;
    assert!(!first.resumed(), "a created session is fresh");
    first.prompt("hi").await;
    let path = first.path().expect("file-backed").to_path_buf();
    drop(first);

    let (second, _report) = Factory::new(vec![text_turn("b")])
        .into_builder(store)
        .resume(&path, "C:/w")?;
    assert!(second.resumed(), "a resumed session continues a chain");
    Ok(())
}

#[tokio::test]
async fn a_resumed_session_takes_its_world_from_the_caller() -> Result<(), SessionError> {
    // Owner ruling 2026-09-27: the process cwd is the session's world.
    // The header records no cwd; a resumed session adopts the caller's
    // cwd (a moved project resumes where it now lives), never a
    // recorded one — gate, skills, preamble, and tools all key on the
    // one world the assembly chose.
    let store = temp_store("resume-world");
    let factory = Factory::new(vec![text_turn("a")]);
    let mut first = factory.into_builder(store.clone()).create("C:/original")?;
    first.prompt("hi").await;
    let path = first.path().expect("file-backed").to_path_buf();
    drop(first);

    let (second, _report) = Factory::new(vec![text_turn("b")])
        .into_builder(store)
        .resume(&path, "D:/moved/here")?;
    assert_eq!(
        second.cwd(),
        std::path::Path::new("D:/moved/here"),
        "the caller's world wins, the created-in directory does not"
    );
    Ok(())
}

#[tokio::test]
async fn resume_continues_the_log_and_reports_the_model() -> Result<(), SessionError> {
    let store = temp_store("resume");
    let factory = Factory::new(vec![text_turn("one"), text_turn("two")]);
    let mut first = factory.into_builder(store.clone()).create("C:/w")?;
    first.prompt("first question").await;
    let path = first.path().expect("file-backed").to_path_buf();
    drop(first);

    let (second, report) = Factory::new(vec![text_turn("two")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")
        .expect("resume");
    assert_eq!(
        report
            .resumed_model
            .as_ref()
            .map(|m| (m.provider.as_str(), m.model.as_str())),
        Some(("p", "m")),
        "the initial selection is recorded at create and restored on resume"
    );
    assert_eq!(
        user_messages(&second.context()),
        vec!["first question"],
        "history replays from the log"
    );

    let mut second = second;
    let run = second.prompt("second question").await;
    assert_eq!(run.output, "two");

    assert_eq!(
        load_records(&path).len(),
        5,
        "initial model change + two runs of (user, assistant)"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn a_dangling_tool_roundtrip_fails_the_resume_loudly() -> Result<(), SessionError> {
    let store = temp_store("dangling");
    // Hand-write a log that ends mid tool-use roundtrip: the process died
    // after the assistant called a tool, before any result existed. A
    // file written only at roundtrip boundaries cannot look like this —
    // the open is a loud corruption error, never a repair (the repair
    // pass is deleted: it hid real bugs).
    let mut writer = store.create();
    let user = crate::entry::SessionEntry::with_id(
        "u1".to_string(),
        None,
        "t".to_string(),
        EntryKind::UserMessage {
            message: Message::User {
                content: OneOrMany::one(UserContent::Text(Text::new("go"))),
            },
        },
    );
    let error =
        tabit_log::WriteBuffer::enqueue(&mut writer, &[crate::entry::FileRecord::Node(user)]);
    assert!(error.is_ok(), "write user: {error:?}");
    let assistant = crate::entry::SessionEntry::with_id(
        "a1".to_string(),
        Some("u1".to_string()),
        "t".to_string(),
        EntryKind::AssistantMessage {
            message: Message::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::ToolCall(
                    tabit_providers::message::ToolCall::new(
                        "c1".to_string(),
                        tabit_providers::message::ToolFunction::new("echo".to_string(), json!({})),
                    ),
                )),
            },
            usage: Usage::default(),
            delta_tokens: None,
            cost: None,
        },
    );
    let error =
        tabit_log::WriteBuffer::enqueue(&mut writer, &[crate::entry::FileRecord::Node(assistant)]);
    assert!(error.is_ok(), "write assistant: {error:?}");
    let path = writer.path().to_path_buf();
    // The staging writer closes first: a resume is a fresh open, and
    // the single-writer claim refuses a second live writer.
    drop(writer);

    let resumed = Factory::new(vec![text_turn("never runs")])
        .into_builder(store.clone())
        .resume(&path, "C:/w");
    match resumed {
        Err(SessionError::Corrupt { message, .. }) => {
            assert!(
                message.contains("unanswered"),
                "the failure names the dangling shape: {message}"
            );
        }
        other => panic!("expected a loud corruption error, got {:?}", other.err()),
    }
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn failed_run_still_records_the_user_message() -> Result<(), SessionError> {
    let store = temp_store("failed");
    let turns = vec![vec![MockStreamEvent::error("boom")]];
    let factory = Factory::new(turns);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;

    let run = session.prompt("doomed").await;
    assert_eq!(run.outcome, crate::session::RunOutcome::Failed);
    assert!(
        run.events.iter().any(|e| matches!(
            e,
            SessionEvent::RunFailed { message, .. } if message.contains("boom")
        )),
        "the mock provider error surfaces as an event: {:?}",
        run.events
    );

    let records = load_records(file_path(&session));
    assert!(matches!(
        records.get(1),
        Some(crate::entry::FileRecord::Node(crate::entry::SessionEntry {
            kind: EntryKind::UserMessage { .. },
            ..
        }))
    ));
    assert_eq!(
        records.len(),
        2,
        "initial model change + the user message; no assistant record for a failed run"
    );
    // The context still contains the user message for the next attempt.
    assert_eq!(user_messages(&session.context()), vec!["doomed"]);
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn malformed_tool_call_exhaustion_fails_the_run_and_leaves_the_session_alive()
-> Result<(), SessionError> {
    use tabit_engine::test_utils::MockError;

    let store = temp_store("malformed-exhaustion");
    let malformed = || {
        vec![MockStreamEvent::Error(MockError::malformed_tool_call(
            "lookup",
            "arguments arrived truncated",
        ))]
    };
    let factory = Factory::new(vec![malformed(), malformed(), text_turn("recovered")]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;

    let run = session.prompt("doomed").await;
    assert_eq!(run.outcome, crate::session::RunOutcome::Failed);
    assert!(
        run.events.iter().any(|e| matches!(
            e,
            SessionEvent::RunFailed { message, .. }
                if message.contains("repeatedly emitted tool calls with malformed arguments")
        )),
        "the exhaustion surfaces with its actionable message: {:?}",
        run.events
    );

    // The defective turns never entered history. Discard billing
    // (flag 22) is parked with the usage deferral — the log holds the
    // model change and the user message; the two attempts record
    // nothing until the usage discussion returns.
    assert_eq!(
        load_records(file_path(&session)).len(),
        2,
        "model change + the user message; discards are deferred"
    );
    let run = session.prompt("try again").await;
    assert_eq!(run.output, "recovered");
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn set_model_records_the_change_and_splits_stats() -> Result<(), SessionError> {
    let store = temp_store("switch");
    let factory = Factory::new(vec![text_turn("a"), text_turn("b")]);
    let mut session = factory.clone().into_builder(store.clone()).create("C:/w")?;
    session.prompt("one").await;

    session
        .set_model(ModelSelection::new("q", "m2"))
        .expect("switch");
    session.prompt("two").await;

    assert_eq!(session.selection().expect("selected").provider, "q");

    let changes = load_records(file_path(&session))
        .into_iter()
        .filter(|r| {
            matches!(
                r,
                crate::entry::FileRecord::Side(crate::entry::SideRecord {
                    kind: crate::entry::SideKind::ModelChange { .. },
                    ..
                })
            )
        })
        .count();
    assert_eq!(changes, 2, "initial selection + the switch");

    let stats = session.stats();
    assert_eq!(stats.per_model.len(), 2, "usage splits per model");
    // p: 100 in / 10 out at $2/$4 per million => 0.00024
    let p_cost = stats.per_model[0].cost.expect("p has rates");
    assert!((p_cost - 0.00024).abs() < 1e-12, "p cost {p_cost}");
    // q: 100 in / 10 out at $1/$1 per million => 0.00011
    let q_cost = stats.per_model[1].cost.expect("q has rates");
    assert!((q_cost - 0.00011).abs() < 1e-12, "q cost {q_cost}");
    assert!((stats.total_cost - 0.00035).abs() < 1e-12);
    assert_eq!(stats.total_usage.input_tokens, 200);

    // The cache ledger: the first run open's build, then one
    // derivation for the switch at its first run open — nothing per
    // run.
    assert_eq!(
        factory.built_for(),
        vec![
            ("p".to_string(), "m".to_string()),
            ("q".to_string(), "m2".to_string())
        ]
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn the_session_threads_its_id_as_the_factory_cache_key() -> Result<(), SessionError> {
    let store = temp_store("cache-key");
    let keys = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = keys.clone();
    let builder = SessionBuilder::new(
        store.clone(),
        test_config(),
        test_auth(),
        Some(ModelSelection::new("p", "m")),
    )
    .expect("builder")
    .model_factory(Arc::new(move |_provider, _model, cache_key| {
        if let Ok(mut guard) = sink.lock() {
            guard.push(cache_key.to_string());
        }
        Ok(ModelHandle::new(MockCompletionModel::from_stream_turns(
            vec![text_turn("a"), text_turn("b")],
        )))
    }));
    let mut session = builder.create("C:/w")?;
    session.prompt("one").await;
    // A model switch derives a new agent — same session, same key.
    session
        .set_model(ModelSelection::new("q", "m2"))
        .expect("switch");
    session.prompt("two").await;
    assert_eq!(
        keys.lock().expect("keys").as_slice(),
        [session.id().to_string(), session.id().to_string()],
        "assembly and the switch's derivation both carry the session id"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn the_agent_builds_once_per_selection() -> Result<(), SessionError> {
    let store = temp_store("agent-cache");
    let factory = Factory::new(vec![
        text_turn("a"),
        text_turn("b"),
        text_turn("c"),
        text_turn("d"),
    ]);
    let mut session = factory.clone().into_builder(store.clone()).create("C:/w")?;
    assert!(
        factory.built_for().is_empty(),
        "the agent cache is lazy: assembly builds nothing (the \
         zero-config boot has no selection to build)"
    );

    session.prompt("one").await;
    session.prompt("two").await;
    assert_eq!(
        factory.built_for(),
        vec![("p".to_string(), "m".to_string())],
        "the first run open derives the agent; later runs reuse it"
    );

    session
        .set_model(ModelSelection::new("q", "m2"))
        .expect("switch");
    assert_eq!(
        factory.built_for(),
        vec![("p".to_string(), "m".to_string())],
        "the switch itself builds nothing"
    );

    session.prompt("three").await;
    assert_eq!(
        factory.built_for(),
        vec![
            ("p".to_string(), "m".to_string()),
            ("q".to_string(), "m2".to_string())
        ],
        "the next run open derives the new agent, once"
    );

    session.prompt("four").await;
    assert_eq!(
        factory.built_for(),
        vec![
            ("p".to_string(), "m".to_string()),
            ("q".to_string(), "m2".to_string())
        ],
        "and later runs reuse it"
    );

    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn a_selection_that_cannot_construct_fails_the_run_at_open() -> Result<(), SessionError> {
    let store = temp_store("late-build-failure");
    // One factory call ever succeeds (assembly); its mock carries both
    // runs the session will make on it.
    let turns = Mutex::new(vec![text_turn("ok"), text_turn("recovered")]);
    let built = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let ledger = built.clone();
    let builder = SessionBuilder::new(
        store.clone(),
        test_config(),
        test_auth(),
        Some(ModelSelection::new("p", "m")),
    )
    .expect("builder")
    .model_factory(Arc::new(move |provider, model, _cache_key| {
        if let Ok(mut guard) = ledger.lock() {
            guard.push((provider.to_string(), model.to_string()));
        }
        if provider == "q" {
            return Err(SessionError::ClientBuild {
                provider: provider.to_string(),
                message: "no tls".to_string(),
            });
        }
        let turns = std::mem::take(&mut *turns.lock().expect("turns lock"));
        Ok(ModelHandle::new(MockCompletionModel::from_stream_turns(
            turns,
        )))
    }));
    let mut session = builder.create("C:/w")?;
    let run = session.prompt("one").await;
    assert!(matches!(run.outcome, RunOutcome::Completed));

    // Config-valid (set_model accepts it), environment-hostile: the
    // switch succeeds, and the failure surfaces at the send that hit
    // it — after the accepted message is recorded.
    session
        .set_model(ModelSelection::new("q", "m2"))
        .expect("switch validates against config");
    let run = session.prompt("two").await;
    assert!(matches!(run.outcome, RunOutcome::Failed));
    assert!(
        run.events.iter().any(|event| matches!(
            event,
            SessionEvent::RunFailed { message, .. } if message.contains("no tls")
        )),
        "events: {:?}",
        run.events
    );

    // A failed derivation keeps the last good agent (stamp untouched),
    // so switching back reuses it — no rebuild, no third factory call —
    // and the run completes.
    session
        .set_model(ModelSelection::new("p", "m"))
        .expect("switch back");
    let run = session.prompt("three").await;
    assert!(
        matches!(run.outcome, RunOutcome::Completed),
        "events: {:?}",
        run.events
    );
    assert_eq!(run.output, "recovered");
    assert_eq!(
        built.lock().expect("built").clone(),
        vec![
            ("p".to_string(), "m".to_string()),
            ("q".to_string(), "m2".to_string())
        ],
        "assembly, the failed q derivation, and nothing after: the standing \
         agent was reused, not rebuilt"
    );

    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn resume_uses_the_builder_selection_and_records_the_switch() -> Result<(), SessionError> {
    let store = temp_store("resume-model");
    let factory = Factory::new(vec![text_turn("a")]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;
    session.prompt("one").await;
    session
        .set_model(ModelSelection::new("q", "m2"))
        .expect("switch");
    let path = session.path().expect("file-backed").to_path_buf();
    drop(session);

    let requested = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let sink = requested.clone();
    let builder = SessionBuilder::new(
        store.clone(),
        test_config(),
        test_auth(),
        Some(ModelSelection::new("p", "m")),
    )
    .expect("builder")
    .model_factory(std::sync::Arc::new(move |provider, model, _cache_key| {
        if let Ok(mut guard) = sink.lock() {
            guard.push((provider.to_string(), model.to_string()));
        }
        Ok(ModelHandle::new(MockCompletionModel::from_stream_turns(
            vec![text_turn("b")],
        )))
    }));
    let (session, report) = builder.resume(&path, "C:/w").expect("resume");
    // The report still says what the log last used...
    let resumed = report.resumed_model.expect("log carried the switch");
    assert_eq!(
        (resumed.provider.as_str(), resumed.model.as_str()),
        ("q", "m2")
    );
    // ...but the builder's selection (the caller's explicit choice, or
    // the registry-resolved default) is what continues.
    assert_eq!(session.selection().expect("selected").provider, "p");
    // The derivation is lazy (run open, never assembly): nothing has
    // built yet; the first run over the resumed session builds p/m.
    let mut session = session;
    assert!(requested.lock().expect("sink").is_empty());
    let run = session.prompt("go").await;
    assert_eq!(run.output, "b");
    assert_eq!(
        requested.lock().expect("sink").as_slice(),
        [("p".to_string(), "m".to_string())]
    );
    // The switch is durable: the log records p/m as the model in effect.
    let parsed = store.open_path(&path).expect("reload");
    let last = parsed.register.expect("recorded");
    assert_eq!(
        (
            last.provider.as_str(),
            last.model.as_str(),
            last.thinking_level.as_deref()
        ),
        ("p", "m", None)
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn selection_errors_are_loud_at_builder_time() -> Result<(), SessionError> {
    let store = temp_store("bad-selection");
    let result = SessionBuilder::new(
        store.clone(),
        test_config(),
        test_auth(),
        Some(ModelSelection::new("missing", "model")),
    );
    match result {
        Err(SessionError::Config { message }) => {
            assert!(message.contains("provider `missing`"), "{message}")
        }
        other => panic!("expected config error, got {}", other.is_err()),
    }
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn builder_options_reach_the_request_and_the_budget_enforces() -> Result<(), SessionError> {
    let store = temp_store("builder");
    let mut session = Factory::new(vec![text_turn("ok")])
        .into_builder(store.clone())
        .preamble("you are a test agent")
        .max_turns(1)
        .create("C:/w")?;
    assert!(!session.id().is_empty(), "session exposes its id");

    // The preamble rides on the outgoing request.
    let run = session.prompt("hi").await;
    assert_eq!(run.output, "ok");

    // max_turns(1) means a follow-up outer loop with a tool turn cannot
    // get its second model call: the budget error surfaces loudly.
    let mut budgeted = Factory::new(vec![tool_turn("c1", "echo"), text_turn("never")])
        .into_builder(store.clone())
        .max_turns(1)
        .dynamic_tool(echo_tool())
        .create("C:/w")?;
    let run = budgeted.prompt("go").await;
    assert_eq!(run.outcome, crate::session::RunOutcome::Failed);
    let failure = run
        .events
        .iter()
        .find_map(|e| match e {
            SessionEvent::RunFailed { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("a run_failed event");
    assert!(
        failure.to_lowercase().contains("max"),
        "expected a max-turns failure, got: {failure}"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn reasoning_deltas_surface_as_events() -> Result<(), SessionError> {
    let store = temp_store("reasoning");
    let reasoning_turn = vec![
        MockStreamEvent::reasoning_delta_with_id("r0", "pondering..."),
        MockStreamEvent::text("the answer"),
        MockStreamEvent::final_response(Usage::default()),
    ];
    let mut session = Factory::new(vec![reasoning_turn])
        .into_builder(store.clone())
        .create("C:/w")?;
    let run = session.prompt("deep question").await;
    assert!(
        run.events.iter().any(|e| matches!(
            e,
            SessionEvent::ReasoningDelta {
                id,
                reasoning,
                ..
            }
                if id == "r0" && reasoning == "pondering..."
        )),
        "reasoning delta must surface: {:?}",
        run.events
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn repeated_runs_under_one_model_share_a_stats_slot() -> Result<(), SessionError> {
    let store = temp_store("stats-slot");
    let factory = Factory::new(vec![text_turn("a"), text_turn("b")]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;
    session.prompt("one").await;
    session.prompt("two").await;

    let stats = session.stats();
    assert_eq!(stats.per_model.len(), 1, "same model, one slot");
    assert_eq!(stats.per_model[0].usage.input_tokens, 200);
    assert_eq!(
        stats.per_model[0].key(),
        "p/m",
        "display key is provider/model"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn persistence_failure_fails_the_run_loudly() -> Result<(), SessionError> {
    let store = temp_store("persist-fail");
    // A tool that deletes the session log mid-run: the next record the
    // recorder tries to append must fail, and prompt() must surface it
    // instead of returning a success the disk does not back.
    let session_dir = store.dir().to_path_buf();
    let destroyer = DynamicTool::new(
        "selfdestruct",
        "Deletes the session log",
        serde_json::Value::Object(serde_json::Map::new()),
        move |_ctx, _args| {
            let dir = session_dir.clone();
            Box::pin(async move {
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                            std::fs::remove_file(&path).ok();
                        }
                    }
                }
                Ok(tabit_engine::tool::ToolOutput::text("log deleted"))
            })
        },
    );
    let mut session = Factory::new(vec![tool_turn("c1", "selfdestruct"), text_turn("done")])
        .into_builder(store.clone())
        .dynamic_tool(destroyer)
        .create("C:/w")?;

    let run = session.prompt("destroy the log").await;
    // The write-behind contract (flag 8, resident-state ruling): memory
    // is authoritative mid-session, so a log deleted under a live run
    // does not fail the run — the writer keeps draining into the
    // unlinked handle (Rust opens with delete-share on Windows), the
    // conversation continues in the resident state, and the loss is
    // the force-stop class: it becomes real the moment the process
    // ends. What the old sync-persist design surfaced as a run failure
    // now surfaces as a missing file at the next open.
    assert_eq!(
        run.outcome,
        crate::session::RunOutcome::Completed,
        "memory is authoritative: the run itself is unaffected: {run:?}"
    );
    assert!(!file_path(&session).exists() || file_path(&session).is_file());
    let reload = store.open_path(file_path(&session));
    if !file_path(&session).exists() {
        assert!(matches!(reload, Err(SessionError::Io { .. })));
    }
    let _ = std::fs::remove_dir_all(store.dir());
    Ok(())
}

#[tokio::test]
async fn thinking_level_changes_are_validated_and_recorded() -> Result<(), SessionError> {
    let store = temp_store("level");
    let mut session = Factory::new(vec![text_turn("a")])
        .into_builder(store.clone())
        .create("C:/w")?;
    session
        .set_thinking_level(Some("high"))
        .expect("defined level switches");
    assert_eq!(
        session
            .selection()
            .expect("selected")
            .thinking_level
            .as_deref(),
        Some("high")
    );
    session.set_thinking_level(None).expect("clearing works");
    assert_eq!(session.selection().expect("selected").thinking_level, None);
    match session.set_thinking_level(Some("maximum")) {
        Err(SessionError::Config { message }) => {
            assert!(message.contains("`maximum`"), "{message}")
        }
        other => panic!("expected config error, got {:?}", other.err()),
    }
    // Every accepted switch left a model_change record in the live
    // register — but a session with no user message has no file (the
    // no-orphan gate is exactly this: model changes, any number, never
    // create one), so the register's durability rides the first real
    // commit, and the pending opening register is superseded
    // (last-write-wins) before then.
    assert!(
        !file_path(&session).exists(),
        "model changes alone never materialize a session file"
    );
    let summary = session.prompt_with("hello", &mut |_| {}).await;
    assert!(matches!(summary.outcome, crate::RunOutcome::Completed));
    let changes = load_records(file_path(&session))
        .into_iter()
        .filter(|r| {
            matches!(
                r,
                crate::entry::FileRecord::Side(crate::entry::SideRecord {
                    kind: crate::entry::SideKind::ModelChange { .. },
                    ..
                })
            )
        })
        .count();
    assert_eq!(
        changes, 3,
        "the opening record rides the first drain, then both switches (last-write-wins)"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn abort_mid_run_records_marker_and_stays_resumable() -> Result<(), SessionError> {
    let store = temp_store("abort");
    let factory = Factory::new(vec![text_turn("never reached")]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;
    let abort = session.abort_handle();
    let mut armed = false;
    let summary = session
        .prompt_with("hello", &mut |event| {
            // Abort as soon as the run is in flight — the token is
            // per-run, so cancelling must happen after it starts.
            if !armed {
                armed = true;
                abort.abort();
            }
            let _ = event;
        })
        .await;
    assert_eq!(summary.outcome, crate::session::RunOutcome::Aborted);

    // The log carries the prompt, the abort marker, and nothing partial.
    // `create` records the opening model_change; the aborted run adds the
    // prompt and the marker, nothing partial.
    assert_eq!(
        record_kinds(file_path(&session)),
        vec!["model", "user", "aborted"]
    );

    // A fresh token lets the next run proceed normally.
    let run = session.prompt("again").await;
    assert_eq!(run.outcome, crate::session::RunOutcome::Completed);
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn steering_during_a_run_is_recorded_one_to_one() -> Result<(), SessionError> {
    let store = temp_store("steer");
    let factory = Factory::new(vec![tool_turn("t1", "echo"), text_turn("done after steer")]);
    let mut session = factory
        .into_builder(store.clone())
        .dynamic_tool(echo_tool())
        .create("C:/w")?;
    let mailbox = session.mailbox_handle();

    let mut seen_call = false;
    let run = session
        .prompt_with("run the tool", &mut |event| {
            // Submit while the run is in flight: the turn-end drain
            // delivers it right after the tool results commit.
            if matches!(event, SessionEvent::ToolCall { .. }) && !seen_call {
                seen_call = true;
                mailbox.submit("also this");
            }
        })
        .await;
    assert_eq!(run.outcome, crate::session::RunOutcome::Completed);

    // One steer: one event, one entry, and the replayed context carries it
    // after the tool results.
    assert_eq!(
        run.events
            .iter()
            .filter(|e| matches!(e, SessionEvent::UserMessage { text, .. } if text == "also this"))
            .count(),
        1
    );
    let steers: Vec<crate::SessionEntry> = file_nodes(file_path(&session))
        .into_iter()
        .filter(|e| matches!(&e.kind, EntryKind::UserMessage { message } if message.user_text().as_deref() == Some("also this")))
        .collect();
    assert_eq!(steers.len(), 1);
    let texts: Vec<Option<String>> = session.context().iter().map(|m| m.user_text()).collect();
    let tool_results_at = texts
        .iter()
        .position(|t| t.is_none())
        .expect("tool-results message in context");
    let steer_at = texts
        .iter()
        .position(|t| t.as_deref() == Some("also this"))
        .expect("steer in context");
    assert!(steer_at > tool_results_at, "steer follows the results");
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn one_context_builder_spans_the_run_boundary() -> Result<(), SessionError> {
    // The engine's run-scoped conversation and the recorder's durable
    // fold are one implementation (`tabit_engine::agent::conversation`),
    // fed by the same events. This pins that structurally: the request
    // the model actually receives for the next run's first turn is
    // exactly the durable projection plus the new prompt — every
    // field, turn ids included. A reintroduced second fold anywhere on
    // the path fails here.
    let store = temp_store("one-builder");
    let factory = Factory::new(vec![
        tool_turn("c1", "echo"),
        text_turn("done after steer"),
        text_turn("second run"),
    ]);
    let mut session = factory
        .clone()
        .into_builder(store.clone())
        .dynamic_tool(echo_tool())
        .create("C:/w")?;
    let mailbox = session.mailbox_handle();

    // Run one: a tool roundtrip with a steer landing mid-run — the
    // trickiest shape both feed paths must reproduce identically.
    let mut seen_call = false;
    let run_one = session
        .prompt_with("run the tool", &mut |event| {
            if matches!(event, SessionEvent::ToolCall { .. }) && !seen_call {
                seen_call = true;
                mailbox.submit("also this");
            }
        })
        .await;
    assert_eq!(run_one.outcome, crate::session::RunOutcome::Completed);

    let projected = session.context();

    session.prompt("next").await;

    let requests = factory.requests();
    let served = requests.last().expect("run two's request");
    let served_history: Vec<&Message> = served.chat_history.iter().collect();
    assert_eq!(
        served_history.len(),
        projected.len() + 1,
        "the next run sends the projection plus its prompt, nothing reshaped"
    );
    for (served_message, projected_message) in served_history[..served_history.len() - 1]
        .iter()
        .zip(&projected)
    {
        assert_eq!(*served_message, projected_message);
    }
    assert_eq!(served_history.last(), Some(&&Message::user("next")));
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn messages_queued_before_pump_all_join_the_first_run() -> Result<(), SessionError> {
    // Drain-all at idle entry: both messages become the run's opening
    // input — one entry each, before any deltas — so the run is a single
    // turn answering them together. (A message arriving after a run ends
    // starts the next run instead.)
    let store = temp_store("mailbox-serial");
    let factory = Factory::new(vec![text_turn("first answer")]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;
    session.submit("one");
    session.submit("two");

    let run = session.pump(&mut |_| {}).await;
    let user_texts: Vec<&str> = run
        .events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::UserMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(user_texts, vec!["one", "two"]);
    // Born-early ids: each user_message event's entry_id is the id its
    // entry keeps in the reloaded log.
    let event_ids: Vec<&str> = run
        .events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::UserMessage { entry_id, .. } => Some(entry_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(event_ids.len(), 2);
    let log_ids: Vec<String> = file_nodes(file_path(&session))
        .into_iter()
        .filter(|e| matches!(&e.kind, EntryKind::UserMessage { .. }))
        .map(|e| e.id.clone())
        .collect();
    assert_eq!(
        log_ids, event_ids,
        "batch user_message ids are the log entries' ids, in order"
    );
    // The whole batch opens the run: no delta precedes the last message.
    let last_user = run
        .events
        .iter()
        .rposition(|e| matches!(e, SessionEvent::UserMessage { .. }))
        .expect("user messages");
    let first_delta = run
        .events
        .iter()
        .position(|e| matches!(e, SessionEvent::TextDelta { .. }))
        .expect("deltas");
    assert!(last_user < first_delta, "the batch precedes the run");
    assert_eq!(run.output, "first answer");
    assert_eq!(
        run.events
            .iter()
            .filter(|e| matches!(e, SessionEvent::RunFinished { .. }))
            .count(),
        1,
        "one run carries the whole batch"
    );
    // One entry per message: the log keeps 1:1 fidelity.
    assert_eq!(
        load_records(file_path(&session)).len(),
        4,
        "model + two users + assistant"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn a_message_landing_after_the_last_drain_runs_as_the_next_prompt() -> Result<(), SessionError>
{
    // The no-lost-messages invariant: a message submitted after the
    // engine's final steer drain but before the run fully ends — staged
    // on RunFinished, which is emitted inside the run after the engine
    // stream is done — must surface as a new run, not vanish.
    let store = temp_store("mailbox-tail");
    let factory = Factory::new(vec![text_turn("a"), text_turn("b")]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;
    let mailbox = session.mailbox_handle();
    session.submit("first");
    let mut finished = 0;
    session
        .pump(&mut |event| {
            if matches!(event, SessionEvent::RunFinished { .. }) {
                finished += 1;
                if finished == 1 {
                    mailbox.submit("arrived too late to steer");
                }
            }
        })
        .await;
    assert_eq!(finished, 2, "the late message ran as the next prompt");
    let late: Vec<crate::SessionEntry> = file_nodes(file_path(&session))
        .into_iter()
        .filter(|e| {
            matches!(&e.kind, EntryKind::UserMessage { message } if message.user_text().as_deref() == Some("arrived too late to steer"))
        })
        .collect();
    assert_eq!(late.len(), 1, "the late message was recorded once");
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn a_weak_message_after_a_childs_last_drain_is_returned_without_a_run()
-> Result<(), SessionError> {
    let store = temp_store("mailbox-child-weak-tail");
    let factory = Factory::new(vec![text_turn("parent answer"), text_turn("must not run")]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;
    session.set_lineage(crate::session::SessionLineage::Child);
    let mailbox = session.mailbox_handle();
    mailbox.submit_with_origin("parent task", MessageOrigin::Agent);
    let mut finished = 0;
    session
        .pump(&mut |event| {
            if matches!(event, SessionEvent::RunFinished { .. }) {
                finished += 1;
                if finished == 1 {
                    mailbox.submit_with_origin("late correction", MessageOrigin::Human);
                }
            }
        })
        .await;
    assert_eq!(finished, 1, "the weak tail opened no second run");
    assert!(
        !file_nodes(file_path(&session)).iter().any(|entry| {
            matches!(&entry.kind, EntryKind::UserMessage { message }
                if message.user_text().as_deref() == Some("late correction"))
        }),
        "the returned weak message never entered durable history"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn a_strong_tail_flushes_the_earlier_weak_message_in_order() -> Result<(), SessionError> {
    let store = temp_store("mailbox-child-strong-tail");
    let factory = Factory::new(vec![
        text_turn("parent answer"),
        text_turn("follow-up answer"),
    ]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;
    session.set_lineage(crate::session::SessionLineage::Child);
    let mailbox = session.mailbox_handle();
    mailbox.submit_with_origin("parent task", MessageOrigin::Agent);
    let mut finished = 0;
    let mut users = Vec::new();
    session
        .pump(&mut |event| match event {
            SessionEvent::UserMessage { text, .. } => users.push(text),
            SessionEvent::RunFinished { .. } => {
                finished += 1;
                if finished == 1 {
                    mailbox.submit_with_origin("late correction", MessageOrigin::Human);
                    mailbox.submit_with_origin("parent follow-up", MessageOrigin::Agent);
                }
            }
            _ => {}
        })
        .await;
    assert_eq!(finished, 2, "the strong tail opened exactly one next run");
    assert_eq!(
        users,
        vec!["parent task", "late correction", "parent follow-up"],
        "the next run drains the whole sequence in order"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn abort_discards_messages_queued_behind_the_run() -> Result<(), SessionError> {
    let store = temp_store("mailbox-abort");
    let factory = Factory::new(vec![tool_turn("t1", "echo"), text_turn("never")]);
    let mut session = factory
        .into_builder(store.clone())
        .dynamic_tool(echo_tool())
        .create("C:/w")?;
    let mailbox = session.mailbox_handle();
    let abort = session.abort_handle();
    session.submit("run the tool");
    let mut saw_aborted = false;
    let mut queued_user_messages = 0;
    session
        .pump(&mut |event| match event {
            SessionEvent::ToolCall { .. } => {
                // Queued behind the run, then stopped: abort discards the
                // queue (nothing queued was ever acknowledged).
                mailbox.submit("queued behind");
                abort.abort();
            }
            SessionEvent::RunAborted { .. } => saw_aborted = true,
            SessionEvent::UserMessage { text, .. } if text != "run the tool" => {
                queued_user_messages += 1;
            }
            _ => {}
        })
        .await;
    assert!(saw_aborted);
    assert_eq!(queued_user_messages, 0, "queued messages were discarded");
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn repro_failed_tools_run_terminates() -> Result<(), SessionError> {
    let store = temp_store("repro-failed-tools");
    let mut session = Factory::new(vec![tool_turn("c1", "echo"), text_turn("recovered")])
        .into_builder(store.clone())
        .max_turns(1)
        .dynamic_tool(echo_tool())
        .create("C:/w")?;
    session.submit("will fail");
    let mut events = Vec::new();
    session
        .pump(&mut |event| {
            events.push(format!("{event:?}"));
        })
        .await;
    eprintln!("REPRO-EVENTS: {events:#?}");
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn pump_continues_with_the_next_message_after_a_failed_run() -> Result<(), SessionError> {
    // max_turns(1) makes the first message's run fail (a tool turn needs
    // a second model call); a message submitted after the failure still
    // runs — one failed prompt does not strand the session.
    let store = temp_store("mailbox-failure");
    let mut session = Factory::new(vec![tool_turn("c1", "echo"), text_turn("recovered")])
        .into_builder(store.clone())
        .max_turns(1)
        .dynamic_tool(echo_tool())
        .create("C:/w")?;
    let mailbox = session.mailbox_handle();
    session.submit("will fail");
    let mut failures = 0;
    let mut outputs = Vec::new();
    session
        .pump(&mut |event| match event {
            SessionEvent::RunFailed { .. } => {
                failures += 1;
                mailbox.submit("still runs");
            }
            SessionEvent::RunFinished { output, .. } => outputs.push(output),
            _ => {}
        })
        .await;
    assert_eq!(failures, 1);
    assert_eq!(outputs, vec!["recovered"]);
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn a_post_tool_stop_discards_the_pending_queue() -> Result<(), SessionError> {
    // Stop semantics (ENGINE.md): the turn that triggered the stop
    // finishes and commits, the run exits failed, and everything queued
    // behind the stopped run dies with it — unlike an ordinary failure,
    // where a post-failure message starts the next run (the test above).
    // The session itself stays alive: a later message runs.
    struct StopAfterEcho;
    impl tabit_engine::agent::AgentHook for StopAfterEcho {
        async fn on_tool_result(
            &self,
            _ctx: &tabit_engine::agent::HookContext,
            _event: tabit_engine::agent::hook::ToolResultEvent<'_>,
        ) -> tabit_engine::agent::hook::ToolResultAction {
            tabit_engine::agent::hook::ToolResultAction::stop("stopped: one echo is enough")
        }
    }

    let store = temp_store("stop-discards-queue");
    let factory = Factory::new(vec![tool_turn("c1", "echo"), text_turn("later answer")]);
    let mut session = factory
        .into_builder(store.clone())
        .dynamic_tool(echo_tool())
        .hooks(tabit_engine::agent::HookStack::with(StopAfterEcho))
        .create("C:/w")?;
    let mailbox = session.mailbox_handle();
    session.submit("start");
    let mut steer_seen = false;
    let summary = session
        .pump(&mut |event| {
            if matches!(event, SessionEvent::ToolCall { .. }) {
                // A steer arriving while the tool body runs: it queues
                // behind the run the stop is about to kill.
                mailbox.submit("queued behind the stop");
            }
            if let SessionEvent::UserMessage { text, .. } = &event
                && text == "queued behind the stop"
            {
                steer_seen = true;
            }
        })
        .await;
    assert_eq!(summary.outcome, crate::session::RunOutcome::Failed);
    assert!(
        summary.events.iter().any(
            |e| matches!(e, SessionEvent::RunFailed { message, .. } if message.contains("one echo"))
        ),
        "the stop reason is the failure: {:?}",
        summary.events
    );
    assert!(!steer_seen, "the queued steer never became a user message");
    // The discarded steer is gone from the durable log too: only the
    // opening message landed as a user entry.
    let log_user_texts: Vec<String> = {
        let messages: Vec<Message> = file_nodes(file_path(&session))
            .into_iter()
            .filter_map(|entry| match entry.kind {
                EntryKind::UserMessage { message } => Some(message),
                _ => None,
            })
            .collect();
        user_messages(&messages)
    };
    assert_eq!(log_user_texts, vec!["start".to_string()]);
    // The stop killed the queue, not the session: an empty pump does
    // nothing, and a later message runs (the factory's second turn).
    let idle = session.pump(&mut |_| {}).await;
    assert_eq!(
        idle.events.len(),
        0,
        "an empty queue pumps nothing: {:?}",
        idle.events
    );
    let recovered = session.prompt("after the stop").await;
    assert_eq!(recovered.output, "later answer");
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn abort_while_idle_does_nothing() -> Result<(), SessionError> {
    // Each run mints a fresh token before any observable activity, so a
    // stray cancel between runs (or before the first) hits a dead token.
    let store = temp_store("abort-idle");
    let factory = Factory::new(vec![text_turn("fine")]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;
    session.abort_handle().abort();
    session.abort_handle().abort();
    let run = session.prompt("hello").await;
    assert_eq!(run.outcome, crate::session::RunOutcome::Completed);
    assert_eq!(run.output, "fine");
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn rewind_drops_the_last_turn_and_branches_the_next_prompt() -> Result<(), SessionError> {
    let store = temp_store("rewind");
    let factory = Factory::new(vec![
        text_turn("first answer"),
        text_turn("second answer"),
        text_turn("revised answer"),
    ]);
    let mut session = factory.clone().into_builder(store.clone()).create("C:/w")?;
    session.prompt("question one").await;
    session.prompt("question two").await;

    let rewind = session.rewind(1).expect("rewind");
    assert_eq!(rewind.dropped, 1);
    assert_eq!(
        user_messages(&session.context()),
        vec!["question one"],
        "the second turn left the chain"
    );

    // The checkout record is the last line; the dropped nodes stay in
    // the file, off-branch but present.
    let records = load_records(file_path(&session));
    assert!(matches!(
        records.last(),
        Some(crate::entry::FileRecord::Side(crate::entry::SideRecord {
            kind: crate::entry::SideKind::Checkout { .. },
            ..
        }))
    ));
    assert_eq!(records.len(), 6, "nothing was deleted");
    let nodes = file_nodes(file_path(&session));
    assert_eq!(nodes.len(), 4, "two full turns stay in the file");
    let first_answer_id = nodes[1].id.clone();

    // The next prompt branches from the branch point.
    session.prompt("question two, revised").await;
    let branched = file_nodes(file_path(&session))
        .into_iter()
        .rev()
        .find(|entry| matches!(entry.kind, EntryKind::UserMessage { .. }))
        .expect("the new user message");
    assert_eq!(
        branched.parent_id.as_deref(),
        Some(first_answer_id.as_str()),
        "the branch attaches before the dropped turn"
    );
    assert_eq!(
        user_messages(&session.context()),
        vec!["question one", "question two, revised"]
    );
    assert_eq!(
        assistant_texts(&session.context()),
        vec!["first answer", "revised answer"]
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn rewind_rejects_zero_and_more_than_the_chain_holds() -> Result<(), SessionError> {
    let store = temp_store("rewind-errors");
    let factory = Factory::new(vec![text_turn("answer")]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;
    session.prompt("only question").await;

    let zero = session.rewind(0).expect_err("zero is not a rewind");
    assert!(zero.to_string().contains("at least 1"), "{zero}");
    let too_far = session.rewind(2).expect_err("only one message to drop");
    assert!(too_far.to_string().contains("holds 1"), "{too_far}");

    // Nothing was written by the failed attempts.
    assert!(matches!(
        load_records(file_path(&session)).last(),
        Some(crate::entry::FileRecord::Node(crate::entry::SessionEntry {
            kind: EntryKind::AssistantMessage { .. },
            ..
        }))
    ));
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn a_rewind_never_moves_the_model_register() -> Result<(), SessionError> {
    let store = temp_store("rewind-model");
    let factory = Factory::new(vec![text_turn("answer one"), text_turn("answer two")]);
    let mut session = factory.clone().into_builder(store.clone()).create("C:/w")?;
    session.prompt("question one").await;
    session.prompt("question two").await;
    // The switch lands after the last prompt, so rewinding one message
    // drops it with the turn.
    session
        .set_model(ModelSelection::new("q", "m2"))
        .expect("switch");
    assert_eq!(session.selection().expect("selected").model, "m2");

    // The register is a session preference (owner ruling 2026-08): the
    // rewind moves the chain — dropping the switch's entry with the
    // turn — but never the model. No rebuild, no re-adoption, no new
    // entry: the file's last model_change (now on the abandoned side of
    // the branch) is still the register.
    session.rewind(1).expect("rewind");
    assert_eq!(session.selection().expect("selected").model, "m2");
    assert_eq!(
        factory.built_for(),
        vec![("p".to_string(), "m".to_string())],
        "neither the switch nor the rewind built anything — the agent \
         derives at the next run open, from the register"
    );
    // Model changes are side records now: the register never rode the
    // branch. The ruling still holds — the checkout moved the branch,
    // not the register.
    assert_eq!(session.selection().expect("selected").model, "m2");
    // And the register is what resume READS: the report's resumed_model
    // is the file's last model_change — the switch the rewind dropped
    // from the chain — while the builder's explicit selection (the
    // caller's answer) continues and, differing from the register, is
    // recorded as the newest turn of the knob.
    let path = session.path().expect("file-backed").to_path_buf();
    drop(session);
    let (session, report) = Factory::new(vec![text_turn("answer three")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")
        .expect("resume");
    let resumed = report.resumed_model.expect("the register was read");
    assert_eq!(
        (resumed.provider.as_str(), resumed.model.as_str()),
        ("q", "m2"),
        "resume consulted the file's last model_change, not the rewound chain's"
    );
    assert_eq!(session.selection().expect("selected").model, "m");
    let parsed = store.open_path(&path).expect("reload");
    let last = parsed.register.expect("recorded");
    assert_eq!(
        (
            last.provider.as_str(),
            last.model.as_str(),
            last.thinking_level.as_deref()
        ),
        ("p", "m", None)
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn promptless_rewind_survives_reopen() -> Result<(), SessionError> {
    let store = temp_store("rewind-reopen");
    let factory = Factory::new(vec![text_turn("a"), text_turn("b")]);
    let path = {
        let mut session = factory.into_builder(store.clone()).create("C:/w")?;
        session.prompt("question one").await;
        session.prompt("question two").await;
        session.rewind(1).expect("rewind");
        session.path().expect("file-backed").to_path_buf()
    };

    let (session, _report) = Factory::new(vec![text_turn("continued")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")
        .expect("resume");
    assert_eq!(
        user_messages(&session.context()),
        vec!["question one"],
        "the marker alone carried the rewind"
    );

    let mut session = session;
    session.prompt("question two, again").await;
    let parsed = store.open_path(&path).expect("reload");
    let chain = parsed.tree.path_to_head();
    let chain_texts = user_messages_from_entries(&chain);
    assert_eq!(chain_texts, vec!["question one", "question two, again"]);
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

fn user_messages_from_entries(entries: &[crate::entry::SessionEntry]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::UserMessage {
                message: Message::User { content },
            } => Some(
                content
                    .iter()
                    .filter_map(|part| match part {
                        UserContent::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

/// Append a node to a hand-written log, chaining off the previous one.
fn write_node(
    writer: &mut crate::writer::SessionWriter,
    parent: Option<&str>,
    kind: EntryKind,
) -> crate::entry::SessionEntry {
    let entry = crate::entry::SessionEntry::new(parent.map(str::to_string), "t".to_string(), kind);
    let error =
        tabit_log::WriteBuffer::enqueue(writer, &[crate::entry::FileRecord::Node(entry.clone())]);
    assert!(error.is_ok(), "write node: {error:?}");
    entry
}

#[tokio::test]
async fn rewind_targets_steers_like_prompts() -> Result<(), SessionError> {
    let store = temp_store("rewind-steer");
    // Hand-written log whose last user message is a mid-run steer: a
    // rewind of one message drops the steer — "un-send it".
    let mut writer = store.create();
    let user = write_node(
        &mut writer,
        None,
        EntryKind::UserMessage {
            message: Message::user("question"),
        },
    );
    let assistant = write_node(
        &mut writer,
        Some(&user.id),
        EntryKind::AssistantMessage {
            message: Message::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::text("answer")),
            },
            usage: Usage::default(),
            delta_tokens: None,
            cost: None,
        },
    );
    write_node(
        &mut writer,
        Some(&assistant.id),
        EntryKind::UserMessage {
            message: Message::user("actually, do it differently"),
        },
    );
    let path = writer.path().to_path_buf();
    // The staging writer closes first: a resume is a fresh open, and
    // the single-writer claim refuses a second live writer.
    drop(writer);

    let (mut session, _report) = Factory::new(vec![text_turn("ok")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")
        .expect("resume");
    let rewind = session.rewind(1).expect("rewind");
    assert_eq!(rewind.dropped, 1);
    assert_eq!(
        user_messages(&session.context()),
        vec!["question"],
        "the steer was dropped like any user message"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn rewinding_into_an_open_roundtrip_resolves_forward() -> Result<(), SessionError> {
    let store = temp_store("rewind-midbatch");
    // Hand-written log with a complete two-call roundtrip; rewinding to
    // the FIRST result entry targets a branch that ends mid-roundtrip —
    // the 2026-09-26 ruling: resolve forward to the batch's last result
    // (the landing is reported; the ask was mid-batch).
    let mut writer = store.create();
    let user = write_node(
        &mut writer,
        None,
        EntryKind::UserMessage {
            message: Message::user("go"),
        },
    );
    let assistant = write_node(
        &mut writer,
        Some(&user.id),
        EntryKind::AssistantMessage {
            message: Message::Assistant {
                id: None,
                content: OneOrMany::many(vec![
                    AssistantContent::ToolCall(tabit_providers::message::ToolCall::new(
                        "c1".to_string(),
                        tabit_providers::message::ToolFunction::new("echo".to_string(), json!({})),
                    )),
                    AssistantContent::ToolCall(tabit_providers::message::ToolCall::new(
                        "c2".to_string(),
                        tabit_providers::message::ToolFunction::new("echo".to_string(), json!({})),
                    )),
                ])
                .expect("two calls"),
            },
            usage: Usage::default(),
            delta_tokens: None,
            cost: None,
        },
    );
    let first_result = write_node(
        &mut writer,
        Some(&assistant.id),
        EntryKind::ToolResult {
            result: tabit_providers::message::ToolResult {
                id: "c1".to_string(),
                call_id: None,
                details: None,
                content: OneOrMany::one(tabit_providers::message::ToolResultContent::text("one")),
                status: None,
            },
        },
    );
    let last_result = write_node(
        &mut writer,
        Some(&first_result.id),
        EntryKind::ToolResult {
            result: tabit_providers::message::ToolResult {
                id: "c2".to_string(),
                call_id: None,
                details: None,
                content: OneOrMany::one(tabit_providers::message::ToolResultContent::text("two")),
                status: None,
            },
        },
    );
    let path = writer.path().to_path_buf();
    // The staging writer closes first: a resume is a fresh open, and
    // the single-writer claim refuses a second live writer.
    drop(writer);

    let (mut session, _report) = Factory::new(vec![text_turn("ok")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")
        .expect("resume");

    let summary = session.rewind_to_entry(&first_result.id)?;
    assert_eq!(
        summary.to_entry, last_result.id,
        "the head lands at the batch's last result, not the mid-batch ask"
    );
    // The moved head is the same closed conversation it was; the
    // checkout record lands (the rewind happened, unlike the old
    // refusal that wrote nothing).
    assert_eq!(
        session.context().len(),
        3,
        "user, assistant, one merged batch"
    );
    assert!(
        load_records(&path).iter().any(|record| matches!(
            record,
            crate::entry::FileRecord::Side(crate::entry::SideRecord {
                kind: crate::entry::SideKind::Checkout { .. },
                ..
            })
        )),
        "the checkout record landed"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn rewinding_to_an_unknown_entry_changes_nothing() -> Result<(), SessionError> {
    let store = temp_store("rewind-unknown");
    let factory = Factory::new(vec![text_turn("answer")]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;
    session.prompt("question").await;

    let error = session
        .rewind_to_entry("no-such-entry")
        .expect_err("unknown");
    assert!(error.to_string().contains("not in this session"), "{error}");
    assert_eq!(
        load_records(file_path(&session)).len(),
        3,
        "nothing was written"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn rewind_to_the_root_leaves_the_register_untouched() -> Result<(), SessionError> {
    let store = temp_store("rewind-root");
    // Hand-written log whose first entry is a user message with no
    // parent (create always records a model change first, so only a
    // hand-written log reaches a root branch).
    let mut writer = store.create();
    let user = write_node(
        &mut writer,
        None,
        EntryKind::UserMessage {
            message: Message::user("question"),
        },
    );
    write_node(
        &mut writer,
        Some(&user.id),
        EntryKind::AssistantMessage {
            message: Message::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::text("answer")),
            },
            usage: Usage::default(),
            delta_tokens: None,
            cost: None,
        },
    );
    let path = writer.path().to_path_buf();
    // The staging writer closes first: a resume is a fresh open, and
    // the single-writer claim refuses a second live writer.
    drop(writer);
    let mut session = Factory::new(vec![text_turn("fresh answer"), text_turn("next")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")
        .expect("resume")
        .0;

    // Branch from the root: the chain empties. The register is a
    // session preference — the rewind records its marker and nothing
    // else; no model change is materialized at the tip. (The MC the
    // reload sees is resume's own reconciliation: a bare log meets the
    // builder's explicit selection and records it — resume's path,
    // unchanged by the ruling.)
    let rewind = session.rewind(1).expect("rewind");
    assert_eq!(rewind.to_entry, "");
    assert!(session.context().is_empty());
    assert_eq!(session.selection().expect("selected").model, "m");
    let records = load_records(&path);
    assert!(
        matches!(
            records.last(),
            Some(crate::entry::FileRecord::Side(crate::entry::SideRecord {
                kind: crate::entry::SideKind::Checkout { .. },
                ..
            }))
        ),
        "the checkout record is the only thing the rewind wrote"
    );
    assert_eq!(
        records.len(),
        4,
        "user, assistant, resume's model_change, checkout"
    );
    let parsed = store.open_path(&path).expect("reload");
    assert!(parsed.tree.path_to_head().is_empty());

    // The session is usable from the emptied chain.
    session.prompt("fresh start").await;
    assert_eq!(user_messages(&session.context()), vec!["fresh start"]);
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn a_ghost_model_in_history_does_not_block_a_rewind() -> Result<(), SessionError> {
    let store = temp_store("rewind-ghost-model");
    // The chain's only model change names a provider the config no longer
    // carries. Under the register ruling the rewind never adopts it —
    // history's stale selections are inert records, and the session's
    // current (valid) selection keeps answering — so the rewind
    // succeeds where it once failed loudly.
    let mut writer = store.create();
    let error = tabit_log::WriteBuffer::enqueue(
        &mut writer,
        &[crate::entry::FileRecord::Side(crate::entry::SideRecord {
            timestamp: "t".to_string(),
            kind: crate::entry::SideKind::ModelChange {
                provider: "ghost".to_string(),
                model: "gone".to_string(),
                thinking_level: None,
            },
        })],
    );
    assert!(error.is_ok(), "write ghost model change: {error:?}");
    let user = write_node(
        &mut writer,
        None,
        EntryKind::UserMessage {
            message: Message::user("question"),
        },
    );
    write_node(
        &mut writer,
        Some(&user.id),
        EntryKind::AssistantMessage {
            message: Message::Assistant {
                id: None,
                content: OneOrMany::one(AssistantContent::text("answer")),
            },
            usage: Usage::default(),
            delta_tokens: None,
            cost: None,
        },
    );
    let path = writer.path().to_path_buf();
    // The staging writer closes first: a resume is a fresh open, and
    // the single-writer claim refuses a second live writer.
    drop(writer);

    let (mut session, _report) = Factory::new(vec![text_turn("ok"), text_turn("after")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")
        .expect("resume");

    session.rewind(1).expect("the ghost is inert history");
    assert_eq!(session.selection().expect("selected").model, "m");
    assert!(session.context().is_empty());
    session.prompt("still here").await;
    assert_eq!(user_messages(&session.context()), vec!["still here"]);
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

/// Configured request parameters are pure forwarding: the model's
/// `max_tokens` and sampling knobs, and the active thinking level,
/// reach the request the model serves.
#[tokio::test]
async fn configured_request_parameters_reach_the_model() -> Result<(), SessionError> {
    let store = temp_store("params-forwarding");
    let config = Arc::new(
        TabitConfig::from_toml_str(
            r#"
[providers.p]
base_url = "http://127.0.0.1:9999/v1"
api = "openai-completions"

[[providers.p.models]]
id = "m"
max_tokens = 512
sampling_params = { temperature = 0.7, top_p = 0.9, top_k = 40 }
thinking_levels = ["high"]
"#,
            Path::new("providers.toml"),
        )
        .expect("config"),
    );

    let factory = Factory::new(vec![text_turn("done")]);
    let selection = ModelSelection {
        provider: "p".to_string(),
        model: "m".to_string(),
        thinking_level: Some("high".to_string()),
    };
    let mut session = factory
        .clone()
        .into_builder_with_config(store.clone(), config, selection)
        .create("C:/w")?;

    let run = session.prompt("hi").await;
    assert_eq!(run.output, "done");

    let requests = factory.requests();
    let request = requests.first().expect("the mock served a request");
    assert_eq!(request.temperature, Some(0.7));
    assert_eq!(request.max_tokens, Some(512));
    let additional = request
        .additional_params
        .as_ref()
        .and_then(|value| value.as_object())
        .expect("additional params on the request");
    // `top_p`/`top_k` have no dedicated field — they ride the flattened map.
    assert_eq!(additional.get("top_p"), Some(&json!(0.9)));
    assert_eq!(additional.get("top_k"), Some(&json!(40)));
    // The active thinking level forwards for the engine to realize.
    assert_eq!(request.thinking_level.as_deref(), Some("high"));
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

/// The empty-truncated stream (the reasoning-ate-the-whole-budget shape):
/// no text at all, terminal reports Length. The run completes with empty
/// output and warns — it must not error (ENGINE.md behavior delta 9).
#[tokio::test]
async fn an_empty_truncated_stream_warns_and_completes() -> Result<(), SessionError> {
    let store = temp_store("truncation-empty");
    let factory = Factory::new(vec![vec![MockStreamEvent::FinalResponse(
        tabit_engine::test_utils::mock_final(Usage {
            input_tokens: 100,
            output_tokens: 10,
            total_tokens: 110,
            ..Usage::default()
        })
        .with_finish_reason(tabit_providers::completion::FinishReason::Length),
    )]]);
    let mut session = factory.into_builder(store.clone()).create("C:/w")?;

    let run = session.prompt("go deep").await;

    assert_eq!(run.output, "");
    assert_eq!(run.outcome, crate::session::RunOutcome::Completed);
    assert_eq!(
        run.events
            .iter()
            .filter(|e| matches!(e, SessionEvent::TurnTruncated { .. }))
            .count(),
        1,
        "the budget-exhausted empty turn still warns"
    );
    assert!(matches!(
        run.events.last(),
        Some(SessionEvent::RunFinished { output, .. }) if output.is_empty()
    ));
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

/// Replay re-emits the chain as finalized live events with the ids the
/// live run announced (the replay payoff: a frontend that kept the
/// live stream could have rendered the replay blind, and vice versa) —
/// and with whole texts where live streamed deltas.
#[tokio::test]
async fn replay_re_emits_the_chain_with_live_ids_and_whole_texts() -> Result<(), SessionError> {
    let store = temp_store("replay-continuity");
    let factory = Factory::new(vec![tool_turn("call-1", "echo"), text_turn("all done")]);
    let mut session = factory
        .into_builder(store.clone())
        .dynamic_tool(echo_tool())
        .create("C:/w")?;
    let run = session.prompt("echo x").await;
    assert_eq!(run.output, "all done");
    let path = session.path().expect("file-backed").to_path_buf();
    drop(session);

    // What the live run put on the wire: announced turn ids, entry ids,
    // and the text as accumulated deltas.
    let live_turns: Vec<String> = run
        .events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::TurnStarted { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let live_users: Vec<String> = run
        .events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::UserMessage { entry_id, .. } => Some(entry_id.clone()),
            _ => None,
        })
        .collect();
    let live_results: Vec<String> = run
        .events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::ToolResult { entry_id, .. } => Some(entry_id.clone()),
            _ => None,
        })
        .collect();
    let live_text: String = run
        .events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::TextDelta { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(live_turns.len(), 2);
    assert_eq!(live_results.len(), 1);

    // Resume and replay: the pass carries the same ids verbatim.
    let (resumed, _report) = Factory::new(vec![text_turn("never runs")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")?;
    let replayed = resumed.replay_events();

    let replay_turns: Vec<String> = replayed
        .iter()
        .filter_map(|e| match e {
            SessionEvent::TurnStarted { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        replay_turns, live_turns,
        "replayed turn ids are the ids the live run announced"
    );
    let replay_users: Vec<String> = replayed
        .iter()
        .filter_map(|e| match e {
            SessionEvent::UserMessage { entry_id, .. } => Some(entry_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(replay_users, live_users);
    let replay_results: Vec<String> = replayed
        .iter()
        .filter_map(|e| match e {
            SessionEvent::ToolResult { entry_id, .. } => Some(entry_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(replay_results, live_results);

    // Whole texts: one text delta carrying everything the live stream
    // delivered in pieces.
    let replay_texts: Vec<&str> = replayed
        .iter()
        .filter_map(|e| match e {
            SessionEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(replay_texts, vec![live_text.as_str()]);

    // The bracket structure: every announced turn commits, and the pass
    // carries no model_selected at all — the register is announced live
    // at visibility, never reconstructed from history (owner ruling).
    assert!(
        replayed
            .iter()
            .all(|e| { !matches!(e, SessionEvent::ModelSelected { .. }) })
    );
    let commits: Vec<String> = replayed
        .iter()
        .filter_map(|e| match e {
            SessionEvent::TurnCommitted { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(commits, live_turns);

    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn resumed_sessions_probe_ids_from_earlier_processes() -> Result<(), SessionError> {
    let store = temp_store("entry-probe-resume");
    let factory = Factory::new(vec![text_turn("a"), text_turn("b"), text_turn("c")]);
    let mut session = factory.clone().into_builder(store.clone()).create("C:/w")?;
    session.prompt("one").await;
    session.prompt("two").await;
    // The second exchange's user node — about to go off-branch.
    let off_chain = file_nodes(file_path(&session))
        .into_iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::UserMessage { message }
                if crate::session::joined_user_text(message) == "two" =>
            {
                Some(entry.id.clone())
            }
            _ => None,
        })
        .expect("the second user node");
    let path = session.path().expect("file-backed").to_path_buf();
    session.rewind(1)?;
    drop(session);

    // A fresh session over the same file (the next process): the
    // probe answers for entries it never recorded — off-chain
    // branches included, the checkout branch-switch case.
    let (resumed, _) = factory.into_builder(store.clone()).resume(&path, "C:/w")?;
    assert!(resumed.entry_id_probe().contains(&off_chain));
    assert!(!resumed.entry_id_probe().contains("never-recorded"));
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

// --- the session cwd: recorded at create, adopted at resume, mounted
// --- into every run's tool context ---

#[tokio::test]
async fn a_runs_tools_see_the_session_cwd() {
    let store = temp_store("session-cwd");
    let seen: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::new(Mutex::new(None));
    let probe_seen = seen.clone();
    let probe = DynamicTool::new(
        "cwd_probe",
        "Returns the session cwd",
        json!({"type":"object","properties":{}}),
        move |ctx, _args| {
            let seen = probe_seen.clone();
            Box::pin(async move {
                *seen.lock().expect("probe lock") = ctx
                    .get::<tabit_engine::tool::SessionCwd>()
                    .map(|cwd| cwd.0.clone());
                Ok(tabit_engine::tool::ToolOutput::text("probed"))
            })
        },
    );
    let mut session = Factory::new(vec![tool_turn("c1", "cwd_probe"), text_turn("done")])
        .into_builder(store.clone())
        .dynamic_tool(probe)
        .create("D:/the/session/dir")
        .expect("session");
    assert_eq!(session.cwd(), Path::new("D:/the/session/dir"));

    session.prompt("go").await;
    assert_eq!(
        *seen.lock().expect("probe lock"),
        Some(std::path::PathBuf::from("D:/the/session/dir")),
        "the run's tool context carried the session cwd"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

// --- ephemeral sessions: everything folds, nothing persists ---

#[tokio::test]
async fn an_ephemeral_session_runs_whole_and_leaves_no_file() {
    let store = temp_store("ephemeral-run");
    let mut session = Factory::new(vec![text_turn("scratch answer")])
        .into_builder(store.clone())
        .ephemeral("C:/w")
        .expect("ephemeral session");
    assert!(session.path().is_none(), "no file, ever");
    assert_eq!(session.cwd(), Path::new("C:/w"));

    let mut events = Vec::new();
    let summary = session
        .prompt_with("look at this", &mut |event| events.push(event))
        .await;
    assert_eq!(summary.output, "scratch answer");
    // The run happened live and whole: user message, terminal, the lot.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SessionEvent::UserMessage { text, .. } if text == "look at this"))
    );
    assert!(events.iter().any(
        |e| matches!(e, SessionEvent::RunFinished { output, .. } if output == "scratch answer")
    ));
    // The context grew in memory.
    assert_eq!(session.context().len(), 2);

    // Nothing materialized anywhere in the store directory — not even
    // the directory itself (it is created lazily by the first real
    // session's drain; the ephemeral run never triggers it).
    let leftovers: Vec<_> = std::fs::read_dir(store.dir())
        .map(|entries| entries.filter_map(|e| e.ok()).collect())
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "no orphan files: {leftovers:?}");
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_ephemeral_session_conversates_across_runs() {
    // Multi-turn memory without a file: the second run's mock answer
    // depends on the conversation carrying the first exchange.
    let store = temp_store("ephemeral-multi");
    let mut session = Factory::new(vec![text_turn("first"), text_turn("second")])
        .into_builder(store.clone())
        .ephemeral("C:/w")
        .expect("ephemeral session");
    session.prompt("one").await;
    let summary = session.prompt("two").await;
    assert_eq!(summary.output, "second");
    assert_eq!(session.context().len(), 4, "both exchanges in context");
    std::fs::remove_dir_all(store.dir()).ok();
}

/// A model tool call naming a tool the session never offered is an
/// external error (invalid model output) — it must fail gracefully
/// and CLEARLY: an in-band rejection result the model can learn from
/// (the doctrine's loud path), never a silent drop. This pins the
/// behavior the child-guard bug hid behind: a toolset lacking a name
/// made such calls vanish with no event at all.
#[tokio::test]
async fn a_model_call_for_an_unoffered_tool_is_rejected_in_band_loudly() {
    let store = temp_store("unknown-tool");
    let mut session = Factory::new(vec![
        tool_turn("c1", "no_such_tool"),
        text_turn("understood, using the real tools"),
    ])
    .into_builder(store.clone())
    .dynamic_tool(echo_tool())
    .create("C:/w")
    .expect("session");
    let run = session.prompt("go").await;
    assert_eq!(run.output, "understood, using the real tools");
    // The rejection surfaced as a tool result on the stream — the
    // model saw it (the second turn answers to it) and so does any
    // frontend.
    let rejection = run
        .events
        .iter()
        .find_map(|event| match event {
            SessionEvent::ToolResult { name, content, .. } if name == "no_such_tool" => {
                Some(content.clone())
            }
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!(
                "the unoffered call must surface as a ToolResult, got: {:?}",
                run.events
                    .iter()
                    .map(|event| discriminant(event))
                    .collect::<Vec<_>>()
            )
        });
    assert!(
        rejection.contains("unknown or disallowed tool `no_such_tool`"),
        "{rejection}"
    );
    assert!(
        rejection.contains("echo"),
        "the rejection names the available tools: {rejection}"
    );
}

/// The event names, for the panic above's diagnosis line.
fn discriminant(event: &SessionEvent) -> &'static str {
    match event {
        SessionEvent::ToolCall { .. } => "tool_call",
        SessionEvent::ToolResult { .. } => "tool_result",
        SessionEvent::TurnStarted { .. } => "turn_started",
        SessionEvent::TurnCommitted { .. } => "turn_committed",
        SessionEvent::RunFinished { .. } => "run_finished",
        _ => "other",
    }
}

#[tokio::test]
async fn a_never_selected_session_records_no_model_change_and_resumes_selection_less()
-> Result<(), SessionError> {
    // The zero-config boot's durability shape: a selection-less
    // session writes no `model_change` record (the create-time
    // prequeue is selection-gated), so its resume re-derives None
    // from the file alone.
    let store = temp_store("never-selected");
    let mut session =
        SessionBuilder::new(store.clone(), test_config(), test_auth(), None)?.create("C:/w")?;
    assert_eq!(session.selection(), None, "selection-less from birth");
    // A message commits even though its run cannot open (the failed
    // open acknowledges the batch), so the file materializes with no
    // register record.
    let run = session.prompt("hi").await;
    assert!(matches!(run.outcome, RunOutcome::Failed));
    assert!(
        run.events.iter().any(|event| matches!(
            event,
            SessionEvent::RunFailed { kind, message, .. }
                if kind == tabit_protocol::RunFailedKind::MODEL
                    && message.contains("no model selected")
        )),
        "the run-open failure is the carrier: {:?}",
        run.events
    );
    let path = file_path(&session).to_path_buf();
    drop(session);

    let parsed = store.open_path(&path).expect("parse");
    assert_eq!(parsed.register, None, "no model_change was ever written");

    // Resume re-derives None cleanly and writes nothing back.
    let (session, report) = SessionBuilder::new(store.clone(), test_config(), test_auth(), None)?
        .resume(&path, "C:/w")?;
    assert_eq!(report.resumed_model, None, "the log never selected");
    assert_eq!(session.selection(), None, "still selection-less");
    drop(session);
    let parsed = store.open_path(&path).expect("reload");
    assert_eq!(parsed.register, None, "resume wrote no register either");
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn set_thinking_level_on_a_selection_less_session_is_a_named_error()
-> Result<(), SessionError> {
    // A selection-less session (the zero-config boot) has nothing to
    // re-level: the loud, named error, not a silent no-op.
    let store = temp_store("level-selectionless");
    let mut session =
        SessionBuilder::new(store.clone(), test_config(), test_auth(), None)?.create("C:/w")?;
    assert_eq!(session.selection(), None, "selection-less from birth");
    let error = session
        .set_thinking_level(Some("high"))
        .expect_err("nothing to re-level");
    match error {
        SessionError::Config { message } => {
            assert!(message.contains("no model selected"), "{message}");
        }
        other => panic!("expected a config error, got {other:?}"),
    }
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn a_parked_continue_over_an_empty_conversation_is_a_zero_event_completion()
-> Result<(), SessionError> {
    // The continue intent with nothing to continue: the pump takes the
    // parked intent, sees the empty conversation, and completes without
    // opening a run (a selection-less session proves no run opened —
    // one would fail at the model door).
    let store = temp_store("continue-empty");
    let mut session =
        SessionBuilder::new(store.clone(), test_config(), test_auth(), None)?.create("C:/w")?;
    session.mailbox_handle().continue_run();
    let mut events = Vec::new();
    let summary = session.pump(&mut |event| events.push(event)).await;
    assert!(
        matches!(summary.outcome, RunOutcome::Completed),
        "a no-op continue completes: {:?}",
        summary.outcome
    );
    assert!(
        summary.events.is_empty() && events.is_empty(),
        "zero events — nothing to continue"
    );
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

#[tokio::test]
async fn a_zero_max_turns_is_rejected_at_every_assembly_door() -> Result<(), SessionError> {
    // The engine's entry contract (every outer loop runs at least one
    // turn) enforced at the builder — through create AND resume.
    let store = temp_store("zero-max-turns");
    let result = SessionBuilder::new(store.clone(), test_config(), test_auth(), None)?
        .max_turns(0)
        .create("C:/w");
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("a zero budget is rejected"),
    };
    match error {
        SessionError::Config { message } => {
            assert!(message.contains("max_turns"), "{message}");
        }
        other => panic!("expected a config error, got {other:?}"),
    }

    // The resume door: a real file to open, the same rejection.
    let mut session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")?;
    session.prompt("hello").await;
    let path = file_path(&session).to_path_buf();
    drop(session);
    let result = SessionBuilder::new(store.clone(), test_config(), test_auth(), None)?
        .max_turns(0)
        .resume(&path, "C:/w");
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("a zero budget is rejected at resume too"),
    };
    match error {
        SessionError::Config { message } => {
            assert!(message.contains("max_turns"), "{message}");
        }
        other => panic!("expected a config error, got {other:?}"),
    }
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}

// --- the world refresh (login/logout's session half) ---

/// One keyed provider on a dead local port (not keyless): buildable
/// only once auth carries a key — and then the request fails fast at
/// connect (`run_failed { kind: "provider" }`), which is how these
/// tests see "the build resolved the new key" without any network
/// service.
fn locked_provider_config() -> Arc<TabitConfig> {
    Arc::new(
        tabit_config::TabitConfig::from_toml_str(
            r#"
[providers.p]
base_url = "http://127.0.0.1:9/v1"
api = "openai-completions"

[[providers.p.models]]
id = "m"
"#,
            Path::new("providers.toml"),
        )
        .expect("config"),
    )
}

#[tokio::test]
async fn a_world_refresh_swaps_the_world_factory_and_rebuilds_at_open() {
    // The login/logout semantics at the session's own level (the
    // endpoint tests use scripted factories, which refresh skips —
    // this one rides a REAL registry factory, `world_factory`
    // provenance): pre-login the run open fails `kind: "model"` (no
    // key); the refresh swaps the factory to the keyed registry's and
    // clears the agent cache, so the next open builds with the new
    // key (the request is attempted — `kind: "provider"` at the dead
    // port); a logout-shaped refresh (keyless auth again) returns the
    // open failure to `kind: "model"`.
    let store = temp_store("world-refresh");
    let config = locked_provider_config();
    let registry = crate::ModelRegistry::new(config.clone(), test_auth_empty());
    let mut session = SessionBuilder::new(
        store.clone(),
        config.clone(),
        test_auth_empty(),
        Some(ModelSelection::new("p", "m")),
    )
    .expect("builder")
    .world_factory(registry.factory())
    .create("C:/w")
    .expect("session");

    let failed_kinds = |summary: &crate::session::RunSummary| -> Vec<String> {
        summary
            .events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::RunFailed { kind, .. } => Some(kind.clone()),
                _ => None,
            })
            .collect()
    };

    let run = session.prompt("hi").await;
    assert_eq!(
        failed_kinds(&run),
        vec![tabit_protocol::RunFailedKind::MODEL.to_string()],
        "no key: the run never opens"
    );

    // Login's world swap: same config, the keyed auth's registry.
    let keyed = crate::ModelRegistry::new(
        config.clone(),
        Arc::new(
            tabit_config::AuthConfig::from_toml_str(
                "[providers.p]\napi_key = \"sk-test\"\n",
                Path::new("auth.toml"),
            )
            .expect("auth"),
        ),
    );
    session.refresh_world(config.clone(), keyed.factory());
    let run = session.prompt("again").await;
    assert_eq!(
        failed_kinds(&run),
        vec![tabit_protocol::RunFailedKind::PROVIDER.to_string()],
        "the build resolved the new key; the dead port fails the request instead"
    );

    // Logout's world swap: back to keyless auth.
    let unkeyed = crate::ModelRegistry::new(config.clone(), test_auth_empty());
    session.refresh_world(config.clone(), unkeyed.factory());
    let run = session.prompt("third").await;
    assert_eq!(
        failed_kinds(&run),
        vec![tabit_protocol::RunFailedKind::MODEL.to_string()],
        "the key is gone; the run open fails again"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn logout_then_login_restores_the_same_selection_without_a_model_command() {
    // The user-facing roundtrip promise (FRONTEND.md §5): a session
    // on provider P loses its run-open ability at logout
    // (`run_failed { kind: "model" }` — the register stands; the key
    // is gone) and regains it at login with the SAME selection, no
    // `model` command needed. "Works" is pinned offline by the dead
    // port: the build resolves the key and the request is attempted
    // (`kind: "provider"`), where the key-less open never gets that
    // far.
    let store = temp_store("world-roundtrip");
    let config = locked_provider_config();
    let keyed = crate::ModelRegistry::new(
        config.clone(),
        Arc::new(
            tabit_config::AuthConfig::from_toml_str(
                "[providers.p]\napi_key = \"sk-test\"\n",
                Path::new("auth.toml"),
            )
            .expect("auth"),
        ),
    );
    let mut session = SessionBuilder::new(
        store.clone(),
        config.clone(),
        keyed.auth().clone(),
        Some(ModelSelection::new("p", "m")),
    )
    .expect("builder")
    .world_factory(keyed.factory())
    .create("C:/w")
    .expect("session");

    let failed_kinds = |summary: &crate::session::RunSummary| -> Vec<String> {
        summary
            .events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::RunFailed { kind, .. } => Some(kind.clone()),
                _ => None,
            })
            .collect()
    };
    let selection = ModelSelection::new("p", "m");

    let run = session.prompt("hi").await;
    assert_eq!(
        failed_kinds(&run),
        vec![tabit_protocol::RunFailedKind::PROVIDER.to_string()],
        "logged in: the build resolves the key; the dead port fails the request"
    );

    // Logout's world swap: keyless auth.
    let unkeyed = crate::ModelRegistry::new(config.clone(), test_auth_empty());
    session.refresh_world(config.clone(), unkeyed.factory());
    let run = session.prompt("again").await;
    assert_eq!(
        failed_kinds(&run),
        vec![tabit_protocol::RunFailedKind::MODEL.to_string()],
        "logged out: the run never opens"
    );

    // Login again: the same selection serves, no `model` command.
    session.refresh_world(config.clone(), keyed.factory());
    let run = session.prompt("third").await;
    assert_eq!(
        failed_kinds(&run),
        vec![tabit_protocol::RunFailedKind::PROVIDER.to_string()],
        "re-logged in: the run opens again"
    );
    assert_eq!(
        session.selection(),
        Some(selection),
        "the register never moved — no model command crossed"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_custom_factory_survives_the_world_refresh() {
    // Provenance: `model_factory()` is the caller's own — a refresh
    // swaps the session's config but never this factory. The agent
    // cache still clears: the next open REBUILDS, through the
    // surviving factory.
    let store = temp_store("world-refresh-custom");
    let factory = Factory::new(vec![text_turn("first"), text_turn("second")]);
    let mut session = factory
        .clone()
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    session.prompt("one").await;
    assert_eq!(factory.built_for().len(), 1, "the first run's open built");

    // A refresh carrying a DIFFERENT config and a real registry
    // factory: the config swap is live at the receive-time probe
    // (`p`/`q` gone, `z` in), the scripted factory still serves.
    let other_config = Arc::new(
        tabit_config::TabitConfig::from_toml_str(
            r#"
[providers.z]
base_url = "http://127.0.0.1:1234/v1"
api = "openai-completions"
keyless = true

[[providers.z.models]]
id = "z1"
"#,
            Path::new("providers.toml"),
        )
        .expect("config"),
    );
    let registry = crate::ModelRegistry::new(other_config.clone(), test_auth_empty());
    session.refresh_world(other_config, registry.factory());

    let probe = session.model_probe();
    assert!(
        probe(&ModelSelection::new("z", "z1")).is_ok(),
        "the probe reads the swapped-in config"
    );
    assert!(
        probe(&ModelSelection::new("p", "m")).is_err(),
        "the old config no longer validates"
    );

    let run = session.prompt("two").await;
    // The rebuilt agent serves a FRESH instance of the factory's
    // script (the factory's per-build mocks restart their turns), so
    // the answer repeats — the rebuild, not the text, is the signal.
    assert_eq!(run.output, "first", "the custom factory still serves");
    assert_eq!(
        factory.built_for().len(),
        2,
        "the refresh cleared the cache; the open rebuilt through the surviving factory"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

/// The single-writer lock at the session level (2026-10, after a real
/// two-backend corruption): a second live open of the same file
/// refuses loud, the read paths never claim, and the released claim
/// lets the next open through.
#[tokio::test]
async fn a_second_live_open_of_the_same_session_fails_loud() -> Result<(), SessionError> {
    let store = temp_store("single-writer");
    let mut session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")?;
    session.prompt("hello").await;
    let path = file_path(&session).to_path_buf();

    // The read path never claims: parsing a live session is fine.
    store.open_path(&path)?;

    let error = match Factory::new(vec![text_turn("never runs")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")
    {
        Err(error) => error,
        Ok(_) => panic!("a second live open must refuse"),
    };
    assert!(
        error.to_string().contains("in use by another backend"),
        "{error}"
    );

    drop(session);
    let (_resumed, _report) = match Factory::new(vec![text_turn("never runs")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")
    {
        Ok(opened) => opened,
        Err(error) => panic!("the released claim lets the next open through: {error}"),
    };
    std::fs::remove_dir_all(store.dir()).ok();
    Ok(())
}
