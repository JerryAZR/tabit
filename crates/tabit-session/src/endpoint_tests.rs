//! Endpoint tests: the host over a scripted mock session — command
//! semantics, stream stamps, multi-session routing, and the
//! termination contract.

use super::*;
use crate::SessionEvent;
use crate::tests::{Factory, echo_tool, temp_store, text_turn, text_turn_reported, tool_turn};
use serde_json::json;
use std::time::Duration;
use tabit_engine::tool::{DynamicTool, ToolOutput};
use tabit_protocol::{DiscardedMessage, MessageOrigin, ModelSelection, SessionCommand};

/// Wiring whose builders refuse (tests that never drive session
/// lifecycle); the store stays real so the catalog is honest.
fn plain_wiring(store: &SessionStore) -> SessionHostWiring {
    SessionHostWiring {
        node: std::sync::Arc::new(crate::Node::new("test")),
        boot_parent: None,
        boot_parent_call: None,
        store: store.clone(),
    }
}

fn child_wiring(store: &SessionStore) -> SessionHostWiring {
    SessionHostWiring {
        boot_parent: Some("parent-session".to_string()),
        ..plain_wiring(store)
    }
}

use crate::tests::plain_data;

/// The boot session id, as the host's consumer learns it.
fn boot_id(handle: &SessionHost) -> String {
    handle.info().session_id.clone()
}

/// A tool that takes real time, so a run is provably in flight while the
/// actor processes commands sent alongside it (the instant mock would
/// let the run finish first).
fn slow_tool() -> DynamicTool {
    DynamicTool::new(
        "slow",
        "Sleeps, then echoes",
        json!({"type":"object","properties":{"value":{"type":"string"}}}),
        |_ctx, args| {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                Ok(ToolOutput::text(
                    args.get("value").and_then(|v| v.as_str()).unwrap_or(""),
                ))
            })
        },
    )
}

/// A tool whose body blocks its thread outright — no awaits, no token
/// observation, the worst-behaved body the execution substrate must
/// absorb (tabit-engine dispatches bodies onto a sidecar runtime).
fn blocking_tool() -> DynamicTool {
    DynamicTool::new(
        "blocking",
        "Blocks its thread for seconds",
        json!({"type":"object","properties":{"value":{"type":"string"}}}),
        |_ctx, _args| {
            Box::pin(async move {
                std::thread::sleep(Duration::from_secs(3));
                Ok(ToolOutput::text("done"))
            })
        },
    )
}

/// Whether the event ends a pump iteration (every run terminates with
/// exactly one of these).
fn terminal(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::RunFinished { .. }
            | SessionEvent::RunAborted { .. }
            | SessionEvent::RunFailed { .. }
    )
}

/// Collect frames until the host winds down: closing the command side
/// lets every in-flight pump finish, then the stream ends.
async fn drain(handle: &mut SessionHost) -> Vec<EventFrame> {
    handle.close_commands();
    let mut frames = Vec::new();
    while let Some(frame) = handle.next_event().await {
        frames.push(frame);
    }
    frames
}

fn user_texts(frames: &[EventFrame]) -> Vec<String> {
    frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::UserMessage { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The model-visible text of each `user_message` (v25): `expanded`
/// when the door appended to the message, the authored `text`
/// otherwise.
fn user_expanded(frames: &[EventFrame]) -> Vec<String> {
    frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::UserMessage { text, expanded, .. } => {
                Some(expanded.clone().unwrap_or_else(|| text.clone()))
            }
            _ => None,
        })
        .collect()
}

fn finished_outputs(frames: &[EventFrame]) -> Vec<String> {
    frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::RunFinished { output, .. } => Some(output.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn startup_degradations_are_the_workers_first_frames() {
    let store = temp_store("endpoint-notes");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        vec![tabit_protocol::StartupNotice::preference(
            "default_model `gone` is not usable",
        )],
        plain_wiring(&store),
        plain_data(),
    );
    let id = boot_id(&handle);

    handle.message(&id, "go");
    let frames = drain(&mut handle).await;

    // The boot's session_opened leads (every session becoming visible
    // is announced the same way), then the degradation as a
    // `model`-kind error (external errors ride the channel; stderr is
    // not a frontend concern), ahead of the catalog and any run event.
    assert!(matches!(
        frames.first().map(|f| &f.event),
        Some(SessionEvent::SessionOpened { .. })
    ));
    match frames.get(1).map(|f| &f.event) {
        Some(SessionEvent::Notice {
            id, level, text, ..
        }) => {
            assert_eq!(id, tabit_protocol::NoticeId::MODEL_PREFERENCE);
            assert_eq!(*level, tabit_protocol::NoticeLevel::Warn);
            assert!(text.contains("default_model"), "{text}");
        }
        other => panic!("the degradation must follow session_opened, got {other:?}"),
    }
    // The catalog follows the notes, ahead of any run event.
    assert!(matches!(
        frames.get(2).map(|f| &f.event),
        Some(SessionEvent::SessionsAvailable { .. })
    ));
    assert!(
        frames
            .iter()
            .filter(|f| matches!(f.event, SessionEvent::Notice { .. }))
            .count()
            == 1,
        "exactly one error frame for one note"
    );
    assert_eq!(finished_outputs(&frames), vec!["hi"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn the_skills_catalog_is_the_sessions_stamped() {
    // The session-level catalog ruling (2026-09, landed): each
    // session's `skills_available` is stamped with its stream and
    // lands right after its `session_opened`, ahead of the
    // backend-level session catalog — the session's own fact, not
    // the process's.
    let store = temp_store("endpoint-skills");
    // One registered entry is what `available()` snapshots (the
    // discovery pass itself is the binary's business).
    let mut catalog = crate::skills::Skills::default();
    assert!(catalog.register(crate::skills::SkillEntry {
        name: "lint".to_string(),
        description: "Lint".to_string(),
        base_dir: "C:/w/.tabit/skills/lint".into(),
        skill_file: "C:/w/.tabit/skills/lint/SKILL.md".into(),
        level: crate::skills::SkillLevel::Workspace,
    }));
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .skills(std::sync::Arc::new(catalog))
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.message(&id, "go");
    let frames = drain(&mut handle).await;
    let positions: Vec<(usize, &str)> = frames
        .iter()
        .enumerate()
        .filter_map(|(index, frame)| match &frame.event {
            SessionEvent::SessionOpened { .. } => Some((index, "opened")),
            SessionEvent::SkillsAvailable { skills, .. } => {
                assert_eq!(skills.len(), 1);
                assert_eq!(skills[0].name, "lint");
                assert_eq!(
                    frame.stream.as_ref().map(|s| s.as_str()),
                    Some(id.as_str()),
                    "stamped with the session's stream"
                );
                Some((index, "skills"))
            }
            SessionEvent::SessionsAvailable { .. } => Some((index, "sessions")),
            _ => None,
        })
        .collect();
    assert_eq!(
        positions,
        vec![(0, "opened"), (1, "skills"), (2, "sessions")],
        "{positions:?}"
    );
    std::fs::remove_dir_all(store.dir()).ok();

    // Empty discovery announces nothing — no empty frames, and with
    // per-stream folding the absence is unambiguous.
    let store = temp_store("endpoint-skills-empty");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.message(&id, "go");
    let frames = drain(&mut handle).await;
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f.event, SessionEvent::SkillsAvailable { .. })),
        "no empty announcement"
    );
}

#[tokio::test]
async fn the_models_catalog_announces_once_unstamped_after_the_extension_catalog() {
    // v21: the usable model catalog is a backend-level boot
    // announcement — exactly one frame, no stream stamp, ordered
    // after `extensions_available`, its content the registry's fold
    // (the endpoint only emits; the fold's own tests are the
    // registry's). v22: `providers_available` follows it in the same
    // boot act — every configured provider with its winning key
    // source, usable or not.
    let store = temp_store("endpoint-models");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let registry = crate::ModelRegistry::new_with_catalog_status(
        std::sync::Arc::new(
            tabit_config::TabitConfig::from_toml_str(
                r#"
[providers.local]
base_url = "http://127.0.0.1:1234/v1"
api = "openai-completions"
keyless = true

[[providers.local.models]]
id = "m"
context_window = 128000
thinking_levels = ["off", "high"]

[providers.locked]
base_url = "https://locked.example/v1"
api = "openai-completions"

[[providers.locked.models]]
id = "l1"
"#,
                std::path::Path::new("providers.toml"),
            )
            .expect("config"),
        ),
        std::sync::Arc::new(tabit_config::AuthConfig::default()),
        crate::CatalogStatus::Updated {
            version: "20261014-886d930945".to_string(),
        },
    );
    let data = SessionHostData {
        extensions: tabit_protocol::ExtensionsCatalog {
            extensions: vec![tabit_protocol::AvailableExtension {
                name: "echo".to_string(),
                version: "0.1.0".to_string(),
                description: None,
                dir: "C:/u/.tabit/extensions/echo".to_string(),
                status: "alive".to_string(),
                reason: None,
                tools: Vec::new(),
                hooks: Vec::new(),
            }],
            conflicts: Vec::new(),
        },
        world: crate::registry::current_world(registry),
        auth_path: None,
        ..plain_data()
    };
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), data);
    handle.message(&boot_id(&handle), "go");
    let frames = drain(&mut handle).await;

    let mut extensions_at = None;
    let mut announced = Vec::new();
    let mut providers_announced = Vec::new();
    let mut catalog_blocks = Vec::new();
    for (index, frame) in frames.iter().enumerate() {
        match &frame.event {
            SessionEvent::ExtensionsAvailable { .. } => extensions_at = Some(index),
            SessionEvent::ModelsAvailable { providers } => {
                assert_eq!(frame.stream, None, "backend-level: no stream stamp");
                announced.push((index, providers));
            }
            SessionEvent::ProvidersAvailable {
                providers, catalog, ..
            } => {
                assert_eq!(frame.stream, None, "backend-level: no stream stamp");
                providers_announced.push((index, providers));
                catalog_blocks.push(catalog);
            }
            _ => {}
        }
    }
    let extensions_at = extensions_at.expect("the extension catalog announced");
    assert_eq!(
        announced.len(),
        1,
        "exactly one model catalog per boot — never a per-session repeat"
    );
    let (models_at, providers) = announced[0];
    assert!(
        models_at > extensions_at,
        "models_available follows extensions_available"
    );
    // The usable fold crossed the wire: `locked` (no key, not
    // keyless) is absent from the picker list with its models; the
    // usable provider's stated facts and the dial's names ride.
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].id, "local");
    assert_eq!(providers[0].models.len(), 1);
    let model = &providers[0].models[0];
    assert_eq!(model.id, "m");
    assert_eq!(model.context_window, Some(128_000));
    assert_eq!(model.max_tokens, None, "unstated stays absent");
    assert_eq!(model.thinking_levels, vec!["off", "high"]);
    // v22: the provider catalog follows the model catalog in the
    // same act, once, covering EVERY configured provider — `locked`
    // reports `auth: "none"` (the login target), `local` reports
    // `keyless`.
    assert_eq!(
        providers_announced.len(),
        1,
        "exactly one provider catalog per boot"
    );
    let (providers_at, statuses) = providers_announced[0];
    assert_eq!(
        providers_at,
        models_at + 1,
        "providers_available immediately follows models_available"
    );
    assert_eq!(
        statuses
            .iter()
            .map(|p| (p.id.as_str(), p.auth))
            .collect::<Vec<_>>(),
        vec![
            ("local", tabit_protocol::ProviderAuth::Keyless),
            ("locked", tabit_protocol::ProviderAuth::None),
        ],
        "every configured provider, usable or not, with its key source"
    );
    // v26: the registry's boot status rides the same frame.
    assert_eq!(
        catalog_blocks.as_slice(),
        [&tabit_protocol::CatalogChannelStatus {
            state: tabit_protocol::CatalogState::Updated,
            version: Some("20261014-886d930945".to_string()),
        }]
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_empty_models_catalog_still_announces() {
    // The all-unusable boot (e.g. an explicit `--model` on a key-less
    // provider — the explicit rung of `default_selection` validates
    // existence only, so this boots): `providers: []` is the legal
    // state and the frame STILL emits — absence of the frame means
    // "protocol older than v21", never "no models".
    let store = temp_store("endpoint-models-empty");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    handle.message(&boot_id(&handle), "go");
    let frames = drain(&mut handle).await;
    let catalogs: Vec<(Option<StreamId>, usize)> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::ModelsAvailable { providers, .. } => {
                Some((frame.stream.clone(), providers.len()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(catalogs.len(), 1, "exactly one announcement, even empty");
    assert_eq!(catalogs[0].0, None, "backend-level: no stream stamp");
    assert_eq!(catalogs[0].1, 0, "no usable models at this backend");
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn the_providers_catalog_announces_all_four_auth_states() {
    // v22: `providers_available` is unstamped, unconditional, and
    // covers every configured provider with its winning key source —
    // stored (auth.toml) over env (a set `api_key_env` var) over
    // declared keyless over none.
    let var = "TABIT_SESSION_TEST_ENDPOINT_ENV_KEY";
    // SAFETY: unique variable name; set and removed around the test.
    unsafe {
        std::env::set_var(var, "env-secret");
    }
    let store = temp_store("endpoint-providers");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let registry = crate::ModelRegistry::new(
        std::sync::Arc::new(
            tabit_config::TabitConfig::from_toml_str(
                &format!(
                    r#"
[providers.env-backed]
base_url = "https://env.example/v1"
api = "openai-completions"
api_key_env = "{var}"

[[providers.env-backed.models]]
id = "e1"

[providers.keyless]
base_url = "http://127.0.0.1:1234/v1"
api = "openai-completions"
keyless = true

[[providers.keyless.models]]
id = "k1"

[providers.locked]
base_url = "https://locked.example/v1"
api = "openai-completions"

[[providers.locked.models]]
id = "l1"

[providers.stored]
base_url = "https://stored.example/v1"
api = "openai-completions"
keyless = true

[[providers.stored.models]]
id = "s1"
"#
                ),
                std::path::Path::new("providers.toml"),
            )
            .expect("config"),
        ),
        std::sync::Arc::new(
            tabit_config::AuthConfig::from_toml_str(
                "[providers.stored]\napi_key = \"sk-stored\"\n",
                std::path::Path::new("auth.toml"),
            )
            .expect("auth"),
        ),
    );
    let data = SessionHostData {
        world: crate::registry::current_world(registry),
        auth_path: None,
        ..plain_data()
    };
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), data);
    handle.message(&boot_id(&handle), "go");
    let frames = drain(&mut handle).await;

    let announced: Vec<&Vec<tabit_protocol::ProviderStatus>> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::ProvidersAvailable { providers, .. } => {
                assert_eq!(frame.stream, None, "backend-level: no stream stamp");
                Some(providers)
            }
            _ => None,
        })
        .collect();
    assert_eq!(announced.len(), 1, "exactly one provider catalog per boot");
    assert_eq!(
        announced[0]
            .iter()
            .map(|p| (p.id.as_str(), p.auth))
            .collect::<Vec<_>>(),
        vec![
            ("env-backed", tabit_protocol::ProviderAuth::Env),
            ("keyless", tabit_protocol::ProviderAuth::Keyless),
            ("locked", tabit_protocol::ProviderAuth::None),
            // Keyless WITH a stored key reports stored — the explicit
            // act wins over the fallback declaration.
            ("stored", tabit_protocol::ProviderAuth::Stored),
        ],
        "all four auth states, in resolution order's winning form"
    );
    // SAFETY: see above.
    unsafe {
        std::env::remove_var(var);
    }
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_idle_message_runs_to_completion_over_the_stream() {
    let store = temp_store("endpoint-idle");
    let session = Factory::new(vec![text_turn("hello there")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "hi");
    let frames = drain(&mut handle).await;

    // Every frame is stamped with the session's own stream (its id),
    // the run is bracketed by its user message and terminal, and
    // acceptance is observable.
    // Session frames carry the stamp; the catalog is backend-level.
    assert!(
        frames
            .iter()
            .all(|f| f.stream.as_ref().is_none_or(|s| s.as_str() == id))
    );
    assert_eq!(user_texts(&frames), vec!["hi"]);
    assert_eq!(finished_outputs(&frames), vec!["hello there"]);
    assert!(matches!(
        frames.last().map(|f| &f.event),
        Some(SessionEvent::RunFinished { .. })
    ));

    // The info block carries the startup facts, and closing stats landed.
    assert!(!handle.info().resumed, "the boot session is fresh");
    assert!(
        handle.closing_stats().is_some(),
        "stats captured at wind-down"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_message_mid_run_steers_instead_of_starting_a_second_run() {
    let store = temp_store("endpoint-steer");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("done after steer")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "run the tool");
    // A second message while the run is in flight: submitted from the
    // event-stream side while the slow tool is mid-execution (a fast tool
    // never yields, so the run would finish before the submit lands and
    // the message would start a second run instead), steered into the
    // current run rather than queueing a second one.
    let mut submitted = false;
    let mut frames = Vec::new();
    while let Some(frame) = handle.next_event().await {
        if !submitted && matches!(frame.event, SessionEvent::ToolCall { .. }) {
            submitted = true;
            handle.message(&id, "also this");
        }
        if terminal(&frame.event) {
            handle.close_commands();
        }
        frames.push(frame);
    }
    assert!(submitted, "the steer landed mid-run");
    assert_eq!(user_texts(&frames), vec!["run the tool", "also this"]);
    // One run total: the steer extended it rather than queueing another.
    assert_eq!(finished_outputs(&frames), vec!["done after steer"]);

    // The waiting steer was acknowledged at submit (`message_queued`),
    // and only that message — the initial idle send never queues (it
    // drains immediately; `user_message` is its acknowledgment).
    let queued: Vec<(String, String)> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::MessageQueued { id, text } => Some((id.clone(), text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        queued.len(),
        1,
        "exactly one queued acknowledgment, for the mid-run submit"
    );
    assert_eq!(queued[0].1, "also this");
    // One closed ledger: a user_message carrying that same id resolves it.
    let steer_id = &queued[0].0;
    assert!(
        frames.iter().any(|frame| matches!(&frame.event,
            SessionEvent::UserMessage { text, entry_id, .. }
                if text == "also this" && entry_id == steer_id)),
        "the steer's user_message resolves its queued id"
    );
    // And the id is real: the branch's steer node keeps it verbatim.
    let branch = file_branch(&store, &handle.info().session_path);
    assert!(
        branch.iter().any(|entry| matches!(&entry.kind,
            crate::EntryKind::UserMessage { message }
                if entry.id == *steer_id && crate::session::joined_user_text(message) == "also this")),
        "the steer's born-early id is its node's id"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_idle_child_returns_all_weak_input_without_opening_a_run() {
    let store = temp_store("endpoint-child-weak-idle");
    let session = Factory::new(vec![text_turn("must not run")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), child_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "do not start this");
    let frames = drain(&mut handle).await;
    assert!(user_texts(&frames).is_empty(), "no message entered history");
    assert!(
        !frames.iter().any(|frame| terminal(&frame.event)),
        "weak-only admission emitted no run terminal"
    );
    let discarded: Vec<&DiscardedMessage> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::MessagesDiscarded { messages } => Some(messages),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(discarded.len(), 1);
    assert_eq!(discarded[0].text, "do not start this");
    assert!(
        frames.iter().all(|frame| {
            frame.stream.as_ref().is_none_or(|stream| {
                stream.as_str() == id || matches!(frame.event, SessionEvent::SessionOpened { .. })
            })
        }),
        "the returned draft rides the child session's stream"
    );
}

#[tokio::test]
async fn human_input_steers_an_agent_owned_child_run() {
    let store = temp_store("endpoint-child-steer");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("child done")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), child_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.command_link().send(SessionCommand::Message {
        session: id.clone(),
        text: "parent task".to_string(),
        origin: MessageOrigin::Agent,
    });

    let mut submitted = false;
    let mut frames = Vec::new();
    while let Some(frame) = handle.next_event().await {
        if !submitted && matches!(frame.event, SessionEvent::ToolCall { .. }) {
            submitted = true;
            handle.message(&id, "human correction");
        }
        if terminal(&frame.event) {
            handle.close_commands();
        }
        frames.push(frame);
    }
    assert!(submitted, "the human steer landed during the parent run");
    assert_eq!(user_texts(&frames), vec!["parent task", "human correction"]);
    assert_eq!(
        finished_outputs(&frames),
        vec!["child done"],
        "weak input joined the active run instead of starting another"
    );
}

#[tokio::test]
async fn two_rapid_messages_both_land_in_order() {
    let store = temp_store("endpoint-rapid");
    let session = Factory::new(vec![text_turn("a"), text_turn("b")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "first");
    handle.message(&id, "second");
    let frames = drain(&mut handle).await;

    // Rapid messages deterministically batch: pushes are synchronous
    // and the worker only wakes once the caller yields, so both land in
    // one drain — one run, both messages as its opening input, one
    // completion. (On a multi-thread runtime a push racing the worker's
    // drain may steer instead; the guarantee is no-loss and order, and
    // single-threaded schedulers — tests, scripts — get exact batching.)
    assert_eq!(user_texts(&frames), vec!["first", "second"]);
    assert_eq!(finished_outputs(&frames), vec!["a"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn abort_while_idle_discards_queued_messages() {
    let store = temp_store("endpoint-abort-idle");
    let session = Factory::new(vec![text_turn("never")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // Queued while idle (the worker cannot have started: no await yet),
    // then stopped before any run: the queue goes with it.
    handle.message(&id, "queued one");
    handle.message(&id, "queued two");
    handle.abort(&id);
    let frames = drain(&mut handle).await;
    // No run ever happened — and nothing user-authored leaves
    // silently (flag 6): both queued pairs come back as one
    // `messages_discarded`, after session_opened and the catalogs
    // (the model catalog is unconditional — v21).
    let types: Vec<&str> = frames
        .iter()
        .map(|f| match &f.event {
            SessionEvent::SessionOpened { .. } => "session_opened",
            SessionEvent::SessionsAvailable { .. } => "sessions_available",
            SessionEvent::ModelsAvailable { .. } => "models_available",
            SessionEvent::ProvidersAvailable { .. } => "providers_available",
            SessionEvent::ModelSelected { .. } => "model_selected",
            SessionEvent::MessagesDiscarded { .. } => "messages_discarded",
            _ => "other",
        })
        .collect();
    assert_eq!(
        types,
        vec![
            "session_opened",
            "sessions_available",
            "models_available",
            "providers_available",
            // The fresh boot's creation announcement (v24).
            "model_selected",
            "messages_discarded"
        ]
    );
    let texts: Vec<String> = match &frames[5].event {
        SessionEvent::MessagesDiscarded { messages } => {
            messages.iter().map(|m| m.text.clone()).collect()
        }
        _ => panic!("expected the discard: {frames:?}"),
    };
    assert_eq!(texts, vec!["queued one", "queued two"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn abort_mid_run_discards_the_queue_and_ends_the_run() {
    let store = temp_store("endpoint-abort");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("never")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "run the tool");
    let mut saw_aborted = false;
    let mut queued = 0;
    let mut sent = false;
    let mut frames = Vec::new();
    while let Some(frame) = handle.next_event().await {
        match &frame.event {
            SessionEvent::ToolCall { .. } if !sent => {
                // Queued behind the run, then stopped — while the tool is
                // still executing, so the abort provably lands mid-run.
                // Both through a link, covering the link's command
                // dispatch.
                sent = true;
                let link = handle.command_link();
                link.send(SessionCommand::Message {
                    session: id.clone(),
                    text: "queued behind".to_string(),
                    origin: MessageOrigin::Human,
                });
                link.send(SessionCommand::Abort {
                    session: id.clone(),
                });
            }
            SessionEvent::RunAborted { .. } => saw_aborted = true,
            SessionEvent::UserMessage { text, .. } if text != "run the tool" => queued += 1,
            _ => {}
        }
        if terminal(&frame.event) {
            handle.close_commands();
        }
        frames.push(frame);
    }
    assert!(saw_aborted);
    assert_eq!(queued, 0, "the queued message was discarded");
    // The discard came back as an event: immediately, from the abort
    // site (before the run's terminal — the handler speaks the moment
    // it clears), its id matching the `message_queued` acknowledgment
    // the submit earned mid-run.
    let aborted_at = frames
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::RunAborted { .. }))
        .expect("an abort terminal");
    let discards: Vec<(usize, Vec<(String, String)>)> = frames
        .iter()
        .enumerate()
        .filter_map(|(index, frame)| match &frame.event {
            SessionEvent::MessagesDiscarded { messages } => Some((
                index,
                messages
                    .iter()
                    .map(|m| (m.id.clone(), m.text.clone()))
                    .collect(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        discards.len(),
        1,
        "one discard event carrying the cleared queue"
    );
    let (discard_at, pairs) = &discards[0];
    assert!(
        *discard_at < aborted_at,
        "the discard notice is immediate — it precedes the terminal"
    );
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].1, "queued behind");
    let acknowledged = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::MessageQueued { id, text } => Some((id.clone(), text.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        acknowledged,
        vec![(pairs[0].0.clone(), "queued behind".to_string())],
        "the discarded pair's id is the one message_queued announced"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

/// The harness-responsiveness pin, end to end: abort must preempt
/// promptly even while a tool body blocks its thread — the run's
/// terminal may not wait on tool-body behavior.
#[tokio::test]
async fn abort_preempts_while_a_tool_body_blocks() {
    let store = temp_store("endpoint-abort-blocking");
    let session = Factory::new(vec![tool_turn("t1", "blocking"), text_turn("never")])
        .into_builder(store.clone())
        .dynamic_tool(blocking_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "run the tool");
    let mut abort_sent_at = None;
    let mut saw_aborted = false;
    while let Some(frame) = handle.next_event().await {
        if matches!(frame.event, SessionEvent::ToolCall { .. }) && abort_sent_at.is_none() {
            // The body is provably mid-block: three seconds, no token
            // observation.
            abort_sent_at = Some(std::time::Instant::now());
            handle.abort(&id);
        }
        if matches!(frame.event, SessionEvent::RunAborted { .. }) {
            saw_aborted = true;
            let elapsed = abort_sent_at.expect("abort sent").elapsed();
            assert!(
                elapsed < Duration::from_secs(2),
                "abort preempted the blocking body in {elapsed:?} (the body blocks for 3s)"
            );
            handle.close_commands();
        }
    }
    assert!(saw_aborted);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_failed_run_emits_run_failed_and_ends_the_stream_cleanly() {
    let store = temp_store("endpoint-failure");
    // max_turns(1): the tool turn needs a second model call, so the run
    // fails; the protocol surfaces it as a run_failed event.
    let session = Factory::new(vec![tool_turn("c1", "echo"), text_turn("never")])
        .into_builder(store.clone())
        .max_turns(1)
        .dynamic_tool(echo_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "will fail");
    let mut failed = 0;
    while let Some(frame) = handle.next_event().await {
        if matches!(frame.event, SessionEvent::RunFailed { .. }) {
            failed += 1;
        }
        if terminal(&frame.event) {
            handle.close_commands();
        }
    }
    assert_eq!(failed, 1, "the failure arrived as an event");
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_link_outlives_the_handle_and_still_submits() {
    let store = temp_store("endpoint-link");
    let session = Factory::new(vec![text_turn("ok")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    let link = handle.command_link();

    link.send(SessionCommand::Message {
        session: id,
        text: "via link".to_string(),
        origin: MessageOrigin::Human,
    });
    let frames = drain(&mut handle).await;
    assert_eq!(user_texts(&frames), vec!["via link"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[path = "interaction_tests.rs"]
mod interaction_tests;

/// Read frames until one matches `want`; returns it (startup
/// announcements and unrelated streams pass through unread).
async fn until_event(handle: &mut SessionHost, want: impl Fn(&SessionEvent) -> bool) -> EventFrame {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = handle
                .next_event()
                .await
                .expect("the host keeps producing events");
            if want(&frame.event) {
                return frame;
            }
        }
    })
    .await
    .expect("the awaited event arrives before timeout")
}

#[tokio::test]
async fn every_session_becoming_visible_announces_its_own_skills() {
    // The session-level catalog ruling, door arms: `new_session`
    // and `open_session` announce the created/resumed session's
    // skills, stamped with ITS stream — never the boot's, never
    // backend-level.
    let store = temp_store("endpoint-skills-door");
    let session = Factory::new(vec![text_turn("boot")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut catalog = crate::skills::Skills::default();
    assert!(catalog.register(crate::skills::SkillEntry {
        name: "sub-lint".to_string(),
        description: "Sub lint".to_string(),
        base_dir: "C:/other/.tabit/skills/sub-lint".into(),
        skill_file: "C:/other/.tabit/skills/sub-lint/SKILL.md".into(),
        level: crate::skills::SkillLevel::Workspace,
    }));
    let created = std::sync::Arc::new(catalog);
    let create_store = store.clone();
    let wiring = SessionHostWiring {
        node: std::sync::Arc::new(crate::Node::new("test")),
        boot_parent: None,
        boot_parent_call: None,
        store: store.clone(),
    };
    let data = SessionHostData {
        create: std::sync::Arc::new(move || {
            Factory::new(vec![text_turn("new")])
                .into_builder(create_store.clone())
                .skills(created.clone())
                .create("C:/other")
                .map(|session| (session, Vec::new()))
                .map_err(|error| error.to_string())
        }),
        open: std::sync::Arc::new(|_| Err("not driven".to_string())),
        extensions: Default::default(),
        world: crate::tests::plain_world(),
        auth_path: None,
    };
    let mut handle = SessionHost::spawn(session, Vec::new(), wiring, data);
    let boot = boot_id(&handle);
    let link = handle.command_link();
    link.send(SessionCommand::NewSession);
    let frame = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::SkillsAvailable { .. })
    })
    .await;
    let (stream, announced) = match frame {
        tabit_protocol::EventFrame {
            stream,
            event: SessionEvent::SkillsAvailable { skills, .. },
            ..
        } => (stream, skills),
        _ => unreachable!("until_event pinned the kind"),
    };
    assert_eq!(announced.len(), 1);
    assert_eq!(announced[0].name, "sub-lint");
    assert_ne!(
        stream.as_ref().map(|s| s.as_str()),
        Some(boot.as_str()),
        "the created session's catalog is stamped with its own stream"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn new_session_runs_a_second_stream_and_both_route_by_id() {
    let store = temp_store("endpoint-multi");
    let session = Factory::new(vec![text_turn("boot answer")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let create_store = store.clone();
    let wiring = SessionHostWiring {
        node: std::sync::Arc::new(crate::Node::new("test")),
        boot_parent: None,
        boot_parent_call: None,
        store: store.clone(),
    };
    let data = SessionHostData {
        create: std::sync::Arc::new(move || {
            Factory::new(vec![text_turn("new answer")])
                .into_builder(create_store.clone())
                .create("C:/w")
                .map(|session| (session, Vec::new()))
                .map_err(|error| error.to_string())
        }),
        open: std::sync::Arc::new(|_| Err("not driven".to_string())),
        extensions: Default::default(),
        world: crate::tests::plain_world(),
        auth_path: None,
    };
    let mut handle = SessionHost::spawn(session, Vec::new(), wiring, data);
    let boot = boot_id(&handle);
    let link = handle.command_link();

    link.send(SessionCommand::NewSession);
    let created = match until_event(&mut handle, |event| {
        // The boot's own announce is still queued (boot_id reads the
        // handshake info, not the stream) — the new session's is the
        // one that is not the boot's.
        matches!(event, SessionEvent::SessionOpened { id, .. } if id != &boot)
    })
    .await
    .event
    {
        SessionEvent::SessionOpened { id, resumed, .. } => {
            assert!(!resumed, "the new session announces fresh");
            id
        }
        other => panic!("expected session_opened, got {other:?}"),
    };
    assert_ne!(created, boot, "a second session means a second stream");

    // The new session answers on its own stamp; the boot session
    // answers on its own — one channel, attribution by stamp.
    link.send(SessionCommand::Message {
        session: created.clone(),
        text: "to the new one".to_string(),
        origin: MessageOrigin::Human,
    });
    let answered = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::RunFinished { .. })
    })
    .await;
    assert_eq!(
        answered.stream.as_ref().map(StreamId::as_str),
        Some(created.as_str())
    );
    assert!(matches!(
        &answered.event,
        SessionEvent::RunFinished { output, .. } if output == "new answer"
    ));

    link.send(SessionCommand::Message {
        session: boot.clone(),
        text: "to the boot one".to_string(),
        origin: MessageOrigin::Human,
    });
    let answered = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::RunFinished { .. })
    })
    .await;
    assert_eq!(
        answered.stream.as_ref().map(StreamId::as_str),
        Some(boot.as_str())
    );
    assert!(matches!(
        &answered.event,
        SessionEvent::RunFinished { output, .. } if output == "boot answer"
    ));

    // The routing proof is above (each answer on its own stamp); the
    // wind-down just has to end cleanly with both workers joined.
    drain(&mut handle).await;
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn open_session_loads_a_stored_session_and_replays_it() {
    let store = temp_store("endpoint-open");
    // A stored session with one round of history, written by a direct
    // prompt (the boot session will be a different, fresh one).
    let stored_id = {
        let mut session = Factory::new(vec![text_turn("stored answer")])
            .into_builder(store.clone())
            .create("C:/w")
            .expect("session");
        session.prompt("hello").await;
        session.id().to_string()
    };
    let boot_session = Factory::new(vec![text_turn("boot answer")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let open_store = store.clone();
    let wiring = SessionHostWiring {
        node: std::sync::Arc::new(crate::Node::new("test")),
        boot_parent: None,
        boot_parent_call: None,
        store: store.clone(),
    };
    let data = SessionHostData {
        create: std::sync::Arc::new(|| Err("not driven".to_string())),
        open: std::sync::Arc::new(move |id: &str| {
            let path = open_store
                .list()
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|summary| summary.id == id)
                .ok_or_else(|| format!("no stored session with id `{id}`"))?
                .path;
            Factory::new(vec![text_turn("reopened answer")])
                .into_builder(open_store.clone())
                .resume(&path, "C:/w")
                .map(|(session, _)| (session, Vec::new()))
                .map_err(|error| error.to_string())
        }),
        extensions: Default::default(),
        world: crate::tests::plain_world(),
        auth_path: None,
    };
    let mut handle = SessionHost::spawn(boot_session, Vec::new(), wiring, data);
    let boot = boot_id(&handle);

    // Lazy loading: the startup catalog lists the stored session (the
    // fresh boot has not materialized on disk).
    let catalog = match until_event(&mut handle, |event| {
        matches!(event, SessionEvent::SessionsAvailable { .. })
    })
    .await
    .event
    {
        SessionEvent::SessionsAvailable { sessions } => sessions,
        other => panic!("expected sessions_available, got {other:?}"),
    };
    assert!(
        catalog.iter().any(|session| session.id == stored_id),
        "the stored session is in the catalog: {catalog:?}"
    );
    assert!(
        !catalog.iter().any(|session| session.id == boot),
        "the unmaterialized boot session is not"
    );

    // open_session loads it and answers with the session_opened
    // announcement (every session becoming visible is announced the
    // same way), the register announcement, and the pass — stamped
    // with the opened id, carrying the stored history whole (the
    // model_changed the loop sees is the announcement; history
    // itself carries none).
    handle.command_link().send(SessionCommand::OpenSession {
        id: stored_id.clone(),
    });
    let mut pass = Vec::new();
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), handle.next_event())
            .await
            .expect("the pass keeps producing events")
            .expect("the stream stays open through the pass");
        // The boot's backend-level catalogs may still be draining
        // (they are not the pass); the pass frames are stamped.
        if matches!(
            frame.event,
            SessionEvent::ModelsAvailable { .. } | SessionEvent::ProvidersAvailable { .. }
        ) {
            continue;
        }
        // The fresh boot's own creation announcement (v24) may still
        // be draining behind the catalogs — it is not the pass.
        if matches!(frame.event, SessionEvent::ModelSelected { .. })
            && frame.stream.as_ref().map(StreamId::as_str) == Some(boot.as_str())
        {
            continue;
        }
        assert_eq!(
            frame.stream.as_ref().map(StreamId::as_str),
            Some(stored_id.as_str()),
            "the pass is stamped with the opened id"
        );
        match frame.event {
            SessionEvent::ReplayBegin { .. } => {}
            SessionEvent::ReplayEnd => break,
            SessionEvent::Notice { text, .. } => panic!("open failed: {text}"),
            event => pass.push(kind_of(&event)),
        }
    }
    assert_eq!(
        pass,
        vec![
            "session_opened",
            "model_selected",
            "user_message",
            "turn_started",
            "text_delta",
            "completion_call",
            "turn_committed",
        ],
        "the announcement leads; the stored chain replays whole"
    );

    // The opened session is a live worker now: a message runs on it.
    handle.message(&stored_id, "again");
    let answered = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::RunFinished { .. })
    })
    .await;
    assert_eq!(
        answered.stream.as_ref().map(StreamId::as_str),
        Some(stored_id.as_str())
    );
    assert!(matches!(
        &answered.event,
        SessionEvent::RunFinished { output, .. } if output == "reopened answer"
    ));

    // Idempotent: a second open re-replays the (now longer) chain.
    handle.command_link().send(SessionCommand::OpenSession {
        id: stored_id.clone(),
    });
    let mut pass_two = 0;
    loop {
        let frame = until_event(&mut handle, |event| {
            matches!(
                event,
                SessionEvent::ReplayBegin { .. }
                    | SessionEvent::ReplayEnd
                    | SessionEvent::Notice { .. }
            )
        })
        .await;
        match frame.event {
            SessionEvent::ReplayBegin { .. } => pass_two += 1,
            SessionEvent::ReplayEnd => break,
            SessionEvent::Notice { text, .. } => panic!("re-open failed: {text}"),
            _ => {}
        }
    }
    assert_eq!(pass_two, 1, "one more pass, stamped with the opened id");

    drain(&mut handle).await;
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn open_session_emits_its_model_notes_ahead_of_the_replay() {
    // The open source's notes (e.g. the stored model no longer
    // configures cleanly) announce on the opened session's stream right
    // after session_opened, ahead of the replay pass — same order as
    // the boot path.
    let store = temp_store("endpoint-open-notes");
    let stored_id = {
        let mut session = Factory::new(vec![text_turn("stored answer")])
            .into_builder(store.clone())
            .create("C:/w")
            .expect("session");
        session.prompt("hello").await;
        session.id().to_string()
    };
    let boot_session = Factory::new(vec![text_turn("boot answer")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let open_store = store.clone();
    let wiring = SessionHostWiring {
        node: std::sync::Arc::new(crate::Node::new("test")),
        boot_parent: None,
        boot_parent_call: None,
        store: store.clone(),
    };
    let data = SessionHostData {
        create: std::sync::Arc::new(|| Err("not driven".to_string())),
        open: std::sync::Arc::new(move |id: &str| {
            let path = open_store
                .list()
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|summary| summary.id == id)
                .ok_or_else(|| format!("no stored session with id `{id}`"))?
                .path;
            Factory::new(vec![text_turn("reopened answer")])
                .into_builder(open_store.clone())
                .resume(&path, "C:/w")
                .map(|(session, _)| {
                    (
                        session,
                        vec![tabit_protocol::StartupNotice::preference(
                            "the stored model is not configured",
                        )],
                    )
                })
                .map_err(|error| error.to_string())
        }),
        extensions: Default::default(),
        world: crate::tests::plain_world(),
        auth_path: None,
    };
    let mut handle = SessionHost::spawn(boot_session, Vec::new(), wiring, data);
    boot_id(&handle);

    handle.command_link().send(SessionCommand::OpenSession {
        id: stored_id.clone(),
    });
    let note = until_event(
        &mut handle,
        |event| matches!(event, SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::MODEL_PREFERENCE),
    )
    .await;
    assert_eq!(
        note.stream.as_ref().map(StreamId::as_str),
        Some(stored_id.as_str()),
        "the note rides the opened session's stream"
    );
    assert!(
        matches!(&note.event, SessionEvent::Notice { text, .. } if text.contains("not configured")),
        "the note text passes through: {:?}",
        note.event
    );
    // And the pass still follows, whole.
    until_event(&mut handle, |event| {
        matches!(event, SessionEvent::ReplayEnd)
    })
    .await;
    drain(&mut handle).await;
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_unknown_session_target_is_a_backend_level_session_error() {
    let store = temp_store("endpoint-unknown");
    let session = Factory::new(vec![text_turn("ok")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());

    handle.command_link().send(SessionCommand::Message {
        session: "no-such".to_string(),
        text: "lost?".to_string(),
        origin: MessageOrigin::Human,
    });
    let error = until_event(
        &mut handle,
        |event| matches!(event, SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::SESSION_COMMAND),
    )
    .await;
    assert_eq!(
        error.stream, None,
        "routing errors are backend-level — the message names the id"
    );
    match &error.event {
        SessionEvent::Notice { text, .. } => {
            assert!(text.contains("no-such"), "{text}");
        }
        other => panic!("the routing error, got {other:?}"),
    }
    drain(&mut handle).await;
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_replay_request_streams_the_pass_onto_the_event_channel() {
    // A session with history (run once, then resumed): the pass carries
    // it, bracketed and counted, and the stream continues normally
    // afterwards.
    let store = temp_store("endpoint-replay");
    let path = {
        let mut session = Factory::new(vec![text_turn("first answer")])
            .into_builder(store.clone())
            .create("C:/w")
            .expect("session");
        session.prompt("hello").await;
        session.path().expect("file-backed").to_path_buf()
    };
    let session = Factory::new(vec![text_turn("second answer")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")
        .expect("resume")
        .0;
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.replay(&id);
    let mut pass = Vec::new();
    let mut done = false;
    while !done {
        let frame = handle
            .next_event()
            .await
            .expect("the worker answers a replay request");
        match frame.event {
            // The boot's announcement and the startup catalogs precede
            // the pass; session-level announcements are not pass
            // content.
            SessionEvent::SessionOpened { .. }
            | SessionEvent::SessionsAvailable { .. }
            | SessionEvent::ModelsAvailable { .. }
            | SessionEvent::ProvidersAvailable { .. } => {}
            SessionEvent::ReplayBegin { .. } => pass.push("started".to_string()),
            SessionEvent::ReplayEnd => {
                pass.push("done".to_string());
                done = true;
            }
            event => pass.push(kind_of(&event)),
        }
    }
    // The register announcement precedes the bracket (the pass itself
    // carries no model_changed — state is announced live, never
    // reconstructed); then the user message and a bracketed turn with
    // whole text.
    assert_eq!(
        pass,
        vec![
            "model_selected",
            "started",
            "user_message",
            "turn_started",
            "text_delta",
            "completion_call",
            "turn_committed",
            "done",
        ]
    );

    // The stream continues: a message after the pass runs normally.
    handle.message(&id, "again");
    let frames = drain(&mut handle).await;
    assert_eq!(user_texts(&frames), vec!["again"]);
    assert_eq!(finished_outputs(&frames), vec!["second answer"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

fn kind_of(event: &SessionEvent) -> String {
    match event {
        SessionEvent::SessionOpened { .. } => "session_opened".to_string(),
        SessionEvent::ModelSelected { .. } => "model_selected".to_string(),
        SessionEvent::UserMessage { .. } => "user_message".to_string(),
        SessionEvent::TurnStarted { .. } => "turn_started".to_string(),
        SessionEvent::TextDelta { .. } => "text_delta".to_string(),
        SessionEvent::CompletionCall { .. } => "completion_call".to_string(),
        SessionEvent::TurnCommitted { .. } => "turn_committed".to_string(),
        other => format!("other:{other:?}"),
    }
}

#[tokio::test]
async fn a_catalog_failure_is_the_carrier_in_place_of_the_announcement() {
    // The store's directory unreadable (here: occupied by a file) —
    // external error, graceful and clear: a `session`-kind error
    // stamped boot, and no announcement behind it.
    let dir = std::env::temp_dir().join(format!("tabit-endpoint-notadir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::write(&dir, b"not a directory").expect("plant the blocker");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(temp_store("endpoint-catalog-fail"))
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        SessionHostWiring {
            node: std::sync::Arc::new(crate::Node::new("test")),
            boot_parent: None,
            boot_parent_call: None,
            store: SessionStore::new(&dir),
        },
        SessionHostData {
            create: std::sync::Arc::new(|| Err("not driven".to_string())),
            open: std::sync::Arc::new(|_| Err("not driven".to_string())),
            extensions: Default::default(),
            world: crate::tests::plain_world(),
            auth_path: None,
        },
    );

    let catalog_error = until_event(
        &mut handle,
        |event| matches!(event, SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::SESSION_COMMAND),
    )
    .await;
    assert_eq!(
        catalog_error.stream, None,
        "backend-level outcomes carry no faked session stamp"
    );
    // Nothing else was announced (the frames before the error are the
    // empty-notes case: the error is first).
    let frames = drain(&mut handle).await;
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::SessionsAvailable { .. }))
    );
    std::fs::remove_file(&dir).ok();
}

#[tokio::test]
async fn lifecycle_failures_and_notes_ride_the_carrier() {
    let store = temp_store("endpoint-lifecycle-errors");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        SessionHostWiring {
            node: std::sync::Arc::new(crate::Node::new("test")),
            boot_parent: None,
            boot_parent_call: None,
            store: store.clone(),
        },
        // The builder degrades: the failure is boot-stamped, the
        // notes are new-session-stamped.
        SessionHostData {
            create: std::sync::Arc::new(|| {
                Err("any model to run with (providers.toml defines no models)".to_string())
            }),
            open: std::sync::Arc::new(|id: &str| Err(format!("no stored session with id `{id}`"))),
            extensions: Default::default(),
            world: crate::tests::plain_world(),
            auth_path: None,
        },
    );
    let _boot = boot_id(&handle);
    let link = handle.command_link();

    // new_session cannot build: a backend-level error (the command
    // had no target id; no faked stamp).
    link.send(SessionCommand::NewSession);
    let error = until_event(
        &mut handle,
        |event| matches!(event, SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::SESSION_COMMAND),
    )
    .await;
    assert_eq!(error.stream, None, "untargeted failure is backend-level");

    // open_session names a session that does not exist: a
    // backend-level error naming it.
    link.send(SessionCommand::OpenSession {
        id: "no-such-session".to_string(),
    });
    let error = until_event(
        &mut handle,
        |event| matches!(event, SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::SESSION_COMMAND),
    )
    .await;
    assert_eq!(error.stream, None);
    match &error.event {
        SessionEvent::Notice { text, .. } => {
            assert!(text.contains("no-such-session"), "{text}")
        }
        other => panic!("the open failure, got {other:?}"),
    }
    drain(&mut handle).await;
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_created_sessions_selection_notes_follow_its_stream() {
    let store = temp_store("endpoint-create-notes");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let create_store = store.clone();
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        SessionHostWiring {
            node: std::sync::Arc::new(crate::Node::new("test")),
            boot_parent: None,
            boot_parent_call: None,
            store: store.clone(),
        },
        SessionHostData {
            create: std::sync::Arc::new(move || {
                Factory::new(vec![text_turn("new answer")])
                    .into_builder(create_store.clone())
                    .create("C:/w")
                    .map(|session| {
                        (
                            session,
                            vec![tabit_protocol::StartupNotice::preference(
                                "default_model `gone` is not usable",
                            )],
                        )
                    })
                    .map_err(|error| error.to_string())
            }),
            open: std::sync::Arc::new(|_| Err("not driven".to_string())),
            extensions: Default::default(),
            world: crate::tests::plain_world(),
            auth_path: None,
        },
    );
    handle.command_link().send(SessionCommand::NewSession);

    // The new session's announce (v10: one shape — `session_opened`,
    // stamped with the new session's own stream; the old unstamped
    // `session_created` interim is deleted). Its degradation follows
    // on the same stream: a fact about that session, whose id the
    // announce just gave.
    let boot = handle.info().session_id.clone();
    let created = until_event(
        &mut handle,
        |event| matches!(event, SessionEvent::SessionOpened { id, .. } if id != &boot),
    )
    .await;
    let created_id = match created.event {
        SessionEvent::SessionOpened { id, .. } => id,
        other => panic!("expected session_opened, got {other:?}"),
    };
    assert_eq!(
        created.stream.as_ref().map(StreamId::as_str),
        Some(created_id.as_str()),
        "the announce is stamped with the new session's own stream"
    );
    let note = until_event(
        &mut handle,
        |event| matches!(event, SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::MODEL_PREFERENCE),
    )
    .await;
    assert_eq!(
        note.stream.as_ref().map(StreamId::as_str),
        Some(created_id.as_str())
    );
    drain(&mut handle).await;
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn new_session_is_never_blocked_by_a_running_session() {
    // The ruling: session lifecycle writes no session's file, so no
    // pause point is ever needed — creation (and loading) are
    // host-level, independent of every worker. Pinned at the extreme:
    // the boot session's run is provably mid-tool when the new session
    // is created, messaged, and finished.
    let store = temp_store("endpoint-create-midrun");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("never")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let create_store = store.clone();
    let wiring = SessionHostWiring {
        node: std::sync::Arc::new(crate::Node::new("test")),
        boot_parent: None,
        boot_parent_call: None,
        store: store.clone(),
    };
    let data = SessionHostData {
        create: std::sync::Arc::new(move || {
            Factory::new(vec![text_turn("new answer")])
                .into_builder(create_store.clone())
                .create("C:/w")
                .map(|session| (session, Vec::new()))
                .map_err(|error| error.to_string())
        }),
        open: std::sync::Arc::new(|_| Err("not driven".to_string())),
        extensions: Default::default(),
        world: crate::tests::plain_world(),
        auth_path: None,
    };
    let mut handle = SessionHost::spawn(session, Vec::new(), wiring, data);
    let boot = boot_id(&handle);
    let link = handle.command_link();

    // The boot run is in flight (the slow tool is executing)…
    link.send(SessionCommand::Message {
        session: boot.clone(),
        text: "run the slow tool".to_string(),
        origin: MessageOrigin::Human,
    });
    let _tool_call = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::ToolCall { .. })
    })
    .await;

    // …and the new session is created, messaged, and FINISHES while
    // the boot run is still inside the tool (it sleeps 300ms; the new
    // session's turn is an instant scripted text — the arrival order
    // below is the proof of non-blocking).
    link.send(SessionCommand::NewSession);
    let created = match until_event(
        &mut handle,
        |event| matches!(event, SessionEvent::SessionOpened { id, .. } if id != &boot),
    )
    .await
    .event
    {
        SessionEvent::SessionOpened { id, .. } => id,
        other => panic!("expected session_opened, got {other:?}"),
    };
    link.send(SessionCommand::Message {
        session: created.clone(),
        text: "meanwhile".to_string(),
        origin: MessageOrigin::Human,
    });
    let finished = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::RunFinished { .. })
    })
    .await;
    assert_eq!(
        finished.stream.as_ref().map(StreamId::as_str),
        Some(created.as_str()),
        "the new session's terminal arrives before the boot run's"
    );

    // The boot run eventually finishes too — both completed on their
    // own streams.
    let boot_done = until_event(&mut handle, |event| {
        matches!(
            event,
            SessionEvent::RunFinished { .. } | SessionEvent::RunAborted { .. }
        )
    })
    .await;
    assert_eq!(
        boot_done.stream.as_ref().map(StreamId::as_str),
        Some(boot.as_str())
    );
    drain(&mut handle).await;
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_post_abort_message_survives_and_runs() {
    // Flag 6 restored to the ruling: one clear, at the abort site.
    // What was queued at abort time is discarded (visibly); anything
    // arriving after the abort queues normally and starts the next
    // run — the epilogue no longer sweeps the window behind it.
    let store = temp_store("endpoint-post-abort");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("after the abort")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    let link = handle.command_link();

    link.send(SessionCommand::Message {
        session: id.clone(),
        text: "run the slow tool".to_string(),
        origin: MessageOrigin::Human,
    });
    let _tool_call = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::ToolCall { .. })
    })
    .await;
    // Queued behind the run, then aborted — the pair is discarded at
    // the site, immediately (before the run's terminal).
    link.send(SessionCommand::Message {
        session: id.clone(),
        text: "queued behind".to_string(),
        origin: MessageOrigin::Human,
    });
    link.send(SessionCommand::Abort {
        session: id.clone(),
    });
    let discarded = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::MessagesDiscarded { .. })
    })
    .await;
    assert_eq!(
        discarded.stream.as_ref().map(StreamId::as_str),
        Some(id.as_str())
    );
    let aborted = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::RunAborted { .. })
    })
    .await;
    assert_eq!(
        aborted.stream.as_ref().map(StreamId::as_str),
        Some(id.as_str())
    );

    // The post-abort message (sent after the terminal): queues
    // normally, starts the next run, runs to completion.
    link.send(SessionCommand::Message {
        session: id.clone(),
        text: "after the abort".to_string(),
        origin: MessageOrigin::Human,
    });
    let finished = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::RunFinished { .. })
    })
    .await;
    assert_eq!(
        finished.stream.as_ref().map(StreamId::as_str),
        Some(id.as_str())
    );
    assert!(matches!(
        &finished.event,
        SessionEvent::RunFinished { output, .. } if output == "after the abort"
    ));
    drain(&mut handle).await;
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn frontend_death_aborts_every_sessions_run() {
    // The v3 termination contract at multi-session scale: the watcher
    // sweeps every worker. Both sessions' runs are provably mid-tool
    // when the receiver drops; the wind-down (observable as the boot's
    // closing stats — the host awaits every join before the stream
    // ends) must have aborted both, durably (an `Aborted` marker and
    // the synthesized tail in each log).
    let store = temp_store("endpoint-death-multi");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("never")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let create_store = store.clone();
    let wiring = SessionHostWiring {
        node: std::sync::Arc::new(crate::Node::new("test")),
        boot_parent: None,
        boot_parent_call: None,
        store: store.clone(),
    };
    let data = SessionHostData {
        create: std::sync::Arc::new(move || {
            Factory::new(vec![tool_turn("t2", "slow"), text_turn("never")])
                .into_builder(create_store.clone())
                .dynamic_tool(slow_tool())
                .create("C:/w")
                .map(|session| (session, Vec::new()))
                .map_err(|error| error.to_string())
        }),
        open: std::sync::Arc::new(|_| Err("not driven".to_string())),
        extensions: Default::default(),
        world: crate::tests::plain_world(),
        auth_path: None,
    };
    let mut handle = SessionHost::spawn(session, Vec::new(), wiring, data);
    let boot = boot_id(&handle);
    let link = handle.command_link();

    link.send(SessionCommand::Message {
        session: boot.clone(),
        text: "run one".to_string(),
        origin: MessageOrigin::Human,
    });
    link.send(SessionCommand::NewSession);
    let created = match until_event(
        &mut handle,
        |event| matches!(event, SessionEvent::SessionOpened { id, .. } if id != &boot),
    )
    .await
    .event
    {
        SessionEvent::SessionOpened { id, .. } => id,
        other => panic!("expected session_opened, got {other:?}"),
    };
    link.send(SessionCommand::Message {
        session: created.clone(),
        text: "run two".to_string(),
        origin: MessageOrigin::Human,
    });
    // Both runs provably in flight: one tool call per stream.
    let mut tool_streams = Vec::new();
    while tool_streams.len() < 2 {
        let frame = until_event(&mut handle, |event| {
            matches!(event, SessionEvent::ToolCall { .. })
        })
        .await;
        let stamp = frame
            .stream
            .as_ref()
            .map(StreamId::as_str)
            .unwrap_or_default()
            .to_string();
        if !tool_streams.contains(&stamp) {
            tool_streams.push(stamp);
        }
    }
    assert_eq!(
        tool_streams,
        vec![boot.clone(), created.clone()],
        "each session's run is mid-tool"
    );

    // Frontend death: the receiver drops. The wind-down ends the
    // stream only after every worker joins — the boot's closing stats
    // appearing proves the host finished awaiting them all.
    let events = handle.take_events().expect("the event stream");
    drop(events);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if handle.closing_stats().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the host must wind down when the frontend dies");

    // Durable proof both runs aborted at the watcher's hand: each log
    // records the abort marker.
    let boot_path = handle.info().session_path.clone();
    assert!(
        file_has_abort(&boot_path),
        "the boot session recorded the abort"
    );
    // The created session's file materialized (its run started) and
    // aborted the same way.
    let created_path = store
        .list()
        .expect("list")
        .into_iter()
        .find(|summary| summary.id == created)
        .expect("the created session materialized")
        .path;
    assert!(
        file_has_abort(created_path.to_str().unwrap_or_default()),
        "the created session recorded the abort too"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_replay_request_for_a_running_session_answers_after_its_terminal() {
    // "The one wait in the design" (FRONTEND.md §5, open_session): the pass for a
    // session whose own run is in flight waits for that run's
    // terminal — pinned as an ordering contract, not an accident: no
    // bracket interleaves the run's events.
    let store = temp_store("endpoint-replay-midrun");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("done")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "run the slow tool");
    let _tool_call = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::ToolCall { .. })
    })
    .await;

    // The pass is requested mid-run. The run continues to its terminal
    // with nothing bracketed inside it…
    handle.replay(&id);
    let mut saw_bracket_before_terminal = false;
    let finished = loop {
        let frame = handle.next_event().await.expect("the run continues");
        match frame.event {
            SessionEvent::ReplayBegin { .. } | SessionEvent::ReplayEnd => {
                saw_bracket_before_terminal = true;
            }
            SessionEvent::RunFinished { .. } => break frame,
            _ => {}
        }
    };
    assert_eq!(
        finished.stream.as_ref().map(StreamId::as_str),
        Some(id.as_str())
    );
    assert!(
        !saw_bracket_before_terminal,
        "the pass never interleaves the in-flight run"
    );

    // …and answers right after it, stamped with the session's id.
    let started = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::ReplayBegin { .. })
    })
    .await;
    assert_eq!(
        started.stream.as_ref().map(StreamId::as_str),
        Some(id.as_str())
    );
    loop {
        let frame = until_event(&mut handle, |event| {
            matches!(event, SessionEvent::ReplayEnd | SessionEvent::Notice { .. })
        })
        .await;
        match frame.event {
            SessionEvent::ReplayEnd => break,
            SessionEvent::Notice { text, .. } => panic!("replay failed: {text}"),
            _ => {}
        }
    }
    drain(&mut handle).await;
    std::fs::remove_dir_all(store.dir()).ok();
}

// ---------------------------------------------------------------------------
// Checkout (FRONTEND.md §7): pause-point semantics, the
// watermark discard rule, and the full-re-render pass.

/// The entry id of a user message, by text, from frames collected so
/// far (live frames — the id a frontend would learn from the event).
fn entry_id_of(frames: &[EventFrame], text: &str) -> String {
    frames
        .iter()
        .find_map(|frame| match &frame.event {
            SessionEvent::UserMessage {
                text: seen,
                entry_id,
                ..
            } if seen == text => Some(entry_id.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no user_message for {text:?} among {} frames", frames.len()))
}

/// Read frames into `frames` until one matches `stop` (it is included).
async fn collect_until(
    handle: &mut SessionHost,
    frames: &mut Vec<EventFrame>,
    stop: fn(&SessionEvent) -> bool,
) {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), handle.next_event())
            .await
            .expect("timed out waiting for the awaited event")
            .expect("the stream ended before the awaited event");
        let hit = stop(&frame.event);
        frames.push(frame);
        if hit {
            return;
        }
    }
}

/// The user texts of one checkout's pass: from its `checked_out` to
/// the last `replay_done` (no other replay is requested here).
fn bracket_users(frames: &[EventFrame], checked_at: usize) -> Vec<String> {
    let done_at = frames[checked_at..]
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::ReplayEnd))
        .expect("the pass closes");
    user_texts(&frames[checked_at..checked_at + done_at + 1])
}

/// The user texts of the session file's active branch — log truth,
/// folded the way the recorder's load folds it (nodes chain off the
/// running head; `checkout` side records move it).
fn chain_users(handle: &SessionHost, store: &SessionStore) -> Vec<String> {
    file_branch(store, &handle.info().session_path.clone())
        .iter()
        .filter_map(|entry| match &entry.kind {
            crate::EntryKind::UserMessage { message } => {
                Some(crate::session::joined_user_text(message))
            }
            _ => None,
        })
        .collect()
}

/// The active branch's node entries, from the resident tree the parser
/// built (the same branch the load adopts).
fn file_branch(store: &SessionStore, path: &str) -> Vec<crate::entry::SessionEntry> {
    store
        .open_path(std::path::Path::new(path))
        .expect("reload")
        .tree
        .path_to_head()
}

/// Whether the file records an abort marker.
fn file_has_abort(path: &str) -> bool {
    crate::tests::load_records(std::path::Path::new(path))
        .iter()
        .any(|record| {
            matches!(
                record,
                crate::entry::FileRecord::Side(crate::entry::SideRecord {
                    kind: crate::entry::SideKind::Aborted,
                    ..
                })
            )
        })
}

#[tokio::test]
async fn checkout_rewinds_replays_and_branches_the_next_prompt() {
    let store = temp_store("endpoint-checkout-idle");
    let session = Factory::new(vec![
        text_turn("first answer"),
        text_turn("second answer"),
        text_turn("branch answer"),
    ])
    .into_builder(store.clone())
    .create("C:/w")
    .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // Two exchanges, each to its terminal; then an idle checkout at
    // the FIRST user entry.
    let mut frames = Vec::new();
    handle.message(&id, "one");
    collect_until(&mut handle, &mut frames, terminal).await;
    handle.message(&id, "two");
    collect_until(&mut handle, &mut frames, terminal).await;
    let first_entry = entry_id_of(&frames, "one");
    handle.checkout(&id, &first_entry);
    collect_until(&mut handle, &mut frames, |e| {
        matches!(e, SessionEvent::ReplayEnd)
    })
    .await;

    // The success sequence: checked_out (the target, base_id null —
    // full re-render) then a pass bracketing the rewound chain. The
    // second exchange is off the chain now.
    let checked_at = frames
        .iter()
        .position(|frame| {
            matches!(&frame.event, SessionEvent::CheckedOut { entry_id, base_id }
            if entry_id == &first_entry && base_id.is_none())
        })
        .expect("checked_out with the target and a null base_id");
    assert_eq!(bracket_users(&frames, checked_at), vec!["one"]);

    // The next prompt branches from the target: it runs, and the log's
    // chain holds exactly the rewound prefix plus the new branch.
    handle.message(&id, "branch");
    frames.extend(drain(&mut handle).await);
    assert_eq!(
        finished_outputs(&frames),
        vec!["first answer", "second answer", "branch answer"]
    );
    assert_eq!(chain_users(&handle, &store), vec!["one", "branch"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_checkout_during_a_run_aborts_it_then_rewinds_at_the_beat() {
    let store = temp_store("endpoint-checkout-midrun-abort");
    let factory = Factory::new(vec![tool_turn("t1", "slow"), text_turn("branch answer")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "go");
    let mut frames = Vec::new();
    let mut sent = false;
    let mut saw_checked_out = false;
    let mut go_entry = None;
    while let Some(frame) = handle.next_event().await {
        match &frame.event {
            SessionEvent::UserMessage { text, entry_id, .. } if text == "go" => {
                go_entry = Some(entry_id.clone());
            }
            SessionEvent::ToolCall { .. } if !sent => {
                // Provably mid-run (the slow tool is executing): a
                // steer, then the checkout — both under the run.
                sent = true;
                handle.message(&id, "also this");
                handle.checkout(&id, go_entry.clone().expect("go's entry id"));
            }
            SessionEvent::CheckedOut { .. } => saw_checked_out = true,
            _ => {}
        }
        let done = matches!(frame.event, SessionEvent::ReplayEnd);
        frames.push(frame);
        if saw_checked_out && done {
            break;
        }
    }

    // Checkout composes abort (ruled 2026-08: the user rewinding has
    // declared the run's continuation obsolete): the run dies, then
    // the beat serves the parked rewind.
    let terminal_at = frames
        .iter()
        .position(|frame| terminal(&frame.event))
        .expect("the run's terminal");
    assert!(
        matches!(&frames[terminal_at].event, SessionEvent::RunAborted { .. }),
        "the checkout aborted the run — it did not wait for it"
    );
    let checked_at = frames
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::CheckedOut { .. }))
        .expect("the parked checkout executed");
    assert!(
        terminal_at < checked_at,
        "the rewind executes at the beat after the abort"
    );
    // Discard-at-receive: the steer submitted before the checkout was
    // still pending when the checkout arrived, so it died there — the
    // notice is immediate (before even the abort terminal), and it
    // never became history (no user_message for it, ever).
    let discard_at = frames
        .iter()
        .position(|frame| {
            matches!(&frame.event,
            SessionEvent::MessagesDiscarded { messages }
                if messages.iter().any(|m| m.text == "also this"))
        })
        .expect("the steer was discarded at receive");
    assert!(
        discard_at < terminal_at,
        "the discard is immediate — it does not wait for the run"
    );
    assert!(!frames.iter().any(|frame| matches!(&frame.event,
        SessionEvent::UserMessage { text, .. } if text == "also this")));
    assert_eq!(bracket_users(&frames, checked_at), vec!["go"]);

    // The session is fully alive after the pause point: the next
    // prompt branches from the target (the abort killed the run at
    // its tool turn, so the script's remaining turn is the branch's).
    handle.message(&id, "branch");
    frames.extend(drain(&mut handle).await);
    assert_eq!(finished_outputs(&frames), vec!["branch answer"]);
    assert_eq!(chain_users(&handle, &store), vec!["go", "branch"]);
    // Abort reached the state machine as a drop, not a signal: the
    // aborted run issued exactly its one model call — no "results
    // came back, start the next turn" — and the branch run one more.
    assert_eq!(factory.requests().len(), 2, "no model call after the abort");
    std::fs::remove_dir_all(store.dir()).ok();
}

/// The `(provider, model, thinking_level)` of every `model_changed`
/// in the frames, in order.
fn model_changes(frames: &[EventFrame]) -> Vec<(String, String, Option<String>)> {
    frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::ModelSelected {
                provider,
                model,
                thinking_level,
                ..
            } => Some((provider.clone(), model.clone(), thinking_level.clone())),
            _ => None,
        })
        .collect()
}

/// The file's last `model_change` — register truth.
fn last_model(
    handle: &SessionHost,
    store: &SessionStore,
) -> Option<(String, String, Option<String>)> {
    store
        .open_path(std::path::PathBuf::from(&handle.info().session_path).as_path())
        .expect("reload")
        .register
        .map(|selection| {
            (
                selection.provider,
                selection.model,
                selection.thinking_level,
            )
        })
}

#[tokio::test]
async fn model_announcements_carry_the_resolved_facts() {
    // The register announcement resolves the model record (protocol
    // v11): both doors — the replay pass's lead and the `model`
    // command's outcome — carry the config's context window, display
    // name, and cost; an unknown record announces all-None (absent on
    // the wire), never an error.
    let store = temp_store("endpoint-model-facts");
    let config = std::sync::Arc::new(
        tabit_config::TabitConfig::from_toml_str(
            r#"
[providers.p]
base_url = "http://127.0.0.1:9999/v1"
api = "openai-completions"

[[providers.p.models]]
id = "m"
name = "The M model"
context_window = 1_000_000

[providers.p.models.cost]
input = 1.0
output = 4.0
cache_read = 0.1
cache_write = 0.4

[[providers.p.models]]
id = "bare"
"#,
            std::path::Path::new("test.toml"),
        )
        .expect("valid config"),
    );
    let session = Factory::new(Vec::new())
        .into_builder_with_config(store.clone(), config, ModelSelection::new("p", "m"))
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    let mut frames = Vec::new();

    // The replay pass's lead announcement resolves the record.
    handle.replay(&id);
    collect_until(&mut handle, &mut frames, |event| {
        matches!(event, SessionEvent::ModelSelected { .. })
    })
    .await;
    let boot = frames.iter().find_map(|frame| match &frame.event {
        SessionEvent::ModelSelected {
            model,
            context_window,
            name,
            cost,
            ..
        } if model == "m" => Some((*context_window, name.clone(), *cost)),
        _ => None,
    });
    assert_eq!(
        boot,
        Some((
            Some(1_000_000),
            Some("The M model".to_string()),
            Some(tabit_protocol::Cost {
                input: 1.0,
                output: 4.0,
                cache_read: 0.1,
                cache_write: 0.4
            }),
        )),
        "the pass's lead carries the resolved record"
    );

    // The receive-time announcement: a record with no facts states
    // none — absent, not zero.
    handle.model(&id, ModelSelection::new("p", "bare"));
    collect_until(&mut handle, &mut frames, |event| {
        matches!(
            event,
            SessionEvent::ModelSelected { model, .. } if model == "bare"
        )
    })
    .await;
    let bare = frames.iter().rev().find_map(|frame| match &frame.event {
        SessionEvent::ModelSelected {
            model,
            context_window,
            name,
            cost,
            ..
        } if model == "bare" => Some((*context_window, name.clone(), *cost)),
        _ => None,
    });
    assert_eq!(
        bare,
        Some((None, None, None)),
        "an unknown record announces all-None facts"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_model_switch_lands_at_receive_and_announces() {
    let store = temp_store("endpoint-model-idle");
    let factory = Factory::new(vec![text_turn("a"), text_turn("b")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // One exchange, then an idle switch: it lands at receive — entry,
    // live cell, announcement, all at once.
    let mut frames = Vec::new();
    handle.message(&id, "one");
    collect_until(&mut handle, &mut frames, terminal).await;
    handle.model(&id, ModelSelection::new("q", "m2"));
    collect_until(&mut handle, &mut frames, |event| {
        matches!(event, SessionEvent::ModelSelected { .. })
    })
    .await;

    // The announcement carries the new selection, and the register is
    // durable the moment the event is seen (the write precedes it).
    // The leading (p, m) is the boot's own creation announcement
    // (v24's uniform ruling).
    assert_eq!(
        model_changes(&frames),
        vec![
            ("p".to_string(), "m".to_string(), None),
            ("q".to_string(), "m2".to_string(), None)
        ],
        "the boot announced, then the switch announced itself"
    );
    assert_eq!(
        last_model(&handle, &store),
        Some(("q".to_string(), "m2".to_string(), None)),
        "the register write is durable"
    );

    // The next run derives the new agent (the cache ledger) and the
    // latest handed-out model — the switch's derivation — serves it.
    // (The Factory restarts its script per derivation, so the run's
    // output is the script's first turn again; `requests` reads the
    // latest model, which is the proof.)
    handle.message(&id, "two");
    collect_until(&mut handle, &mut frames, terminal).await;
    frames.extend(drain(&mut handle).await);
    assert_eq!(
        factory.built_for(),
        vec![
            ("p".to_string(), "m".to_string()),
            ("q".to_string(), "m2".to_string())
        ],
        "assembly, then one derivation at the next run open"
    );
    assert_eq!(
        factory.requests().len(),
        1,
        "the switch's derivation served the next run"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_bad_model_ref_errors_at_receive_and_parks_nothing() {
    let store = temp_store("endpoint-model-bad-ref");
    let factory = Factory::new(vec![text_turn("a"), text_turn("b")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    let mut frames = Vec::new();
    handle.message(&id, "one");
    collect_until(&mut handle, &mut frames, terminal).await;
    handle.model(&id, ModelSelection::new("nope", "m9"));
    collect_until(&mut handle, &mut frames, |event| {
        matches!(event, SessionEvent::Notice { .. })
    })
    .await;

    // Nothing landed: no announcement beyond the boot's own (v24:
    // creation announces the standing selection), the register
    // untouched, and the session still runs on it (no factory
    // derivation for the rejected ref).
    assert_eq!(
        model_changes(&frames),
        vec![("p".to_string(), "m".to_string(), None)],
        "only the boot announcement; the bad ref announced nothing"
    );
    assert_eq!(
        last_model(&handle, &store),
        Some(("p".to_string(), "m".to_string(), None))
    );
    handle.message(&id, "two");
    collect_until(&mut handle, &mut frames, terminal).await;
    assert_eq!(
        factory.built_for(),
        vec![("p".to_string(), "m".to_string())],
        "the rejected switch never parked a derivation"
    );

    // The error itself: model-kind, naming the bad ref.
    match frames.iter().find_map(|frame| match &frame.event {
        SessionEvent::Notice {
            id, level, text, ..
        } => Some((id, level, text)),
        _ => None,
    }) {
        Some((id, level, text)) => {
            assert_eq!(*id, tabit_protocol::NoticeId::MODEL_COMMAND);
            assert_eq!(*level, tabit_protocol::NoticeLevel::Warn);
            assert!(text.contains("nope"), "{text}");
        }
        other => panic!("expected a model-command notice, got {other:?}"),
    }
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_mid_run_model_switch_lands_at_receive_under_the_run() {
    let store = temp_store("endpoint-model-midrun");
    let factory = Factory::new(vec![tool_turn("t1", "slow"), text_turn("after")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // Provably mid-run (the slow tool is executing): the switch lands
    // at receive — the announcement precedes the run's terminal — and
    // the run itself is untouched (it finishes on the model it bound
    // at open; the next run derives the new one).
    handle.message(&id, "go");
    let mut frames = Vec::new();
    let mut sent = false;
    while let Some(frame) = handle.next_event().await {
        if matches!(frame.event, SessionEvent::ToolCall { .. }) && !sent {
            sent = true;
            handle.model(&id, ModelSelection::new("q", "m2"));
        }
        let done = terminal(&frame.event);
        frames.push(frame);
        if done {
            break;
        }
    }
    frames.extend(drain(&mut handle).await);

    let terminal_at = frames
        .iter()
        .position(|frame| terminal(&frame.event))
        .expect("the run's terminal");
    assert!(
        matches!(&frames[terminal_at].event, SessionEvent::RunFinished { .. }),
        "the switch never killed the stream"
    );
    let switch_at = frames
        .iter()
        .position(|frame| matches!(&frame.event, SessionEvent::ModelSelected { provider, .. } if provider == "q"))
        .expect("the switch landed");
    assert!(
        switch_at < terminal_at,
        "the switch lands at receive, under the run"
    );
    assert_eq!(
        last_model(&handle, &store),
        Some(("q".to_string(), "m2".to_string(), None)),
        "durable at receive — before the run even finished"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_mid_run_switch_bills_every_sink_the_bound_models_one_number() {
    // The one-number law inside the divergence window: the `model`
    // command lands mid-run (the slow tool is executing), so the
    // register — and the file's model_change record — move to q/m2
    // BEFORE the run's turns commit. The run bound p/m at open, and
    // the spend point computes from that bound selection, once per
    // call: the emitted completion_call events, the live ledger, and
    // the durable entries all carry the SAME dollars for the BOUND
    // model. (Replay sums those recorded dollars but attributes the
    // windowed turns to the NEW model — the log records no producing
    // selection; that residual is parked in ROADMAP's usage-billing
    // section.)
    let store = temp_store("endpoint-model-midrun-billing");
    let factory = Factory::new(vec![tool_turn("t1", "slow"), text_turn("after")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "go");
    let mut frames = Vec::new();
    let mut sent = false;
    while let Some(frame) = handle.next_event().await {
        if matches!(frame.event, SessionEvent::ToolCall { .. }) && !sent {
            sent = true;
            handle.model(&id, ModelSelection::new("q", "m2"));
        }
        let done = terminal(&frame.event);
        frames.push(frame);
        if done {
            break;
        }
    }
    frames.extend(drain(&mut handle).await);

    // p/m's card is $2/M in, $4/M out: the tool turn (120+5) is
    // $0.00026, the final turn (100+10) is $0.00024. q/m2's card
    // prices both differently — any window leak shows.
    const TURN_ONE: f64 = 0.00026;
    const TURN_TWO: f64 = 0.00024;
    let event_costs: Vec<Option<f64>> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::CompletionCall { cost, .. } => Some(*cost),
            _ => None,
        })
        .collect();
    assert_eq!(event_costs.len(), 2, "one completion_call per turn");
    for (event_cost, expected) in event_costs.iter().zip([TURN_ONE, TURN_TWO]) {
        assert!(
            (event_cost.expect("billed") - expected).abs() < 1e-12,
            "the completion_call event bills the bound model's card"
        );
    }

    // The live ledger: one row, the BOUND model, the same dollars.
    let stats = handle.closing_stats().expect("the host wound down");
    assert_eq!(stats.per_model.len(), 1, "only the bound model served");
    assert_eq!(stats.per_model[0].key(), "p/m");
    assert!(
        (stats.per_model[0].cost.expect("billed") - (TURN_ONE + TURN_TWO)).abs() < 1e-12,
        "the ledger's add is the same computed value"
    );
    assert!((stats.total_cost - (TURN_ONE + TURN_TWO)).abs() < 1e-12);

    // The durable entries: the same dollars, verbatim — the log
    // records what the spend point computed; it never computes.
    let parsed = store
        .open_path(std::path::PathBuf::from(&handle.info().session_path).as_path())
        .expect("reload");
    let entry_costs: Vec<Option<f64>> = parsed
        .tree
        .path_to_head()
        .iter()
        .filter_map(|entry| match &entry.kind {
            crate::EntryKind::AssistantMessage { cost, .. } => Some(*cost),
            _ => None,
        })
        .collect();
    assert_eq!(
        entry_costs, event_costs,
        "the entries carry exactly the event's dollars — one computed value \
         (identical bits through the file's shortest-roundtrip JSON)"
    );
    // Replay sums the recorded dollars — never recomputes — so the
    // totals agree even inside the attribution window.
    assert!(
        (parsed.stats.total_cost().expect("the file bills") - (TURN_ONE + TURN_TWO)).abs() < 1e-12
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_model_switch_survives_an_abort() {
    let store = temp_store("endpoint-model-abort");
    let factory = Factory::new(vec![tool_turn("t1", "slow"), text_turn("after")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // Mid-run switch, then abort: the switch is a state write, not run
    // intent — it landed at receive (before the abort was even routed),
    // so the abort has nothing to say about it and nothing to lose.
    handle.message(&id, "go");
    let mut frames = Vec::new();
    let mut sent = false;
    while let Some(frame) = handle.next_event().await {
        if matches!(frame.event, SessionEvent::ToolCall { .. }) && !sent {
            sent = true;
            handle.model(&id, ModelSelection::new("q", "m2"));
            handle.abort(&id);
        }
        let done = terminal(&frame.event);
        frames.push(frame);
        if done {
            break;
        }
    }
    frames.extend(drain(&mut handle).await);

    let terminal_at = frames
        .iter()
        .position(|frame| terminal(&frame.event))
        .expect("the run's terminal");
    assert!(matches!(
        &frames[terminal_at].event,
        SessionEvent::RunAborted { .. }
    ));
    let switch_at = frames
        .iter()
        .position(|frame| matches!(&frame.event, SessionEvent::ModelSelected { provider, .. } if provider == "q"))
        .expect("the switch announced");
    assert!(
        switch_at < terminal_at,
        "the switch landed at receive — ahead of the abort it outlived"
    );
    assert_eq!(
        last_model(&handle, &store),
        Some(("q".to_string(), "m2".to_string(), None)),
        "the register write is durable regardless of the abort"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn rapid_model_switches_each_land_and_the_last_wins() {
    let store = temp_store("endpoint-model-collapse");
    let session = Factory::new(vec![text_turn("a")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // Two switches back-to-back: both land (each command is its own
    // write and its own announcement — the log records that both
    // happened), and the register, last-write-wins, keeps the newer.
    let mut frames = Vec::new();
    handle.message(&id, "one");
    collect_until(&mut handle, &mut frames, terminal).await;
    handle.model(&id, ModelSelection::new("q", "m2"));
    handle.model(
        &id,
        ModelSelection {
            provider: "p".to_string(),
            model: "m".to_string(),
            thinking_level: Some("high".to_string()),
        },
    );
    // Wait for the last switch's announcement specifically (the
    // boot's creation announcement already drained with the run's
    // frames — counting model_selecteds here would wait forever).
    collect_until(&mut handle, &mut frames, |event| {
        matches!(
            event,
            SessionEvent::ModelSelected {
                thinking_level: Some(_),
                ..
            }
        )
    })
    .await;
    frames.extend(drain(&mut handle).await);

    assert_eq!(
        model_changes(&frames),
        vec![
            ("p".to_string(), "m".to_string(), None),
            ("q".to_string(), "m2".to_string(), None),
            ("p".to_string(), "m".to_string(), Some("high".to_string()))
        ],
        "the boot announced, then each switch announced, in wire order"
    );
    assert_eq!(
        last_model(&handle, &store),
        Some(("p".to_string(), "m".to_string(), Some("high".to_string()))),
        "the register keeps the last write"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_model_switch_precedes_a_parked_checkout() {
    let store = temp_store("endpoint-model-beat-order");
    let factory = Factory::new(vec![tool_turn("t1", "slow"), text_turn("branch")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // Switch then checkout, both mid-run: the switch lands at receive
    // (state, unconditionally); the checkout aborts its way to the
    // pause point, and its replay pass announces the live cell — the
    // fresh register, with no beat-ordering needed to arrange it.
    handle.message(&id, "go");
    let mut frames = Vec::new();
    let mut sent = false;
    let mut go_entry = None;
    while let Some(frame) = handle.next_event().await {
        match &frame.event {
            SessionEvent::UserMessage { text, entry_id, .. } if text == "go" => {
                go_entry = Some(entry_id.clone());
            }
            SessionEvent::ToolCall { .. } if !sent => {
                sent = true;
                handle.model(&id, ModelSelection::new("q", "m2"));
                handle.checkout(&id, go_entry.clone().expect("go's entry id"));
            }
            _ => {}
        }
        let done = matches!(frame.event, SessionEvent::ReplayEnd);
        frames.push(frame);
        if done {
            break;
        }
    }

    let switch_at = frames
        .iter()
        .position(|frame| matches!(&frame.event, SessionEvent::ModelSelected { provider, .. } if provider == "q"))
        .expect("the switch landed at receive");
    let checked_at = frames
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::CheckedOut { .. }))
        .expect("the checkout executed");
    assert!(
        switch_at < checked_at,
        "the state write landed ahead of the conversation mutation"
    );
    // The pass that follows the checkout announces the fresh register
    // (its leading `model_changed` — idempotent repetition by design).
    assert!(matches!(
        &frames[checked_at + 1].event,
        SessionEvent::ModelSelected { provider, .. } if provider == "q"
    ));
    assert_eq!(
        last_model(&handle, &store),
        Some(("q".to_string(), "m2".to_string(), None))
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn checkout_discards_what_was_submitted_before_it_and_keeps_the_rest() {
    let store = temp_store("endpoint-checkout-watermark");
    let session = Factory::new(vec![text_turn("first"), text_turn("second")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // One exchange to its terminal, so the worker is provably back in
    // its wait when the burst routes: the handler acts at receive, in
    // wire order — the before-message is cleared by the checkout's
    // handler, the after-message lands after it and survives for the
    // new branch.
    let mut frames = Vec::new();
    handle.message(&id, "go");
    collect_until(&mut handle, &mut frames, terminal).await;
    let entry = entry_id_of(&frames, "go");

    handle.message(&id, "queued before");
    handle.checkout(&id, &entry);
    handle.message(&id, "after");
    frames.extend(drain(&mut handle).await);

    // Wire order held: the before-message died by the checkout's
    // clear (never history — the ledger closes with the discard), the
    // after-message survived to run on the rewound chain.
    let discards: Vec<Vec<String>> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::MessagesDiscarded { messages } => {
                Some(messages.iter().map(|m| m.text.clone()).collect())
            }
            _ => None,
        })
        .collect();
    assert_eq!(discards, vec![vec!["queued before"]]);
    assert!(!frames.iter().any(|frame| matches!(
        &frame.event,
        SessionEvent::UserMessage { text, .. } if text == "queued before"
    )));
    let checked_at = frames
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::CheckedOut { .. }))
        .expect("checked_out");
    assert_eq!(bracket_users(&frames, checked_at), vec!["go"]);
    let done_at = checked_at
        + frames[checked_at..]
            .iter()
            .position(|frame| matches!(frame.event, SessionEvent::ReplayEnd))
            .expect("the pass closes");
    let after_at = frames
        .iter()
        .position(|frame| {
            matches!(
                &frame.event,
                SessionEvent::UserMessage { text, .. } if text == "after"
            )
        })
        .expect("the survivor ran");
    assert!(
        after_at > done_at,
        "the survivor's user_message follows the pass"
    );
    assert_eq!(finished_outputs(&frames), vec!["first", "second"]);
    assert_eq!(chain_users(&handle, &store), vec!["go", "after"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn parked_checkouts_collapse_to_the_last_and_spaced_ones_execute() {
    let store = temp_store("endpoint-checkout-collapse");
    let session = Factory::new(vec![text_turn("a1"), text_turn("b1")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    let mut frames = Vec::new();
    handle.message(&id, "one");
    collect_until(&mut handle, &mut frames, terminal).await;
    handle.message(&id, "two");
    collect_until(&mut handle, &mut frames, terminal).await;
    let first = entry_id_of(&frames, "one");
    let second = entry_id_of(&frames, "two");

    // Two checkouts routed before the worker wakes: one intent,
    // re-aimed — only the last executes (one checked_out, one pass;
    // the superseded target never applies, no event for it).
    handle.checkout(&id, &first);
    handle.checkout(&id, &second);
    collect_until(&mut handle, &mut frames, |e| {
        matches!(e, SessionEvent::ReplayEnd)
    })
    .await;
    let checked: Vec<String> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::CheckedOut { entry_id, .. } => Some(entry_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        checked,
        vec![second.clone()],
        "only the last parked checkout executes"
    );
    let survivor_at = frames
        .iter()
        .rposition(|frame| matches!(frame.event, SessionEvent::CheckedOut { .. }))
        .expect("the survivor");
    assert_eq!(bracket_users(&frames, survivor_at), vec!["one", "two"]);
    // The pass's progress denominator is its own length (the register
    // announcement — idempotent, the rewind never moved it — sits
    // between checked_out and the bracket; the slice starts past the
    // opener so only pass events count).
    let SessionEvent::ReplayBegin { total } = &frames[survivor_at + 2].event else {
        panic!("the register announcement, then the re-render pass opens");
    };
    let pass_len = frames[survivor_at + 3..]
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::ReplayEnd))
        .expect("the pass closes");
    assert_eq!(*total, pass_len as u64);

    // Spaced across an idle beat (the survivor fully applied first):
    // the branch switch back executes on its own — supersession
    // applies only to what parks at the same instant.
    handle.checkout(&id, &first);
    collect_until(&mut handle, &mut frames, |e| {
        matches!(e, SessionEvent::ReplayEnd)
    })
    .await;
    let checked: Vec<String> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::CheckedOut { entry_id, .. } => Some(entry_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        checked,
        vec![second.clone(), first.clone()],
        "a spaced checkout executes separately"
    );
    let spaced_at = frames
        .iter()
        .rposition(|frame| matches!(frame.event, SessionEvent::CheckedOut { .. }))
        .expect("the spaced checkout");
    assert_eq!(bracket_users(&frames, spaced_at), vec!["one"]);
    assert_eq!(chain_users(&handle, &store), vec!["one"]);

    // And back the other way: "two" is off-chain now (dropped by the
    // spaced checkout) and still a valid target — its id lives in the
    // resident set. The branch switch.
    handle.checkout(&id, &second);
    collect_until(&mut handle, &mut frames, |e| {
        matches!(e, SessionEvent::ReplayEnd)
    })
    .await;
    let checked: Vec<String> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::CheckedOut { entry_id, .. } => Some(entry_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        checked,
        vec![second.clone(), first, second],
        "the off-chain switch executes"
    );
    let switch_at = frames
        .iter()
        .rposition(|frame| matches!(frame.event, SessionEvent::CheckedOut { .. }))
        .expect("the switch");
    assert_eq!(bracket_users(&frames, switch_at), vec!["one", "two"]);
    assert_eq!(chain_users(&handle, &store), vec!["one", "two"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

/// Close is not a barrier: a checkout routed ahead of the polite close
/// is honored — the wind-down serves what the handler parked (the
/// shutdown arm of the beat) before the worker exits.
#[tokio::test]
async fn a_checkout_parked_at_the_close_executes_before_wind_down() {
    let store = temp_store("endpoint-checkout-close");
    let session = Factory::new(vec![text_turn("a"), text_turn("b")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    let mut frames = Vec::new();
    handle.message(&id, "one");
    collect_until(&mut handle, &mut frames, terminal).await;
    handle.message(&id, "two");
    collect_until(&mut handle, &mut frames, terminal).await;
    let first = entry_id_of(&frames, "one");

    // Routed, then the close lands immediately after: the survivor
    // must still execute — at a woken beat or the shutdown arm, the
    // wind-down serves both.
    handle.checkout(&id, &first);
    let frames = drain(&mut handle).await;

    let checked: Vec<&str> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::CheckedOut { entry_id, .. } => Some(entry_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        checked,
        vec![first.as_str()],
        "the checkout routed ahead of the close executed"
    );
    assert_eq!(
        chain_users(&handle, &store),
        vec!["one"],
        "the rewind applied durably"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_unknown_entry_checkout_is_an_error_and_a_no_op() {
    let store = temp_store("endpoint-checkout-unknown");
    let session = Factory::new(vec![text_turn("a"), text_turn("b")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    let mut frames = Vec::new();
    handle.message(&id, "one");
    collect_until(&mut handle, &mut frames, terminal).await;
    handle.checkout(&id, "no-such-entry");
    collect_until(&mut handle, &mut frames, |e| {
        matches!(e, SessionEvent::Notice { .. })
    })
    .await;
    handle.message(&id, "two");
    frames.extend(drain(&mut handle).await);

    // The command failed loudly on the channel, kind checkout, and
    // changed nothing: no checked_out, no discard, the conversation
    // continues untouched.
    assert!(frames.iter().any(|frame| matches!(&frame.event,
        SessionEvent::Notice { id, text, .. }
            if id == tabit_protocol::NoticeId::CHECKOUT && text.contains("no-such-entry"))));
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::CheckedOut { .. }))
    );
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::MessagesDiscarded { .. }))
    );
    assert_eq!(user_texts(&frames), vec!["one", "two"]);
    assert_eq!(finished_outputs(&frames), vec!["a", "b"]);
    assert_eq!(chain_users(&handle, &store), vec!["one", "two"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_unknown_checkout_during_a_run_errors_immediately() {
    let store = temp_store("endpoint-checkout-verify");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("done")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // Verification is loop-independent: routed while the slow tool is
    // provably mid-execution, the bad target errors at route time —
    // before the run's terminal. It never parks behind the run.
    handle.message(&id, "go");
    let mut frames = Vec::new();
    let mut sent = false;
    while let Some(frame) = handle.next_event().await {
        if !sent && matches!(frame.event, SessionEvent::ToolCall { .. }) {
            sent = true;
            handle.checkout(&id, "no-such-entry");
        }
        let done = terminal(&frame.event);
        frames.push(frame);
        if done {
            break;
        }
    }
    let error_at = frames
        .iter()
        .position(|frame| {
            matches!(&frame.event,
            SessionEvent::Notice { id, text, .. }
                if id == tabit_protocol::NoticeId::CHECKOUT && text.contains("no-such-entry"))
        })
        .expect("the verification error");
    let terminal_at = frames
        .iter()
        .position(|frame| terminal(&frame.event))
        .expect("the run's terminal");
    assert!(
        error_at < terminal_at,
        "verification never waits for the run"
    );
    assert!(
        matches!(&frames[terminal_at].event, SessionEvent::RunFinished { .. }),
        "the run was untouched by the bad checkout"
    );
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::CheckedOut { .. }))
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_abort_discards_a_pending_checkout() {
    let store = temp_store("endpoint-checkout-abort-drop");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("never")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // Checkout first, abort right behind it — drop-all-pending-intent:
    // the parked rewind dies with the abort (no checked_out will
    // follow; the abort is the marker), and the session is simply
    // idle after the run unwinds.
    handle.message(&id, "go");
    let mut frames = Vec::new();
    let mut sent = false;
    let mut go_entry = None;
    while let Some(frame) = handle.next_event().await {
        match &frame.event {
            SessionEvent::UserMessage { text, entry_id, .. } if text == "go" => {
                go_entry = Some(entry_id.clone());
            }
            SessionEvent::ToolCall { .. } if !sent => {
                sent = true;
                handle.checkout(&id, go_entry.clone().expect("go's entry id"));
                handle.abort(&id);
            }
            _ => {}
        }
        let done = terminal(&frame.event);
        frames.push(frame);
        if done {
            break;
        }
    }
    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::RunAborted { .. })),
        "the abort ended the run"
    );
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::CheckedOut { .. })),
        "the pending checkout died with the abort — no outcome event"
    );
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::ReplayBegin { .. })),
        "no pass followed — nothing rewound"
    );
    assert_eq!(chain_users(&handle, &store), vec!["go"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_pass_answers_ahead_of_a_queued_message_at_the_beat() {
    let store = temp_store("endpoint-replay-vs-message");
    let session = Factory::new(vec![text_turn("first"), text_turn("second")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // One exchange to its terminal, so the worker is back in its wait;
    // then a message and a replay request, in that wire order. The
    // beat's ruled order: the pass serves first (a read of the chain
    // as it stands) and excludes the not-yet-drained message; the
    // message then batches and renders live after the bracket.
    let mut frames = Vec::new();
    handle.message(&id, "one");
    collect_until(&mut handle, &mut frames, terminal).await;
    handle.message(&id, "next");
    handle.replay(&id);
    collect_until(&mut handle, &mut frames, |e| {
        matches!(e, SessionEvent::ReplayEnd)
    })
    .await;
    frames.extend(drain(&mut handle).await);

    let pass_at = frames
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::ReplayBegin { .. }))
        .expect("the pass");
    let done_at = frames
        .iter()
        .rposition(|frame| matches!(frame.event, SessionEvent::ReplayEnd))
        .expect("the pass closes");
    let next_at = frames
        .iter()
        .position(|frame| {
            matches!(&frame.event,
            SessionEvent::UserMessage { text, .. } if text == "next")
        })
        .expect("the message ran");
    assert!(
        next_at > done_at,
        "the pass answers ahead of the queued message"
    );
    // The pass reflects the chain as of the beat: "one" is in, the
    // still-queued "next" is not (it renders live after the bracket).
    let pass_users = user_texts(&frames[pass_at..=done_at]);
    assert_eq!(pass_users, vec!["one"]);
    assert_eq!(finished_outputs(&frames), vec!["first", "second"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_id_announced_mid_run_is_validatable_the_moment_it_is_knowable() {
    let store = temp_store("endpoint-checkout-live-id");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("done")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // Publication precedes announcement: the steer's user_message id
    // was committed before the event carrying it was emitted, so a
    // checkout targeting it validates at receive — provably mid-run —
    // and parks for the pause point. (Beat-time collection would miss
    // this id until the run ended; commit-time publication cannot.)
    handle.message(&id, "go");
    let mut frames = Vec::new();
    let mut sent = false;
    let mut saw_checked_out = false;
    let mut steer_entry = None;
    while let Some(frame) = handle.next_event().await {
        match &frame.event {
            SessionEvent::ToolCall { .. } if !sent => {
                sent = true;
                handle.message(&id, "a correction");
            }
            SessionEvent::UserMessage { text, entry_id, .. } if text == "a correction" => {
                // Mid-run (the answer turn has not started): the id is
                // already committed, so the checkout must validate.
                steer_entry = Some(entry_id.clone());
                handle.checkout(&id, entry_id.clone());
            }
            SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::CHECKOUT => {
                panic!("a committed, announced id validated at receive");
            }
            SessionEvent::CheckedOut { .. } => saw_checked_out = true,
            _ => {}
        }
        let done = matches!(frame.event, SessionEvent::ReplayEnd);
        frames.push(frame);
        if saw_checked_out && done {
            break;
        }
    }
    let checked_at = frames
        .iter()
        .position(|frame| {
            matches!(&frame.event,
            SessionEvent::CheckedOut { entry_id, .. } if Some(entry_id) == steer_entry.as_ref())
        })
        .expect("the checkout rewound to the steer's entry");
    // The chain now ends AT the steer: both user messages in the
    // bracket, the answer turn that followed is gone.
    assert_eq!(
        bracket_users(&frames, checked_at),
        vec!["go", "a correction"]
    );
    assert_eq!(chain_users(&handle, &store), vec!["go", "a correction"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_checkout_targeting_a_queued_steer_misses_and_is_a_no_op() {
    let store = temp_store("endpoint-checkout-queued-id");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("done")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // A queued steer is announced (message_queued, born-early id) but
    // not committed — it cannot be in the snapshot. The checkout
    // targeting it misses at receive: an immediate error, and NOTHING
    // else — the failed checkout discards nothing, so the steer stays
    // queued and drains into the run exactly as if no checkout was
    // sent.
    handle.message(&id, "go");
    let mut frames = Vec::new();
    let mut submitted = false;
    while let Some(frame) = handle.next_event().await {
        match &frame.event {
            SessionEvent::ToolCall { .. } if !submitted => {
                submitted = true;
                handle.message(&id, "queued steer");
            }
            SessionEvent::MessageQueued {
                id: queued_id,
                text,
            } if text == "queued steer" => {
                handle.checkout(&id, queued_id.clone());
            }
            _ => {}
        }
        let done = terminal(&frame.event);
        frames.push(frame);
        if done {
            break;
        }
    }
    // The miss errored at receive — ahead of the run's terminal.
    let error_at = frames
        .iter()
        .position(|frame| {
            matches!(&frame.event,
            SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::CHECKOUT)
        })
        .expect("the validation miss");
    let terminal_at = frames
        .iter()
        .position(|frame| terminal(&frame.event))
        .expect("the run's terminal");
    assert!(
        error_at < terminal_at,
        "the miss errors immediately — the steer is not committed truth"
    );
    // Total no-op: the steer was never discarded (it drained into the
    // run as its user_message), nothing rewound, no pass.
    assert!(frames.iter().any(|frame| matches!(&frame.event,
        SessionEvent::UserMessage { text, .. } if text == "queued steer")));
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::MessagesDiscarded { .. }))
    );
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::CheckedOut { .. }))
    );
    assert_eq!(chain_users(&handle, &store), vec!["go", "queued steer"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_continue_starts_a_run_over_the_existing_conversation() {
    // Retry/continue with no new message: the run answers the
    // conversation as it stands (the loop's first drain carries only
    // steers that rode along).
    let store = temp_store("endpoint-continue");
    let session = Factory::new(vec![text_turn("one"), text_turn("again")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "go");
    let mut frames = Vec::new();
    collect_until(
        &mut handle,
        &mut frames,
        |event| matches!(event, SessionEvent::RunFinished { output, .. } if output == "one"),
    )
    .await;

    // Continue: a second run with no new user message — no
    // `user_message` fires (nothing entered), and the model answers
    // again over the same conversation.
    handle.continue_run(&id);
    let before = frames.len();
    collect_until(
        &mut handle,
        &mut frames,
        |event| matches!(event, SessionEvent::RunFinished { output, .. } if output == "again"),
    )
    .await;
    assert!(
        !frames[before..]
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::UserMessage { .. })),
        "a continue enters no message"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_continue_on_an_empty_conversation_is_a_noop() {
    // Nothing to continue: the pump breaks before any run. The message
    // sent right behind the continue orders the proof — a phantom
    // continue run would emit its turn events ahead of the message's
    // user_message.
    let store = temp_store("endpoint-continue-empty");
    let session = Factory::new(vec![text_turn("answer")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.continue_run(&id);
    handle.message(&id, "go");
    let mut frames = Vec::new();
    collect_until(&mut handle, &mut frames, terminal).await;
    let user_at = frames
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::UserMessage { .. }))
        .expect("the message was acknowledged");
    let turn_at = frames
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::TurnStarted { .. }))
        .expect("the message's turn ran");
    assert!(
        user_at < turn_at,
        "the first turn belongs to the message — no phantom continue run"
    );
    drain(&mut handle).await;
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_replay_parked_at_close_is_served_before_wind_down() {
    // Idle session, replay requested and close right behind it: the
    // parked pass is served at the shutdown beat, ahead of the
    // wind-down — close is not a barrier that discards parked work.
    let store = temp_store("endpoint-replay-close");
    let session = Factory::new(vec![text_turn("one")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "go");
    let mut frames = Vec::new();
    collect_until(&mut handle, &mut frames, terminal).await;
    // Let the worker settle back into its idle wait, then park the
    // replay with the close right behind it (no yield between them, so
    // the parked pass can only be served at the shutdown beat).
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    handle.replay(&id);
    let rest = drain(&mut handle).await;
    assert!(
        rest.iter()
            .any(|frame| matches!(frame.event, SessionEvent::ReplayBegin { .. })),
        "the parked replay was served ahead of the wind-down"
    );
    assert!(
        rest.iter()
            .any(|frame| matches!(frame.event, SessionEvent::ReplayEnd)),
        "and completed before the stream ended"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn abort_then_checkout_composes_at_the_pause_point() {
    let store = temp_store("endpoint-checkout-abort");
    let session = Factory::new(vec![tool_turn("t1", "slow"), text_turn("x")])
        .into_builder(store.clone())
        .dynamic_tool(slow_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    // The composition a frontend sends when it wants stop-then-rewind:
    // abort first, checkout right behind it. Race-free by design —
    // abort acts at once, the checkout executes at the pause point
    // however the abort wound down.
    handle.message(&id, "go");
    let mut frames = Vec::new();
    let mut sent = false;
    let mut go_entry = None;
    while let Some(frame) = handle.next_event().await {
        match &frame.event {
            SessionEvent::UserMessage { text, entry_id, .. } if text == "go" => {
                go_entry = Some(entry_id.clone());
            }
            SessionEvent::ToolCall { .. } if !sent => {
                sent = true;
                handle.abort(&id);
                handle.checkout(&id, go_entry.clone().expect("go's entry id"));
            }
            _ => {}
        }
        let done = matches!(frame.event, SessionEvent::ReplayEnd);
        frames.push(frame);
        if done
            && frames
                .iter()
                .any(|f| matches!(f.event, SessionEvent::CheckedOut { .. }))
        {
            break;
        }
    }
    let aborted_at = frames
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::RunAborted { .. }))
        .expect("the abort terminal");
    let checked_at = frames
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::CheckedOut { .. }))
        .expect("the checkout executed after the abort");
    assert!(aborted_at < checked_at);
    assert_eq!(bracket_users(&frames, checked_at), vec!["go"]);
    assert_eq!(chain_users(&handle, &store), vec!["go"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_blocked_store_blocks_starts_and_recovers() {
    // The degraded-buffer guard (flag 8's second amendment) under the
    // no-orphan gate: the session's store directory is a regular
    // file, so every write fails. A FRESH session's probe skips
    // (nothing owed to the disk — the gate's trade: one free turn
    // against a dead disk), so the first message's turn RUNS in
    // memory and its commit fails — the degrade is announced at the
    // commit, not the guard. The second message's start finds a
    // stuck real commit: the guard retries, still refuses, and the
    // start blocks. Repair and the next start's retry drains
    // everything, the recovery is announced, and the run happens.
    let base = temp_store("guard-blocked");
    let blocked = base.dir().join("blocker");
    std::fs::create_dir_all(base.dir()).expect("base dir");
    std::fs::write(&blocked, b"not a directory").expect("blocker");
    let store = SessionStore::new(&blocked);
    let factory = Factory::new(vec![text_turn("a"), text_turn("b")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session (the file is deferred)");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&base), plain_data());
    let id = boot_id(&handle);

    // The free turn: the fresh session's probe skips under the gate,
    // the turn runs in memory, and its commit's failed write
    // announces the degrade.
    handle.message(&id, "runs in memory");
    let mut frames = Vec::new();
    collect_until(&mut handle, &mut frames, |event| {
        matches!(event, SessionEvent::RunFinished { .. })
    })
    .await;
    // The degrade notice rides after the terminal in the stream
    // (conclude emits the terminal, then the notice) — collect it.
    collect_until(&mut handle, &mut frames, |event| {
        matches!(event, SessionEvent::Notice { .. })
    })
    .await;
    assert!(
        frames.iter().any(|frame| matches!(
            &frame.event,
            SessionEvent::RunFinished { output, .. } if output == "a"
        )),
        "the gate's trade: the first turn runs against the dead disk: {frames:?}"
    );
    assert!(
        frames.iter().any(|frame| matches!(
            &frame.event,
            SessionEvent::Notice { id, level, .. }
                if id == tabit_protocol::NoticeId::PERSIST_DEGRADED && *level == tabit_protocol::NoticeLevel::Error
        )),
        "the commit's failed write announced the degrade"
    );

    // The second start finds the stuck commit: the guard retries the
    // buffered log, still refuses, and the start blocks before any
    // turn.
    handle.message(&id, "blocked");
    collect_until(&mut handle, &mut frames, |event| {
        matches!(event, SessionEvent::RunFailed { .. })
    })
    .await;
    assert!(
        frames
            .iter()
            .any(|frame| matches!(&frame.event, SessionEvent::RunFailed { .. })),
        "the start blocked on the stuck buffer: {frames:?}"
    );

    // Repair: the next start's retry drains everything, the recovery
    // is announced, and the run happens with the whole queue durable.
    std::fs::remove_file(&blocked).expect("unblock");
    std::fs::create_dir(&blocked).expect("dir");
    handle.message(&id, "now it works");
    collect_until(&mut handle, &mut frames, terminal).await;
    frames.extend(drain(&mut handle).await);
    assert!(
        frames.iter().any(|frame| matches!(
            &frame.event,
            SessionEvent::NoticeCleared { id }
                if id == tabit_protocol::NoticeId::PERSIST_DEGRADED
        )),
        "the drain's success was announced"
    );
    assert!(
        frames.iter().any(|frame| matches!(
            &frame.event,
            SessionEvent::RunFinished { output, .. } if output == "b"
        )),
        "the repaired run proceeded (the free turn took the first script;          the blocked start consumed none)"
    );
    let _ = std::fs::remove_dir_all(base.dir());
}

/// A config whose model declares a context window, so the idle door's
/// conditions fire once the dialogue is large enough.
fn windowed_config(window: u64) -> Arc<tabit_config::TabitConfig> {
    Arc::new(
        tabit_config::TabitConfig::from_toml_str(
            &format!(
                r#"
[providers.p]
base_url = "http://127.0.0.1:9999/v1"
api = "openai-completions"

[[providers.p.models]]
id = "m"
context_window = {window}
"#
            ),
            std::path::Path::new("test.toml"),
        )
        .expect("valid config"),
    )
}

/// A config whose model declares no context window — only the wall
/// (an overflow error's report) can teach one.
fn windowless_config() -> Arc<tabit_config::TabitConfig> {
    Arc::new(
        tabit_config::TabitConfig::from_toml_str(
            r#"
[providers.p]
base_url = "http://127.0.0.1:9999/v1"
api = "openai-completions"

[[providers.p.models]]
id = "m"
"#,
            std::path::Path::new("test.toml"),
        )
        .expect("valid config"),
    )
}

/// A scripted turn whose request the wall rejects — the typed overflow
/// error carrying the numbers that teach the window.
fn overflow_turn(maximum: u64) -> Vec<tabit_engine::test_utils::MockStreamEvent> {
    vec![tabit_engine::test_utils::MockStreamEvent::Error(
        tabit_engine::test_utils::MockError::http(
            400,
            format!(
                "prompt is too long: {} tokens > {maximum} tokens maximum",
                maximum + 100
            ),
        ),
    )]
}

#[tokio::test]
async fn the_idle_door_compacts_after_a_large_run_and_the_file_holds_the_entry() {
    let store = temp_store("compaction-idle");
    // Two rounds of dialogue (each answer ~80k chars ≈ 20k tokens).
    // The trigger measures from the entries' reported usage: the last
    // turn reports input ~20k (the request it carried) + output ~20k
    // (the reply that stayed) ≈ 40k total — over the 70k window's
    // urgent bound (70k − 32.7k = 37.3k) — and the cut at the first
    // round's end keeps a ~20k-token tail past the floor.
    let big = "x".repeat(80_000);
    let session = Factory::new(vec![
        text_turn_reported(&big, 10, 20_000),
        text_turn_reported(&big, 20_060, 20_000),
        text_turn("## Goal\n- the summarized work"),
    ])
    .into_builder_with_config(
        store.clone(),
        windowed_config(70_000),
        ModelSelection::new("p", "m"),
    )
    .create("C:/w")
    .expect("session");
    let path = session.path().expect("file-backed").to_path_buf();
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.message(&id, "go");
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle.message(&id, "more");
    let frames = drain(&mut handle).await;

    // Both runs finished, then the beat's idle door ran the box: the
    // compaction bracket followed the last terminal.
    assert_eq!(finished_outputs(&frames).len(), 2);
    let terminal_at = frames
        .iter()
        .rposition(|frame| terminal(&frame.event))
        .expect("a terminal");
    let bracket_at = frames
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::CompactionBegin))
        .expect("the idle door fired");
    assert!(bracket_at > terminal_at, "compaction follows the runs");
    assert!(frames.iter().any(|frame| matches!(
        &frame.event,
        SessionEvent::CompactionDelta { text, .. } if text.contains("summarized work")
    )));
    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::CompactionEnd { .. }))
    );

    // v14: the finished bracket carries the pass's facts — the
    // summarization request's report and the regime's new base (the
    // entry's own tokens_after).
    let parsed = crate::parser::parse_file(&path).expect("the file reloads");
    let entry_after = parsed
        .tree
        .path_to_head()
        .iter()
        .find_map(|entry| match &entry.kind {
            crate::EntryKind::Compaction {
                usage,
                tokens_after,
                ..
            } => Some((*usage, *tokens_after)),
            _ => None,
        })
        .expect("the compaction entry");
    assert!(frames.iter().any(|frame| matches!(
        &frame.event,
        SessionEvent::CompactionStep { usage, .. }
            if usage.total_tokens == entry_after.0.total_tokens
    )) && frames.iter().any(|frame| matches!(
        &frame.event,
        SessionEvent::CompactionEnd { tokens_after } if *tokens_after == entry_after.1 && *tokens_after > 0
    )));

    // Live and reload bill the same spend: the wire's per-turn and
    // compaction usages sum to the file's ledger (before v14 the
    // reload billed the summary and the live ledger did not).
    let wire_total: u64 = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::CompletionCall { usage, .. } => Some(usage.total_tokens),
            SessionEvent::CompactionStep { usage, .. } => Some(usage.total_tokens),
            _ => None,
        })
        .sum();
    assert_eq!(
        parsed.stats.total_usage().total_tokens,
        wire_total,
        "live and reload agree on the spend"
    );
    assert!(
        parsed
            .tree
            .path_to_head()
            .iter()
            .any(|entry| matches!(entry.kind, crate::EntryKind::Compaction { .. }))
    );
    let messages = crate::ContextManager::from_tree(
        parsed.tree,
        Arc::new(std::sync::Mutex::new(tabit_log::NullBuffer)),
    )
    .messages();
    assert!(matches!(
        messages.first(),
        Some(tabit_engine::completion::Message::User { content })
            if matches!(
                content.first(),
                tabit_providers::message::UserContent::Text(text)
                    if text.text.contains("summarized work")
            )
    ));
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn the_compact_command_forces_the_box_on_an_idle_session() {
    let store = temp_store("compaction-manual");
    let big = "x".repeat(80_000);
    // A window so large the idle door never fires on its own. The
    // turns report context-sized measurements — turn 2's delta (the
    // tail the cut retains) clears the kept-tail floor.
    let session = Factory::new(vec![
        text_turn_reported(&big, 20_000, 10_000),
        text_turn_reported(&big, 50_000, 10_000),
        text_turn_reported("## Goal\n- the forced summary", 100, 20),
    ])
    .into_builder_with_config(
        store.clone(),
        windowed_config(100_000_000),
        ModelSelection::new("p", "m"),
    )
    .create("C:/w")
    .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.message(&id, "go");
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle.message(&id, "more");
    // Let the run finish before the manual door parks (compaction
    // parks when busy and runs at the beat).
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle.command_link().send(SessionCommand::Compact {
        session: id.clone(),
        directives: None,
    });
    let frames = drain(&mut handle).await;

    // The forced pass ran after the run's terminal (the idle door
    // stayed quiet — the window is enormous).
    let bracket_at = frames
        .iter()
        .position(|frame| matches!(frame.event, SessionEvent::CompactionBegin))
        .expect("the manual door ran the box");
    let terminal_at = frames
        .iter()
        .position(|frame| terminal(&frame.event))
        .expect("a terminal");
    assert!(bracket_at > terminal_at);
    assert!(frames.iter().any(|frame| matches!(
        &frame.event,
        SessionEvent::CompactionDelta { text, .. } if text.contains("forced summary")
    )));
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn the_compact_command_answers_nothing_to_compact() {
    // The manual door is a command — total (FRONTEND.md §5): the
    // benign decline answers too. A history shorter than the
    // retained-tail budget gets a `compaction_failed` saying so, and
    // no bracket ever begins.
    let store = temp_store("compaction-manual-benign");
    let session = Factory::new(vec![text_turn_reported("hi", 100, 20)])
        .into_builder_with_config(
            store.clone(),
            windowed_config(100_000_000),
            ModelSelection::new("p", "m"),
        )
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.message(&id, "go");
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle.command_link().send(SessionCommand::Compact {
        session: id.clone(),
        directives: None,
    });
    let frames = drain(&mut handle).await;

    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::CompactionBegin)),
        "no bracket begins for the benign decline"
    );
    assert!(
        frames.iter().any(|frame| matches!(
            &frame.event,
            SessionEvent::CompactionFailed { message } if message.contains("nothing to compact")
        )),
        "the benign decline answers"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn the_compact_command_answers_on_a_selection_less_session() {
    // Totality's second arm: compacting needs a model; a
    // selection-less session's refusal answers instead of vanishing.
    let store = temp_store("compaction-manual-selectionless");
    let session = selectionless_session(store.clone(), "");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.command_link().send(SessionCommand::Compact {
        session: id.clone(),
        directives: None,
    });
    let frames = drain(&mut handle).await;

    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::CompactionBegin)),
        "no bracket begins without a model"
    );
    assert!(
        frames.iter().any(|frame| matches!(
            &frame.event,
            SessionEvent::CompactionFailed { message } if message.contains("no model selected")
        )),
        "the refusal answers: {:?}",
        frames.iter().map(|f| &f.event).collect::<Vec<_>>()
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_overflow_failure_is_intercepted_compacted_and_the_run_retried() {
    let store = temp_store("compaction-overflow-repair");
    // Two big rounds build a compactable history; the third run's
    // request hits the wall, whose report teaches the only window in
    // play (the config declares none). The intercept compacts and
    // parks the continue intent; the retry's own pre-request door
    // stays quiet (the compaction taints the tail's old measurement —
    // it counted the prefix the summary replaced — so the context
    // measures by estimate, small again), and the retry answers over
    // the compacted context. Script order: run1, run2, the rejected
    // request, the intercept's summary, the retry's answer.
    let big = "x".repeat(80_000);
    let session = Factory::new(vec![
        text_turn_reported(&big, 20_060, 20_000),
        text_turn_reported(&big, 40_060, 20_000),
        overflow_turn(80_000),
        text_turn("## Goal\n- the summarized work"),
        text_turn("answered after repair"),
    ])
    .into_builder_with_config(
        store.clone(),
        windowless_config(),
        ModelSelection::new("p", "m"),
    )
    .create("C:/w")
    .expect("session");
    let path = session.path().expect("file-backed").to_path_buf();
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.message(&id, "go");
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle.message(&id, "more");
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle.message(&id, "again");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let frames = drain(&mut handle).await;

    // The failing run is visible (its request was rejected), the two
    // earlier runs and the retry finished — and one compaction
    // bracket explains the space between the failure and the retry.
    assert_eq!(finished_outputs(&frames).len(), 3);
    assert!(
        frames
            .iter()
            .any(|frame| matches!(&frame.event, SessionEvent::RunFailed { .. }))
    );
    let failed_at = frames
        .iter()
        .position(|frame| matches!(&frame.event, SessionEvent::RunFailed { .. }))
        .expect("the overflow run failed visibly");
    let retry_at = frames
        .iter()
        .rposition(|frame| matches!(&frame.event, SessionEvent::RunFinished { .. }))
        .expect("the retry finished");
    let brackets: Vec<usize> = frames
        .iter()
        .enumerate()
        .filter(|(_, frame)| matches!(frame.event, SessionEvent::CompactionBegin))
        .map(|(at, _)| at)
        .collect();
    assert_eq!(brackets.len(), 1, "the intercept compacted once");
    // The bracket precedes the failure it explains (the intercept
    // runs in the failed run's epilogue, before its terminal event),
    // and the retry follows both.
    assert!(
        brackets[0] < failed_at,
        "the bracket precedes the failure event"
    );
    assert!(failed_at < retry_at, "the retry follows the bracket");
    assert!(finished_outputs(&frames).contains(&"answered after repair".to_string()));

    // The file holds the insertion; the walked context begins with
    // the summary.
    let parsed = crate::parser::parse_file(&path).expect("the file reloads");
    assert!(
        parsed
            .tree
            .path_to_head()
            .iter()
            .any(|entry| matches!(entry.kind, crate::EntryKind::Compaction { .. }))
    );
    let messages = crate::ContextManager::from_tree(
        parsed.tree,
        Arc::new(std::sync::Mutex::new(tabit_log::NullBuffer)),
    )
    .messages();
    assert!(matches!(
        messages.first(),
        Some(tabit_engine::completion::Message::User { content })
            if matches!(
                content.first(),
                tabit_providers::message::UserContent::Text(text)
                    if text.text.contains("summarized work")
            )
    ));
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_unrepairable_overflow_leaves_the_failure_standing() {
    let store = temp_store("compaction-overflow-stuck");
    // A single user message is no feasible cut: the forced door — on
    // a supported (taught) window — skips (nothing to compact), no
    // bracket opens, no retry runs — the failure stands as the run's
    // terminal.
    let session = Factory::new(vec![overflow_turn(80_000), text_turn("never reached")])
        .into_builder_with_config(
            store.clone(),
            windowless_config(),
            ModelSelection::new("p", "m"),
        )
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.message(&id, "go");
    let frames = drain(&mut handle).await;

    assert_eq!(finished_outputs(&frames).len(), 0);
    assert!(frames.iter().any(|frame| matches!(
        &frame.event,
        SessionEvent::RunFailed { message, .. } if message.contains("prompt is too long")
    )));
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::CompactionBegin)),
        "nothing to compact — no bracket"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

/// The frontend stream's structure-first law: the stream is live
/// from the mount (any frame any layer emits after it crosses —
/// nothing is dropped for arriving "too early"), and ordering is
/// arrival order — there is no "next frame after the ack" contract
/// (the withdrawn guarantee); a chatty participant's frame simply
/// lands where it happened.
#[tokio::test]
async fn the_stream_is_live_from_the_mount_in_arrival_order() {
    let store = temp_store("endpoint-structure-first");
    let session = Factory::new(vec![text_turn("never")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let wiring = plain_wiring(&store);
    let node = wiring.node.clone();

    // A lane speaks after the mount but before the host exists —
    // the co-frontend shape (peers may speak from their handshake
    // onward): the frame crosses, and it lands where it happened.
    let lane = crate::Channel::local("early-ext", |_| {}, |_| {});
    let frontend = crate::mount_frontend(&node);
    node.emit(
        &lane,
        crate::EventFrame {
            stream: None,
            origin: None,
            ttl: None,
            event: crate::SessionEvent::notice_transient(
                tabit_protocol::NoticeId::SESSION_COMMAND,
                tabit_protocol::NoticeLevel::Warn,
                "the early extension speaks".to_string(),
            ),
        },
    );

    let mut handle =
        SessionHost::spawn_with_frontend(session, Vec::new(), wiring, plain_data(), frontend);
    let frames = drain(&mut handle).await;
    let tags: Vec<&str> = frames.iter().map(|f| f.event.tag()).collect();
    assert_eq!(
        tags,
        // (the model/provider catalogs are the v21/v22 unconditional
        // boot emissions)
        vec![
            "notice",
            "session_opened",
            "sessions_available",
            "models_available",
            "providers_available",
            // The fresh boot's creation announcement (v24).
            "model_selected"
        ],
        "live from the mount, in arrival order — no buffer, no drop"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

/// The prepared-supervisor law (owner ruling 2026-09): any node may
/// send anything a frontend can from its handshake onward — a
/// co-frontend's `new_session` arriving while the boot's data is
/// still gathering parks (the builders ARE that data), and serves in
/// arrival order behind the boot's announcements.
#[tokio::test]
async fn an_early_new_session_parks_until_the_boot_attaches() {
    let store = temp_store("endpoint-early-new-session");
    let session = Factory::new(vec![text_turn("never")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let wiring = plain_wiring(&store);
    let node = wiring.node.clone();

    // The structure mounts; the chatty participant speaks through an
    // extension-shaped lane BEFORE the boot session or the builders
    // exist — exactly the window a co-frontend's post-ack
    // new_session lands in.
    let structure = SessionHost::mount(wiring, crate::mount_frontend(&node));
    let lane = crate::Channel::local("co-frontend", |_| {}, |_| {});
    node.intake(
        &lane,
        tabit_wire::node::Inbound::Command(SessionCommand::NewSession),
    );

    // The boot's data arrives (a builder that CAN build), the boot
    // attaches — and the parked command serves behind the
    // announcements.
    let create_store = store.clone();
    let data = SessionHostData {
        create: std::sync::Arc::new(move || {
            Factory::new(vec![text_turn("new answer")])
                .into_builder(create_store.clone())
                .create("C:/w")
                .map(|session| (session, Vec::new()))
                .map_err(|error| error.to_string())
        }),
        ..plain_data()
    };
    let mut handle = structure.attach(session, Vec::new(), data);
    let boot = boot_id(&handle);
    let frames = drain(&mut handle).await;
    let opened: Vec<String> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::SessionOpened { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        opened.len(),
        2,
        "the boot's announcement and the parked session's: {opened:?}"
    );
    assert_eq!(opened[0], boot, "the boot's announcement leads");
    assert_ne!(opened[1], boot, "the parked session follows behind it");
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_opened_session_announces_its_own_skills() {
    // The session-level catalog ruling's open arm: a resumed-via-
    // command session with a mounted catalog announces
    // SkillsAvailable stamped with ITS stream — the third door the
    // new-session twin pins, exercised here through `open_session`.
    let store = temp_store("endpoint-skills-open");
    let session = Factory::new(vec![text_turn("boot")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut catalog = crate::skills::Skills::default();
    assert!(catalog.register(crate::skills::SkillEntry {
        name: "resumed-lint".to_string(),
        description: "Resumed lint".to_string(),
        base_dir: "C:/resumed/.tabit/skills/resumed-lint".into(),
        skill_file: "C:/resumed/.tabit/skills/resumed-lint/SKILL.md".into(),
        level: crate::skills::SkillLevel::Workspace,
    }));
    let resumed = std::sync::Arc::new(catalog);
    let open_store = store.clone();
    let data = SessionHostData {
        create: std::sync::Arc::new(|| Err("not driven".to_string())),
        open: std::sync::Arc::new(move |_id| {
            Factory::new(vec![text_turn("re")])
                .into_builder(open_store.clone())
                .skills(resumed.clone())
                .create("C:/resumed")
                .map(|session| (session, Vec::new()))
                .map_err(|error| error.to_string())
        }),
        extensions: Default::default(),
        world: crate::tests::plain_world(),
        auth_path: None,
    };
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), data);
    let boot = boot_id(&handle);
    handle.command_link().send(SessionCommand::OpenSession {
        id: "any-stored-id".to_string(),
    });
    let frame = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::SkillsAvailable { .. })
    })
    .await;
    let (stream, skills) = match frame {
        tabit_protocol::EventFrame {
            stream,
            event: SessionEvent::SkillsAvailable { skills, .. },
            ..
        } => (stream, skills),
        _ => unreachable!("until_event pinned the kind"),
    };
    assert_ne!(
        stream.as_ref().map(|id| id.as_str()),
        Some(boot.as_str()),
        "the announcement is the opened session's own stream"
    );
    assert!(
        stream.is_some(),
        "the announcement is stamped, never backend-level"
    );
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].name, "resumed-lint");
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn parked_compacts_collapse_to_one_invocation() {
    // The compact slot is a slot, not a queue: two commands parked
    // while the beat is provably busy (the second run's blocking
    // tool) are one intent — one invocation, one bracket pair (the
    // checkout twin's law, at the compact door). The history mirrors
    // the manual-door test's (two 20k/50k turns) so the box has a
    // feasible cut.
    let store = temp_store("endpoint-compact-collapse");
    let big = "x".repeat(80_000);
    let session = Factory::new(vec![
        tool_turn("t1", "blocking"),
        text_turn_reported(&big, 20_000, 10_000),
        tool_turn("t1", "blocking"),
        text_turn_reported(&big, 50_000, 10_000),
        text_turn_reported(
            "## Goal
- the collapsed summary",
            100,
            20,
        ),
    ])
    .into_builder_with_config(
        store.clone(),
        windowed_config(100_000_000),
        ModelSelection::new("p", "m"),
    )
    .dynamic_tool(blocking_tool())
    .create("C:/w")
    .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.message(&id, "go");
    let mut frames = Vec::new();
    collect_until(&mut handle, &mut frames, terminal).await;
    handle.message(&id, "more");
    // Park both compacts while the SECOND run's body is mid-block —
    // the beat cannot serve them until this run's terminal.
    until_event(&mut handle, |event| {
        matches!(event, SessionEvent::ToolCall { .. })
    })
    .await;
    let link = handle.command_link();
    link.send(SessionCommand::Compact {
        session: id.clone(),
        directives: None,
    });
    link.send(SessionCommand::Compact {
        session: id.clone(),
        directives: None,
    });
    collect_until(&mut handle, &mut frames, |event| {
        matches!(event, SessionEvent::CompactionEnd { .. })
    })
    .await;
    let begins = frames
        .iter()
        .filter(|frame| matches!(frame.event, SessionEvent::CompactionBegin))
        .count();
    assert_eq!(begins, 1, "two parked compacts are one invocation");
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_abort_drops_a_parked_compact() {
    // Drop-all-pending-intent at the compact door: a parked compact
    // cleared by an abort never runs — the beat would have served it
    // ahead of any later batch, so a surviving slot would bracket
    // before the next run's terminal.
    let store = temp_store("endpoint-compact-abort");
    let big = "x".repeat(80_000);
    let session = Factory::new(vec![
        text_turn_reported(&big, 20_000, 10_000),
        text_turn_reported(&big, 50_000, 10_000),
        text_turn_reported(
            "## Goal
- the dropped summary",
            100,
            20,
        ),
        text_turn("still runs"),
    ])
    .into_builder_with_config(
        store.clone(),
        windowed_config(100_000_000),
        ModelSelection::new("p", "m"),
    )
    .create("C:/w")
    .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.message(&id, "go");
    let mut frames = Vec::new();
    collect_until(&mut handle, &mut frames, terminal).await;

    let link = handle.command_link();
    link.send(SessionCommand::Compact {
        session: id.clone(),
        directives: None,
    });
    link.send(SessionCommand::Abort {
        session: id.clone(),
    });
    handle.message(&id, "after");
    collect_until(&mut handle, &mut frames, terminal).await;
    let begins = frames
        .iter()
        .filter(|frame| matches!(frame.event, SessionEvent::CompactionBegin))
        .count();
    assert_eq!(begins, 0, "the aborted compact never ran");
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn replay_requests_collapse_to_one_pass() {
    // The replay flag is a flag, not a counter: two requests before
    // the beat serve one pass (one bracket pair).
    let store = temp_store("endpoint-replay-collapse");
    let path = {
        let mut session = Factory::new(vec![text_turn("first answer")])
            .into_builder(store.clone())
            .create("C:/w")
            .expect("session");
        session.prompt("hello").await;
        session.path().expect("file-backed").to_path_buf()
    };
    let session = Factory::new(vec![text_turn("second answer")])
        .into_builder(store.clone())
        .resume(&path, "C:/w")
        .expect("resume")
        .0;
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);
    handle.replay(&id);
    handle.replay(&id);
    let mut frames = Vec::new();
    collect_until(&mut handle, &mut frames, |event| {
        matches!(event, SessionEvent::ReplayEnd)
    })
    .await;
    let begins = frames
        .iter()
        .filter(|frame| matches!(frame.event, SessionEvent::ReplayBegin { .. }))
        .count();
    assert_eq!(begins, 1, "two replay requests are one pass");
    std::fs::remove_dir_all(store.dir()).ok();
}

/// Receive-time skill invocation (FRONTEND.md's tag), through the real
/// door: a message carrying `<skill name="..."/>` expands at submit —
/// the queued user_message event carries the appended body, the tag
/// stays as the anchor, and the model's request carries both. An
/// unresolvable tag passes through untouched (the ruling: "write to
/// /tmp" never becomes a fetch).
#[tokio::test]
async fn a_tagged_message_expands_at_the_door() {
    let store = temp_store("endpoint-skill-tag");
    let cwd = std::env::temp_dir().join(format!("tabit-skill-door-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(cwd.join(".tabit/skills/commit")).expect("skill dir");
    std::fs::write(
        cwd.join(".tabit/skills/commit/SKILL.md"),
        "---\nname: commit\ndescription: Make a commit.\n---\nCOMMIT-BODY-MARKER\n",
    )
    .expect("SKILL.md");

    let skills = std::sync::Arc::new(crate::skills::discover_with_home(None, &cwd));
    let factory = Factory::new(vec![text_turn("done")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .skills(skills)
        .create(&cwd.display().to_string())
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(
        &id,
        "run the checks <skill name=\"commit\"/> before pushing",
    );
    let frames = drain(&mut handle).await;
    assert_eq!(
        finished_outputs(&frames),
        vec!["done".to_string()],
        "the run completed"
    );
    let texts = user_texts(&frames);
    assert_eq!(
        texts,
        vec!["run the checks <skill name=\"commit\"/> before pushing".to_string()],
        "text is the authored message, the tag the anchor"
    );
    let expanded = user_expanded(&frames);
    assert!(
        expanded[0].starts_with("run the checks <skill name=\"commit\"/> before pushing"),
        "the expanded fold opens with the authored message: {}",
        expanded[0]
    );
    assert!(
        expanded[0].contains("COMMIT-BODY-MARKER") && expanded[0].ends_with("</skill>"),
        "the skill body appended after the message: {}",
        expanded[0]
    );
    assert!(
        !expanded[0].contains("description: Make a commit"),
        "frontmatter stripped"
    );

    // The model's request carried the expansion (the door, not the
    // engine, did it — the request body is the folded conversation).
    let requests = factory.requests();
    let request = requests.last().expect("one model call");
    let serialized = serde_json::to_string(&request.chat_history).expect("serialize");
    assert!(
        serialized.contains("COMMIT-BODY-MARKER"),
        "the skill body rode the model's request"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

/// A small PNG planted under a temp dir, returning its path string as
/// the tag carries it.
fn plant_png(dir: &std::path::Path, name: &str) -> (String, Vec<u8>) {
    let img = image::RgbImage::from_pixel(8, 6, image::Rgb([200, 30, 30]));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("encode png");
    let bytes = bytes.into_inner();
    let path = dir.join(name);
    std::fs::write(&path, &bytes).expect("plant the image");
    (path.display().to_string(), bytes)
}

/// Receive-time attachment expansion (FRONTEND.md's tag), through the
/// real door: a message carrying `<attachment path="..."/>` expands at
/// submit — the wire stays text (the `user_message` event carries the
/// message text, tag as anchor, plus the basename label; image bytes
/// never cross), while the log's `user_message` entry and the model's
/// request carry the multi-part message.
#[tokio::test]
async fn an_attachment_expands_at_the_door_and_the_wire_stays_text() {
    let store = temp_store("endpoint-attachment");
    let cwd = std::env::temp_dir().join(format!("tabit-attach-door-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(&cwd).expect("cwd");
    let (image_path, png) = plant_png(&cwd, "shot.png");

    let factory = Factory::new(vec![text_turn("done")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .create(&cwd.display().to_string())
        .expect("session");
    let log_path = session.path().expect("file-backed").to_path_buf();
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    let text = format!("what is in <attachment path=\"{image_path}\"/>?");
    handle.message(&id, &text);
    let frames = drain(&mut handle).await;
    assert_eq!(finished_outputs(&frames), vec!["done".to_string()]);

    // The wire is text-only and split (v25): `text` is the authored
    // message (the tag the anchor), `expanded` adds the basename
    // label — never the bytes.
    let texts = user_texts(&frames);
    assert_eq!(texts, vec![text.clone()], "text is the authored message");
    let expanded = user_expanded(&frames);
    assert_eq!(
        expanded[0],
        format!("{text}\n\nshot.png"),
        "expanded joins the message and the label"
    );
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    assert!(
        !expanded[0].contains(&b64),
        "image bytes never cross the wire"
    );

    // The model's request carried the image part (the door, not the
    // engine, expanded — the request is the folded conversation).
    let requests = factory.requests();
    let request = requests.last().expect("one model call");
    let serialized = serde_json::to_string(&request.chat_history).expect("serialize");
    assert!(
        serialized.contains(&b64),
        "the image part rode the model's request"
    );

    // The log's user_message entry is the expanded multi-part message:
    // text (tag intact), the basename label, the image.
    let parsed = crate::parser::parse_file(&log_path).expect("the file reloads");
    let chain = parsed.tree.path_to_head();
    let entry = chain
        .iter()
        .find_map(|entry| match &entry.kind {
            crate::EntryKind::UserMessage { message } => Some(message),
            _ => None,
        })
        .expect("the user message entry");
    let tabit_providers::completion::Message::User { content } = entry else {
        panic!("a user message");
    };
    assert_eq!(content.len(), 3, "text, label, image");
    let last = content.iter().last().expect("the image part");
    assert!(
        matches!(last, tabit_providers::message::UserContent::Image(image)
            if image.media_type == Some(tabit_providers::message::ImageMediaType::PNG))
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

/// The door's composition order (the ruling): skills first — the body
/// appends to the text — then attachment parts over the expanded text,
/// so the label lands after the skill block in the joined event text.
#[tokio::test]
async fn skill_and_attachment_tags_compose_skills_first() {
    let store = temp_store("endpoint-skill-attachment");
    let cwd = std::env::temp_dir().join(format!("tabit-compose-door-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(cwd.join(".tabit/skills/commit")).expect("skill dir");
    std::fs::write(
        cwd.join(".tabit/skills/commit/SKILL.md"),
        "---\nname: commit\ndescription: Make a commit.\n---\nCOMMIT-BODY-MARKER\n",
    )
    .expect("SKILL.md");
    let (image_path, _png) = plant_png(&cwd, "attach.png");

    let skills = std::sync::Arc::new(crate::skills::discover_with_home(None, &cwd));
    let factory = Factory::new(vec![text_turn("done")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .skills(skills)
        .create(&cwd.display().to_string())
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    let text = format!("run <skill name=\"commit\"/> with <attachment path=\"{image_path}\"/>");
    handle.message(&id, &text);
    let frames = drain(&mut handle).await;
    assert_eq!(finished_outputs(&frames), vec!["done".to_string()]);

    let texts = user_texts(&frames);
    assert_eq!(texts, vec![text.clone()], "text is the authored message");
    let expanded = user_expanded(&frames);
    assert_eq!(expanded.len(), 1);
    let body_at = expanded[0].find("COMMIT-BODY-MARKER").expect("skill body");
    // The tag itself names the file (the anchor); the label is the
    // newline-separated basename after the text.
    let label_at = expanded[0].find("\n\nattach.png").expect("the label");
    assert!(
        body_at < label_at,
        "the skill block lands in the text, the attachment label after it: {}",
        expanded[0]
    );
    assert!(
        expanded[0].contains(&text),
        "the expanded fold carries the message verbatim, both tags the anchors"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

/// The first-part law at the wire (FRONTEND.md's `message_queued` and
/// `messages_discarded` rows): the queued acknowledgment and the
/// abort's discard both hand back the AUTHORED text — part[0], tags
/// intact, no skill body, no attachment label — and a salvaged draft
/// re-sent expands fresh, so history records the expansion exactly
/// once. Live and replay `user_message` events render the full joined
/// text; the §9 ledger closes across the roundtrip.
#[tokio::test]
async fn ack_and_discard_carry_the_authored_text_and_a_resend_expands_once() {
    let store = temp_store("endpoint-authored");
    let cwd = std::env::temp_dir().join(format!("tabit-authored-door-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(cwd.join(".tabit/skills/commit")).expect("skill dir");
    std::fs::write(
        cwd.join(".tabit/skills/commit/SKILL.md"),
        "---\nname: commit\ndescription: Make a commit.\n---\nCOMMIT-BODY-MARKER\n",
    )
    .expect("SKILL.md");
    let (image_path, _png) = plant_png(&cwd, "shot.png");
    let skills = std::sync::Arc::new(crate::skills::discover_with_home(None, &cwd));

    let factory = Factory::new(vec![tool_turn("t1", "slow"), text_turn("done")]);
    let session = factory
        .clone()
        .into_builder(store.clone())
        .skills(skills)
        .dynamic_tool(slow_tool())
        .create(&cwd.display().to_string())
        .expect("session");
    let log_path = session.path().expect("file-backed").to_path_buf();
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    let authored =
        format!("finish <skill name=\"commit\"/> with <attachment path=\"{image_path}\"/>");
    handle.message(&id, "run the tool");
    // While the slow tool runs: submit the tagged message (a queued
    // steer), then abort — the discard hands the draft back.
    let mut ack: Option<(String, String)> = None;
    let mut draft: Option<(String, String)> = None;
    let mut sent = false;
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), handle.next_event())
            .await
            .expect("the abort terminal arrives")
            .expect("the stream stays open");
        match &frame.event {
            SessionEvent::ToolCall { .. } if !sent => {
                sent = true;
                handle.message(&id, &authored);
                handle.abort(&id);
            }
            SessionEvent::MessageQueued { id, text } => ack = Some((id.clone(), text.clone())),
            SessionEvent::MessagesDiscarded { messages } => {
                assert_eq!(messages.len(), 1, "the one queued steer");
                draft = Some((messages[0].id.clone(), messages[0].text.clone()));
            }
            SessionEvent::RunAborted { .. } => break,
            _ => {}
        }
    }
    // Both carried the AUTHORED text: tags intact, no skill body, no
    // attachment label — the expansion never reaches the wire here.
    let (ack_id, ack_text) = ack.expect("the mid-run submit was acknowledged");
    let (discarded_id, draft) = draft.expect("the abort discarded the queue");
    assert_eq!(ack_text, authored, "message_queued hands back part[0]");
    assert_eq!(
        draft, authored,
        "the salvaged draft carries no expansion — re-sending re-expands fresh"
    );
    assert_eq!(
        ack_id, discarded_id,
        "the §9 ledger: the queued id closed exactly once"
    );

    // Re-send the salvaged draft (the frontend's salvage flow): it
    // expands at the door, fresh, and runs to completion.
    handle.message(&id, &draft);
    let mut frames = Vec::new();
    collect_until(&mut handle, &mut frames, |event| {
        matches!(event, SessionEvent::RunFinished { .. })
    })
    .await;
    assert_eq!(finished_outputs(&frames), vec!["done".to_string()]);
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame.event, SessionEvent::MessageQueued { .. })),
        "an idle send never queues — user_message is the acknowledgment"
    );
    let texts = user_texts(&frames);
    assert_eq!(
        texts,
        vec![authored.clone()],
        "text is authored, tags the anchors"
    );
    let expanded = user_expanded(&frames);
    assert_eq!(expanded.len(), 1, "one user message in the re-run");
    assert!(
        expanded[0].starts_with(&authored),
        "the expanded fold opens with the authored text: {}",
        expanded[0]
    );
    assert_eq!(
        expanded[0].matches("COMMIT-BODY-MARKER").count(),
        1,
        "the live user_message renders the expansion exactly once: {}",
        expanded[0]
    );
    assert!(
        expanded[0].contains("\n\nshot.png"),
        "the fold-owned separator joins the attachment label: {}",
        expanded[0]
    );

    // Replay renders the same full joined text (the one constructor).
    handle.replay(&id);
    let mut pass = Vec::new();
    collect_until(&mut handle, &mut pass, |event| {
        matches!(event, SessionEvent::ReplayEnd)
    })
    .await;
    let replayed = user_texts(&pass);
    assert_eq!(
        replayed.last(),
        Some(&texts[0]),
        "replay's user_message is the live one, verbatim"
    );

    handle.close_commands();
    while handle.next_event().await.is_some() {}

    // History records the expansion exactly once: the discarded draft
    // was never logged, the re-send's expansion is the only one.
    let branch = file_branch(&store, &log_path.display().to_string());
    let user_entries: Vec<String> = branch
        .iter()
        .filter_map(|entry| match &entry.kind {
            crate::EntryKind::UserMessage { message } => {
                Some(crate::session::joined_user_text(message))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        user_entries.len(),
        2,
        "the aborted run's opener and the re-sent draft: {user_entries:?}"
    );
    assert_eq!(
        user_entries
            .iter()
            .map(|text| text.matches("COMMIT-BODY-MARKER").count())
            .sum::<usize>(),
        1,
        "the expansion landed in history exactly once: {user_entries:?}"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

/// A mid-roundtrip checkout target resolves forward (the 2026-09-26
/// ruling, replacing the old loud refusal): checking out to the tool
/// turn's assistant entry — the announced turn id, mid-batch by
/// construction — lands the head at the batch's last tool result, and
/// `checked_out` reports the landing, not the ask.
#[tokio::test]
async fn a_midroundtrip_checkout_resolves_forward_to_the_batches_last_result() {
    let store = temp_store("checkout-midroundtrip");
    let session = Factory::new(vec![tool_turn("call-1", "echo"), text_turn("done")])
        .into_builder(store.clone())
        .dynamic_tool(echo_tool())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.message(&id, "go");
    let mut frames = Vec::new();
    collect_until(&mut handle, &mut frames, |event| {
        matches!(event, SessionEvent::RunFinished { .. })
    })
    .await;

    // The assistant-with-calls entry id is the announced turn id; the
    // batch's last (only) result id rides the tool_result event.
    let assistant_entry = frames
        .iter()
        .find_map(|frame| match &frame.event {
            SessionEvent::TurnStarted { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("the tool turn announced");
    let last_result = frames
        .iter()
        .find_map(|frame| match &frame.event {
            SessionEvent::ToolResult { entry_id, .. } => Some(entry_id.clone()),
            _ => None,
        })
        .expect("the batch's result announced");

    handle.checkout(&id, &assistant_entry);
    let mut checked = Vec::new();
    collect_until(&mut handle, &mut checked, |event| {
        matches!(event, SessionEvent::ReplayEnd)
    })
    .await;
    let landed = checked
        .iter()
        .find_map(|frame| match &frame.event {
            SessionEvent::CheckedOut { entry_id, .. } => Some(entry_id.clone()),
            _ => None,
        })
        .expect("checked_out");
    assert_eq!(
        landed, last_result,
        "the landing is the batch's last result, not the mid-batch ask"
    );
    // The pass re-rendered the NEW chain, which ends at the batch's
    // result: the pass carries the tool result and no turn after it.
    assert!(
        checked.iter().any(|frame| matches!(&frame.event,
            SessionEvent::ToolResult { entry_id, .. } if entry_id == &last_result)),
        "the pass's chain ends with the batch's result"
    );
    let done_turns = checked
        .iter()
        .filter(|frame| matches!(&frame.event, SessionEvent::TurnCommitted { .. }))
        .count();
    assert_eq!(done_turns, 1, "only the tool turn precedes the landing");
}

/// A session built selection-less (`None` — the zero-config boot
/// shape) over the given config, with the registry's default factory
/// (real builds — an unusable provider fails at run open, the honest
/// shape).
fn selectionless_session(store: SessionStore, config: &str) -> crate::Session {
    crate::SessionBuilder::new(
        store,
        std::sync::Arc::new(
            tabit_config::TabitConfig::from_toml_str(
                config,
                std::path::Path::new("providers.toml"),
            )
            .expect("config"),
        ),
        std::sync::Arc::new(tabit_config::AuthConfig::default()),
        None,
    )
    .expect("builder")
    .create("C:/w")
    .expect("session")
}

#[tokio::test]
async fn a_selection_less_boot_announces_null_and_fails_runs_at_open() {
    // The zero-config boot (the first-run ruling reversal): nothing
    // usable → the session opens selection-less. `session_opened`
    // carries `model: null`, the teaching note rides the startup
    // notes as `error { kind: model }`, no `model_changed` is ever
    // announced (not ahead of a replay pass either), and the first
    // message's run fails at open with `kind: "model"`.
    let store = temp_store("endpoint-selectionless");
    let session = selectionless_session(store.clone(), "");
    let mut handle = SessionHost::spawn(
        session,
        vec![tabit_protocol::StartupNotice::model_unusable(
            "no models available — create ~/.tabit/providers.toml",
        )],
        plain_wiring(&store),
        plain_data(),
    );
    let id = boot_id(&handle);

    handle.message(&id, "hi");
    // A replay request proves the pass announces no register either.
    handle.replay(&id);
    let frames = drain(&mut handle).await;

    match frames.first().map(|f| &f.event) {
        Some(SessionEvent::SessionOpened { resumed, .. }) => {
            assert!(!resumed, "the fresh boot announces fresh")
        }
        other => panic!("session_opened first, got {other:?}"),
    }
    match frames.get(1).map(|f| &f.event) {
        Some(SessionEvent::Notice {
            id, level, text, ..
        }) => {
            assert_eq!(id, tabit_protocol::NoticeId::MODEL_UNUSABLE);
            assert_eq!(*level, tabit_protocol::NoticeLevel::Error);
            assert!(text.contains("no models available"), "{text}");
        }
        other => panic!("the zero-config notice follows session_opened, got {other:?}"),
    }
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f.event, SessionEvent::ModelSelected { .. })),
        "a selection-less session never announces model_changed"
    );
    assert!(
        frames
            .iter()
            .any(|f| matches!(f.event, SessionEvent::ReplayBegin { .. })),
        "the pass still served"
    );
    let (kind, message) = frames
        .iter()
        .find_map(|f| match &f.event {
            SessionEvent::RunFailed { kind, message, .. } => Some((kind.clone(), message.clone())),
            _ => None,
        })
        .expect("the first message's run fails");
    assert_eq!(kind, tabit_protocol::RunFailedKind::MODEL);
    assert!(message.contains("no model selected"), "{message}");
    // The no-config half of the teaching split (FRONTEND.md §3.1):
    // `login` has nothing to validate against — the fix is the config
    // file and a restart.
    assert!(
        message.contains("providers.toml") && message.contains("restart"),
        "the failure teaches: {message}"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_model_command_lands_the_first_selection_on_a_selection_less_session() {
    // The provider is configured but unusable (no key, not declared
    // keyless): the `model` command validates existence only — the
    // register lands and `model_changed` announces; the session is
    // no longer selection-less. The run then fails at open on the
    // build failure (the missing key), still `kind: "model"`.
    let store = temp_store("endpoint-lands");
    let session = selectionless_session(
        store.clone(),
        r#"
[providers.locked]
base_url = "http://127.0.0.1:1/v1"
api = "openai-completions"

[[providers.locked.models]]
id = "m"
"#,
    );
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    let id = boot_id(&handle);

    handle.model(&id, ModelSelection::new("locked", "m"));
    let changed = until_event(&mut handle, |event| {
        matches!(event, SessionEvent::ModelSelected { .. })
    })
    .await;
    assert!(
        matches!(&changed.event, SessionEvent::ModelSelected { provider, model, .. } if provider == "locked" && model == "m"),
        "the first selection announces: {:?}",
        changed.event
    );

    // An unknown ref still errors at receive and moves nothing.
    handle.model(&id, ModelSelection::new("ghost", "m"));
    handle.message(&id, "hi");
    let frames = drain(&mut handle).await;
    assert!(
        frames.iter().any(|f| matches!(&f.event,
            SessionEvent::Notice { id, text, .. }
                if id == tabit_protocol::NoticeId::MODEL_COMMAND && text.contains("ghost"))),
        "the unknown ref is the immediate model error"
    );
    let failure = frames
        .iter()
        .find_map(|f| match &f.event {
            SessionEvent::RunFailed { kind, message, .. } => Some((kind.clone(), message.clone())),
            _ => None,
        })
        .expect("the run fails at open");
    assert_eq!(failure.0, tabit_protocol::RunFailedKind::MODEL);
    assert!(
        failure.1.contains("requires a key"),
        "the build failure, not a selection-less one: {}",
        failure.1
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

// --- login/logout: the built-in auth commands and the world refresh ---

/// The login/logout test world: `local` (keyless) plus `locked` (no
/// key, not keyless — the login widget's target) over an auth file in
/// the test's temp dir. The boot session is scripted (a CUSTOM
/// factory — the world refresh skips those; the world-swap semantics
/// are pinned at session/registry level in `tests.rs`), so these
/// tests cover command/announcement semantics only.
fn auth_world(auth_path: &std::path::Path) -> SessionHostData {
    let registry = crate::ModelRegistry::new(
        std::sync::Arc::new(
            tabit_config::TabitConfig::from_toml_str(
                r#"
[providers.local]
base_url = "http://127.0.0.1:1234/v1"
api = "openai-completions"
keyless = true

[[providers.local.models]]
id = "m"

[providers.locked]
base_url = "https://locked.example/v1"
api = "openai-completions"

[[providers.locked.models]]
id = "l1"
"#,
                std::path::Path::new("providers.toml"),
            )
            .expect("config"),
        ),
        std::sync::Arc::new(tabit_config::AuthConfig::default()),
    );
    SessionHostData {
        world: crate::registry::current_world(registry),
        auth_path: Some(auth_path.to_path_buf()),
        ..plain_data()
    }
}

/// The catalog announcements among `frames`: models catalogs as
/// usable ids, provider catalogs as (id, auth) pairs — the pair is
/// one re-announcement act, so the two vectors walk in lockstep.
type CatalogPair = (
    Vec<Vec<String>>,
    Vec<Vec<(String, tabit_protocol::ProviderAuth)>>,
);

fn catalogs(frames: &[EventFrame]) -> CatalogPair {
    let models = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::ModelsAvailable { providers } => {
                assert_eq!(frame.stream, None, "backend-level: no stream stamp");
                Some(providers.iter().map(|p| p.id.clone()).collect())
            }
            _ => None,
        })
        .collect();
    let providers = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::ProvidersAvailable { providers, .. } => {
                assert_eq!(frame.stream, None, "backend-level: no stream stamp");
                Some(providers.iter().map(|p| (p.id.clone(), p.auth)).collect())
            }
            _ => None,
        })
        .collect();
    (models, providers)
}

#[tokio::test]
async fn login_stores_the_key_and_re_announces_the_catalog() {
    let store = temp_store("endpoint-login");
    let auth_path = store.dir().join("auth.toml");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        auth_world(&auth_path),
    );
    let id = boot_id(&handle);

    handle.command_link().send(SessionCommand::Login {
        provider: "locked".to_string(),
        api_key: tabit_protocol::ApiKey("sk-secret-000".to_string()),
    });
    // A message afterwards, so the run's frames trail the ack.
    handle.message(&id, "go");
    let frames = drain(&mut handle).await;

    // The boot's announcements, then the login's re-announcement (the
    // ack — one act, both frames, last-wins fold): `locked` joins the
    // usable catalog, and its provider row flips `none` to `stored`.
    let (models, providers) = catalogs(&frames);
    assert_eq!(
        models,
        vec![
            vec!["local".to_string()],
            vec!["local".to_string(), "locked".to_string()],
        ],
        "login re-announces with the provider usable"
    );
    use tabit_protocol::ProviderAuth;
    let rows = |locked: ProviderAuth| {
        vec![
            ("local".to_string(), ProviderAuth::Keyless),
            ("locked".to_string(), locked),
        ]
    };
    assert_eq!(
        providers,
        vec![rows(ProviderAuth::None), rows(ProviderAuth::Stored)],
        "the login/logout view re-announces in the same act"
    );
    // The key landed in the auth file.
    let auth = tabit_config::AuthConfig::load(&auth_path).expect("the auth file exists");
    assert_eq!(auth.api_key("locked"), Some("sk-secret-000"));
    // No auth-kind error anywhere.
    assert!(
        !frames.iter().any(
            |frame| matches!(&frame.event, SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::AUTH_FAILED)
        ),
        "no auth error"
    );
    // The redaction pin: the key crossed the wire once and landed in
    // auth.toml — NO frame carries it (the sweep serializes every
    // frame exactly as the edge would).
    for frame in &frames {
        let line = tabit_protocol::to_wire_line(frame);
        assert!(
            !line.contains("sk-secret-000"),
            "the key never enters a frame: {line}"
        );
    }
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn login_to_an_unknown_provider_errors_auth_and_changes_nothing() {
    let store = temp_store("endpoint-login-unknown");
    let auth_path = store.dir().join("auth.toml");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        auth_world(&auth_path),
    );

    handle.command_link().send(SessionCommand::Login {
        provider: "nope".to_string(),
        api_key: tabit_protocol::ApiKey("sk-secret-000".to_string()),
    });
    let frames = drain(&mut handle).await;

    let errors: Vec<&str> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::Notice { id, text, .. }
                if id == tabit_protocol::NoticeId::AUTH_FAILED =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "one auth-kind error");
    assert!(errors[0].contains("nope"), "the message names it");
    // The error is backend-level (unstamped), no re-announcement
    // follows a failed login, and nothing was written.
    let auth_error = frames
        .iter()
        .find(|frame| matches!(&frame.event, SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::AUTH_FAILED))
        .expect("the auth error");
    assert_eq!(auth_error.stream, None, "backend-level");
    let (models, providers) = catalogs(&frames);
    assert_eq!(
        models.len(),
        1,
        "only the boot's announcement — a failed login does not re-announce"
    );
    assert_eq!(providers.len(), 1, "the boot's provider catalog only");
    assert!(!auth_path.exists(), "nothing was written");
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn logout_drops_the_provider_to_none_and_is_idempotent() {
    let store = temp_store("endpoint-logout");
    let auth_path = store.dir().join("auth.toml");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        auth_world(&auth_path),
    );
    let link = handle.command_link();

    link.send(SessionCommand::Login {
        provider: "locked".to_string(),
        api_key: tabit_protocol::ApiKey("sk-secret-000".to_string()),
    });
    link.send(SessionCommand::Logout {
        provider: "locked".to_string(),
    });
    // The idempotent no-op: an absent key still re-announces, never errors.
    link.send(SessionCommand::Logout {
        provider: "locked".to_string(),
    });
    let frames = drain(&mut handle).await;

    let (models, providers) = catalogs(&frames);
    assert_eq!(
        models,
        vec![
            vec!["local".to_string()],
            vec!["local".to_string(), "locked".to_string()],
            vec!["local".to_string()],
            vec!["local".to_string()],
        ],
        "login, then logout, then the idempotent logout — each acked by the catalog"
    );
    use tabit_protocol::ProviderAuth;
    let rows = |locked: ProviderAuth| {
        vec![
            ("local".to_string(), ProviderAuth::Keyless),
            ("locked".to_string(), locked),
        ]
    };
    assert_eq!(
        providers,
        vec![
            rows(ProviderAuth::None),
            rows(ProviderAuth::Stored),
            rows(ProviderAuth::None),
            rows(ProviderAuth::None),
        ],
        "the provider row flips with each world refresh"
    );
    assert!(
        !frames.iter().any(
            |frame| matches!(&frame.event, SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::AUTH_FAILED)
        ),
        "no auth error — logout is total"
    );
    let auth = tabit_config::AuthConfig::load(&auth_path).expect("the auth file exists");
    assert_eq!(auth.api_key("locked"), None, "the key is gone");
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_in_flight_run_finishes_on_its_bound_agent_across_a_logout() {
    // The refresh walks resident workers while a run is in flight:
    // the run bound its agent at open, so it finishes untouched (the
    // re-announcement lands mid-run on the same stream), and only the
    // NEXT run open would feel the new world.
    let store = temp_store("endpoint-logout-inflight");
    let auth_path = store.dir().join("auth.toml");
    std::fs::create_dir_all(store.dir()).expect("the test dir");
    std::fs::write(&auth_path, "[providers.p]\napi_key = \"sk-x\"\n").expect("seed auth");
    let session = Factory::new(vec![
        tool_turn("t1", "slow"),
        text_turn("finished regardless"),
    ])
    .into_builder(store.clone())
    .dynamic_tool(slow_tool())
    .create("C:/w")
    .expect("session");
    let world = crate::registry::current_world(crate::ModelRegistry::new(
        crate::tests::test_config(),
        std::sync::Arc::new(tabit_config::AuthConfig::load(&auth_path).expect("auth")),
    ));
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        SessionHostData {
            world,
            auth_path: Some(auth_path.clone()),
            ..plain_data()
        },
    );
    let id = boot_id(&handle);

    handle.message(&id, "run the tool");
    let mut logged_out = false;
    let mut frames = Vec::new();
    while let Some(frame) = handle.next_event().await {
        if !logged_out && matches!(frame.event, SessionEvent::ToolCall { .. }) {
            logged_out = true;
            handle.command_link().send(SessionCommand::Logout {
                provider: "p".to_string(),
            });
        }
        if terminal(&frame.event) {
            handle.close_commands();
        }
        frames.push(frame);
    }
    assert!(logged_out, "the logout landed mid-run");
    assert_eq!(
        finished_outputs(&frames),
        vec!["finished regardless"],
        "the in-flight run finished on the agent it bound at open"
    );
    // The refresh's ack arrived on the stream mid-run (after the
    // tool call whose sighting triggered the logout).
    let tool_call_at = frames
        .iter()
        .position(|f| matches!(&f.event, SessionEvent::ToolCall { .. }))
        .expect("the tool call");
    let reannounced_at = frames
        .iter()
        .rposition(|f| matches!(&f.event, SessionEvent::ModelsAvailable { .. }))
        .expect("the re-announcement");
    assert!(
        reannounced_at > tool_call_at,
        "the re-announcement landed mid-run"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_login_before_attach_parks_and_serves_at_attach() {
    // The prepared-supervisor law holds for the auth pair too: a login
    // arriving before the boot's data exists parks on the door and
    // drains at attach — the write lands and the re-announcement
    // follows the boot's own catalog.
    let store = temp_store("endpoint-login-parked");
    let auth_path = store.dir().join("auth.toml");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let wiring = plain_wiring(&store);
    let node = wiring.node.clone();
    let frontend = crate::endpoint::mount_frontend(&node);
    let mount = SessionHost::mount(wiring, frontend);

    // The early arrival: no session exists yet, the door is unarmed.
    let arrival = crate::Channel::local("early", |_| {}, |_| {});
    node.intake(
        &arrival,
        tabit_wire::node::Inbound::Command(SessionCommand::Login {
            provider: "locked".to_string(),
            api_key: tabit_protocol::ApiKey("sk-parked".to_string()),
        }),
    );
    assert!(
        !auth_path.exists(),
        "parked — nothing served before the attach"
    );

    let mut handle = mount.attach(session, Vec::new(), auth_world(&auth_path));
    let frames = drain(&mut handle).await;
    let (models, providers) = catalogs(&frames);
    assert_eq!(
        models,
        vec![
            vec!["local".to_string()],
            vec!["local".to_string(), "locked".to_string()],
        ],
        "the parked login drains at attach: the boot's catalog, then its re-announcement"
    );
    assert_eq!(
        providers.len(),
        2,
        "the provider catalog rides the same act"
    );
    let auth = tabit_config::AuthConfig::load(&auth_path).expect("the auth file exists");
    assert_eq!(auth.api_key("locked"), Some("sk-parked"));
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_login_without_a_resolvable_auth_path_errors_auth() {
    // No $TABIT_AUTH, no home — the write has nowhere to land: a
    // graceful, named auth error, nothing written, no re-announcement.
    let store = temp_store("endpoint-login-nopath");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    // The world knows the provider (test_config's `p`); only the path
    // is missing.
    let data = SessionHostData {
        world: crate::registry::current_world(crate::ModelRegistry::new(
            crate::tests::test_config(),
            crate::tests::test_auth(),
        )),
        auth_path: None,
        ..plain_data()
    };
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), data);
    handle.command_link().send(SessionCommand::Login {
        provider: "p".to_string(),
        api_key: tabit_protocol::ApiKey("sk-x".to_string()),
    });
    let frames = drain(&mut handle).await;
    let errors: Vec<&str> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::Notice { id, text, .. }
                if id == tabit_protocol::NoticeId::AUTH_FAILED =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "one auth-kind error");
    assert!(
        errors[0].contains("cannot resolve the auth file path"),
        "{}",
        errors[0]
    );
    assert_eq!(
        catalogs(&frames).0.len(),
        1,
        "a failed login does not re-announce"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_logout_leaves_an_env_keyed_provider_usable() {
    // The re-announcement reflects reality (FRONTEND.md §5): logout
    // removes the auth.toml entry, not the environment — a provider
    // whose `api_key_env` still supplies a key keeps its catalog row.
    let store = temp_store("endpoint-logout-env");
    let auth_path = store.dir().join("auth.toml");
    // A unique variable no other test reads (the only in-process env
    // reader is this provider's `resolve_api_key`).
    #[allow(unsafe_code, clippy::missing_safety_doc)]
    unsafe {
        std::env::set_var("TABIT_TEST_ENVFRONT_KEY", "sk-env");
    }
    let registry = crate::ModelRegistry::new(
        std::sync::Arc::new(
            tabit_config::TabitConfig::from_toml_str(
                r#"
[providers.envfront]
base_url = "https://envfront.example/v1"
api = "openai-completions"
api_key_env = "TABIT_TEST_ENVFRONT_KEY"

[[providers.envfront.models]]
id = "m"
"#,
                std::path::Path::new("providers.toml"),
            )
            .expect("config"),
        ),
        std::sync::Arc::new(tabit_config::AuthConfig::default()),
    );
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        SessionHostData {
            world: crate::registry::current_world(registry),
            auth_path: Some(auth_path.clone()),
            ..plain_data()
        },
    );
    handle.command_link().send(SessionCommand::Logout {
        provider: "envfront".to_string(),
    });
    let frames = drain(&mut handle).await;
    let (models, providers) = catalogs(&frames);
    assert_eq!(
        models,
        vec![vec!["envfront".to_string()], vec!["envfront".to_string()],],
        "usable before and after: the env var still supplies the key"
    );
    assert_eq!(
        providers,
        vec![
            vec![("envfront".to_string(), tabit_protocol::ProviderAuth::Env)],
            vec![("envfront".to_string(), tabit_protocol::ProviderAuth::Env)],
        ],
        "env survives logout unchanged — the app cannot unset it"
    );
    assert!(
        !frames.iter().any(
            |frame| matches!(&frame.event, SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::AUTH_FAILED)
        ),
        "logout is total"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn login_with_an_empty_key_errors_auth_and_writes_nothing() {
    // An empty/whitespace key is a typo, not a credential: storing it
    // would flip the provider usable and meet the user as a 401
    // (`kind: provider`, off the teaching path). The door rejects it
    // as `kind: auth` — no write, no re-announcement.
    let store = temp_store("endpoint-login-empty");
    let auth_path = store.dir().join("auth.toml");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        auth_world(&auth_path),
    );

    handle.command_link().send(SessionCommand::Login {
        provider: "locked".to_string(),
        api_key: tabit_protocol::ApiKey("   ".to_string()),
    });
    let frames = drain(&mut handle).await;

    let errors: Vec<&str> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::Notice { id, text, .. }
                if id == tabit_protocol::NoticeId::AUTH_FAILED =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "one auth-kind error");
    assert!(errors[0].contains("empty api_key"), "{}", errors[0]);
    assert!(
        errors[0].contains("locked"),
        "the message names the provider"
    );
    assert_eq!(
        catalogs(&frames).0.len(),
        1,
        "a rejected login does not re-announce"
    );
    assert!(!auth_path.exists(), "nothing was written");
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_login_mid_build_reaches_the_new_session_via_the_generation_recheck() {
    // The new_session/world-refresh race: the create closure reads
    // the world cell, and a login landing between that read and the
    // worker insert walks the resident workers without the new
    // session. The generation bracket catches the bump and applies
    // the refresh to the just-built session directly. The login
    // crosses the by-type door from INSIDE the build — the
    // deterministic mid-build landing (handlers run synchronously on
    // the caller's task, so the intake below IS the interleaving).
    let store = temp_store("endpoint-new-session-race");
    let auth_path = store.dir().join("auth.toml");
    let session = Factory::new(vec![text_turn("boot")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let data = auth_world(&auth_path);
    let wiring = plain_wiring(&store);
    let node = wiring.node.clone();
    // The factory the build installs — world-tracked provenance, so a
    // refresh reaching the session swaps it (a custom factory would
    // survive; that provenance is pinned elsewhere).
    let built_factory =
        std::sync::Arc::new(std::sync::Mutex::new(None::<crate::session::ModelFactory>));
    let data = SessionHostData {
        create: std::sync::Arc::new({
            let world = data.world.clone();
            let node = node.clone();
            let built_factory = built_factory.clone();
            let create_store = store.clone();
            move || {
                // Read the world at call time, as the real builders do.
                let registry = lock(&world).registry();
                let factory = registry.factory();
                *built_factory.lock().unwrap() = Some(factory.clone());
                let built = Factory::new(vec![text_turn("new")])
                    .into_builder(create_store.clone())
                    .world_factory(factory)
                    .create("C:/w")
                    .map(|session| (session, Vec::new()))
                    .map_err(|error| error.to_string());
                // The login lands mid-build — after this session's
                // world read, before its worker insert.
                let arrival = crate::Channel::local("co-frontend", |_| {}, |_| {});
                node.intake(
                    &arrival,
                    tabit_wire::node::Inbound::Command(SessionCommand::Login {
                        provider: "locked".to_string(),
                        api_key: tabit_protocol::ApiKey("sk-mid-build".to_string()),
                    }),
                );
                built
            }
        }),
        ..data
    };
    let mut handle = SessionHost::spawn(session, Vec::new(), wiring, data);
    let boot = boot_id(&handle);
    let link = handle.command_link();

    link.send(SessionCommand::NewSession);
    let frame = until_event(
        &mut handle,
        |event| matches!(event, SessionEvent::SessionOpened { id, .. } if id != &boot),
    )
    .await;
    let created = match frame.event {
        SessionEvent::SessionOpened { id, .. } => id,
        other => panic!("expected session_opened, got {other:?}"),
    };

    // The login landed (its write is synchronous with the intake).
    let auth = tabit_config::AuthConfig::load(&auth_path).expect("the auth file exists");
    assert_eq!(auth.api_key("locked"), Some("sk-mid-build"));
    // The refresh reached the just-built session: its world factory is
    // no longer the one the build recorded. Without the generation
    // re-check the refresh's worker walk misses this session (it was
    // not yet registered) and the factory stays the stale one.
    let worker = lock(&handle.workers)
        .get(&created)
        .cloned()
        .expect("the new session's worker");
    let current = lock(&worker.world).factory.clone();
    let built = built_factory
        .lock()
        .unwrap()
        .clone()
        .expect("the build recorded its factory");
    assert!(
        !std::sync::Arc::ptr_eq(&current, &built),
        "the mid-build login's refresh reached the new session"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_early_open_session_parks_until_the_boot_attaches() {
    // The prepared-supervisor law's open arm: an `open_session`
    // arriving before the boot's data exists parks on the door and
    // drains at attach, behind the boot's announcements — the
    // new-session twin's sibling, through the other builder.
    let store = temp_store("endpoint-early-open-session");
    let session = Factory::new(vec![text_turn("never")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let wiring = plain_wiring(&store);
    let node = wiring.node.clone();

    let structure = SessionHost::mount(wiring, crate::mount_frontend(&node));
    let lane = crate::Channel::local("co-frontend", |_| {}, |_| {});
    node.intake(
        &lane,
        tabit_wire::node::Inbound::Command(SessionCommand::OpenSession {
            id: "stored-1".to_string(),
        }),
    );

    let opened_id = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let open_store = store.clone();
    let data = SessionHostData {
        open: std::sync::Arc::new({
            let opened_id = opened_id.clone();
            move |id: &str| {
                opened_id.lock().unwrap().push(id.to_string());
                Factory::new(vec![text_turn("reopened")])
                    .into_builder(open_store.clone())
                    .create("C:/w")
                    .map(|session| (session, Vec::new()))
                    .map_err(|error| error.to_string())
            }
        }),
        ..plain_data()
    };
    let mut handle = structure.attach(session, Vec::new(), data);
    let boot = boot_id(&handle);
    let frames = drain(&mut handle).await;
    let opened: Vec<String> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::SessionOpened { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        opened.len(),
        2,
        "the boot's announcement and the parked session's: {opened:?}"
    );
    assert_eq!(opened[0], boot, "the boot's announcement leads");
    assert_ne!(opened[1], boot, "the parked open_session follows behind it");
    assert_eq!(
        opened_id.lock().unwrap().as_slice(),
        ["stored-1"],
        "the parked command's payload survived the park"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_logout_before_attach_parks_and_serves_at_attach() {
    // The login twin's other half: a logout arriving before the
    // boot's data exists parks and drains at attach — the boot's
    // catalog, then the refresh's re-announcement behind it.
    let store = temp_store("endpoint-logout-parked");
    let auth_path = store.dir().join("auth.toml");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let wiring = plain_wiring(&store);
    let node = wiring.node.clone();
    let mount = SessionHost::mount(wiring, crate::endpoint::mount_frontend(&node));

    let arrival = crate::Channel::local("early", |_| {}, |_| {});
    node.intake(
        &arrival,
        tabit_wire::node::Inbound::Command(SessionCommand::Logout {
            provider: "locked".to_string(),
        }),
    );
    assert!(
        !auth_path.exists(),
        "parked — nothing served before the attach"
    );

    let mut handle = mount.attach(session, Vec::new(), auth_world(&auth_path));
    let frames = drain(&mut handle).await;
    let (models, providers) = catalogs(&frames);
    assert_eq!(
        models,
        vec![vec!["local".to_string()], vec!["local".to_string()]],
        "the parked logout drains at attach: the boot's catalog, then its re-announcement"
    );
    assert_eq!(
        providers.len(),
        2,
        "the provider catalog rides the same act"
    );
    assert!(
        !frames.iter().any(
            |frame| matches!(&frame.event, SessionEvent::Notice { id, .. } if id == tabit_protocol::NoticeId::AUTH_FAILED)
        ),
        "a no-op logout is no error — logout is total"
    );
    assert!(!auth_path.exists(), "a removal never creates the file");
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_login_whose_auth_write_fails_errors_auth() {
    // The provider is known and the key is fine; the WRITE fails
    // (the auth path is an existing directory — the atomic rename
    // onto it fails portably). The refusal is a named auth error,
    // nothing re-announces.
    let store = temp_store("endpoint-login-writefails");
    let auth_path = store.dir().join("auth.toml");
    std::fs::create_dir_all(&auth_path).expect("the auth path as a directory");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        auth_world(&auth_path),
    );

    handle.command_link().send(SessionCommand::Login {
        provider: "locked".to_string(),
        api_key: tabit_protocol::ApiKey("sk-x".to_string()),
    });
    let frames = drain(&mut handle).await;
    let errors: Vec<&str> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::Notice { id, text, .. }
                if id == tabit_protocol::NoticeId::AUTH_FAILED =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "one auth-kind error");
    assert!(errors[0].contains("could not write"), "{}", errors[0]);
    assert_eq!(
        catalogs(&frames).0.len(),
        1,
        "a failed login does not re-announce"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_logout_without_a_resolvable_auth_path_errors_auth() {
    // The login twin's other half (plain_data's auth_path is None):
    // logout is total over STORED keys, but with nowhere to resolve
    // the auth file the door reports the named auth error.
    let store = temp_store("endpoint-logout-nopath");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(session, Vec::new(), plain_wiring(&store), plain_data());
    handle.command_link().send(SessionCommand::Logout {
        provider: "p".to_string(),
    });
    let frames = drain(&mut handle).await;
    let errors: Vec<&str> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::Notice { id, text, .. }
                if id == tabit_protocol::NoticeId::AUTH_FAILED =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "one auth-kind error");
    assert!(
        errors[0].contains("cannot resolve the auth file path"),
        "{}",
        errors[0]
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_logout_whose_auth_file_is_malformed_errors_auth() {
    // The removal's read fails (the existing auth file is not TOML):
    // a named auth error, no re-announcement — the refresh never
    // runs on a failed write. (The directory trick does not reach
    // this arm: remove_api_key treats a non-file path as a no-op.)
    let store = temp_store("endpoint-logout-writefails");
    std::fs::create_dir_all(store.dir()).expect("the test dir");
    let auth_path = store.dir().join("auth.toml");
    std::fs::write(&auth_path, "[providers.x\n").expect("seed a broken auth file");
    let session = Factory::new(vec![text_turn("hi")])
        .into_builder(store.clone())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        auth_world(&auth_path),
    );

    handle.command_link().send(SessionCommand::Logout {
        provider: "locked".to_string(),
    });
    let frames = drain(&mut handle).await;
    let errors: Vec<&str> = frames
        .iter()
        .filter_map(|frame| match &frame.event {
            SessionEvent::Notice { id, text, .. }
                if id == tabit_protocol::NoticeId::AUTH_FAILED =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "one auth-kind error");
    assert!(errors[0].contains("could not write"), "{}", errors[0]);
    assert_eq!(
        catalogs(&frames).0.len(),
        1,
        "a failed logout does not re-announce"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[test]
fn catalog_status_wire_maps_every_boot_outcome() {
    // The v26 mapping's table, directly: one fold, both announcement
    // sites (the boot's attach test above pins the Updated arm end to
    // end; the refresh re-announces the same status verbatim).
    use crate::registry::CatalogStatus;
    use tabit_protocol::CatalogState;
    let cases: Vec<(CatalogStatus, CatalogState, Option<String>)> = vec![
        (CatalogStatus::Disabled, CatalogState::Disabled, None),
        (
            CatalogStatus::Cached {
                version: Some("v1".to_string()),
            },
            CatalogState::Cached,
            Some("v1".to_string()),
        ),
        (
            CatalogStatus::Cached { version: None },
            CatalogState::Cached,
            None,
        ),
        (
            CatalogStatus::Fresh {
                version: Some("v2".to_string()),
            },
            CatalogState::Fresh,
            Some("v2".to_string()),
        ),
        (
            CatalogStatus::Fresh { version: None },
            CatalogState::Fresh,
            None,
        ),
        (
            CatalogStatus::Updated {
                version: "v3".to_string(),
            },
            CatalogState::Updated,
            Some("v3".to_string()),
        ),
        (CatalogStatus::Pending, CatalogState::Pending, None),
        (
            CatalogStatus::Offline {
                version: Some("v4".to_string()),
            },
            CatalogState::Offline,
            Some("v4".to_string()),
        ),
        (
            CatalogStatus::Offline { version: None },
            CatalogState::Offline,
            None,
        ),
    ];
    for (status, state, version) in cases {
        assert_eq!(
            catalog_status_wire(&status),
            tabit_protocol::CatalogChannelStatus { state, version },
            "{status:?}"
        );
    }
}
