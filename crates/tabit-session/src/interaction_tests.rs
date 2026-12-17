//! Interaction tests over the actor: the ask pattern end to end — a
//! policy hook's card answered over the command link, the ask-the-user
//! tool body, session-memory "Always allow", and abort closing an open
//! card totally.

use super::*;
use crate::SessionEvent;
use crate::tests::{Factory, temp_store, text_turn, tool_turn};
use serde_json::json;
use tabit_engine::test_utils::MockStreamEvent;
use tabit_engine::tool::{DynamicTool, ToolOutput};
use tabit_protocol::SessionCommand;
use tabit_providers::completion::Usage;

/// A minimal ask-gate over the public hook surface — the seam these
/// tests cover (a policy hook asking through the run context, the hub
/// routing, the actor answering). The real permission gate is the
/// `gate` extension package (EXTENSIONS.md); the binary assembles
/// hooks exactly the way this factory does.
fn gated_gate() -> tabit_engine::agent::HookStack {
    use tabit_engine::agent::hook::ToolCallAction;
    let granted: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::Arc::default();
    tabit_engine::agent::HookStack::new().hook(
        ("test-gate", 0),
        tabit_engine::agent::on::tool_call(move |ctx, call| {
            let granted = granted.clone();
            let tool = call.tool_name.to_string();
            let args = call.args.to_string();
            let interaction = ctx.interaction();
            Box::pin(async move {
                if tool != "bash" {
                    return ToolCallAction::run();
                }
                if granted
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .contains(&tool)
                {
                    return ToolCallAction::run();
                }
                let Some(interaction) = interaction else {
                    return ToolCallAction::skip(
                        "`bash` requires permission, but this session has no interactive \
                         frontend to grant it — the call did not run",
                    );
                };
                let card = tabit_protocol::templates::SelectOneCard {
                    title: format!("Allow `{tool}` to run?"),
                    body: args,
                    options: vec![
                        tabit_protocol::templates::SelectOption::new("Allow"),
                        tabit_protocol::templates::SelectOption {
                            label: "Always allow".to_string(),
                            description: Some(
                                "skip prompts for this tool until the session ends".to_string(),
                            ),
                        },
                        tabit_protocol::templates::SelectOption::new("Deny"),
                    ],
                    free_text: true,
                    display: None,
                };
                let payload = serde_json::to_value(card).expect("the select template serializes");
                let answer = match interaction
                    .request(tabit_protocol::templates::ui::SELECT_ONE, payload)
                    .await
                {
                    tabit_engine::tool::interaction::InteractionOutcome::Answered(payload) => {
                        serde_json::from_value::<tabit_protocol::templates::SelectAnswer>(payload)
                            .unwrap_or_default()
                    }
                    tabit_engine::tool::interaction::InteractionOutcome::Dismissed => {
                        tabit_protocol::templates::SelectAnswer::default()
                    }
                };
                match answer.selected.first().map(String::as_str) {
                    Some("Allow") => ToolCallAction::run(),
                    Some("Always allow") => {
                        granted
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .insert(tool.clone());
                        ToolCallAction::run()
                    }
                    _ => {
                        let reason = match answer.text.as_deref() {
                            Some(text) if !text.trim().is_empty() => format!(": {text}"),
                            _ => String::new(),
                        };
                        ToolCallAction::skip(format!(
                            "the user denied `{tool}`{reason} — the call did not run"
                        ))
                    }
                }
            })
        }),
    )
}

fn gated_tool() -> DynamicTool {
    DynamicTool::new(
        "bash",
        "gated echo",
        json!({"type":"object","properties":{"value":{"type":"string"}}}),
        |_ctx, args| {
            Box::pin(async move {
                Ok(ToolOutput::text(format!(
                    "ran: {}",
                    args.get("value").and_then(|v| v.as_str()).unwrap_or("?")
                )))
            })
        },
    )
}

/// An asking-tool double (the deleted `ask_user` tool's shape): the
/// body is one ask over the ToolContext capability.
fn asking_tool() -> DynamicTool {
    DynamicTool::new(
        "ask_user",
        "asks the user",
        json!({"type":"object","properties":{"question":{"type":"string"}}}),
        |ctx, args| {
            Box::pin(async move {
                use tabit_engine::tool::interaction::UserInteraction;
                let question = args
                    .get("question")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let Some(interaction) = ctx.get::<std::sync::Arc<dyn UserInteraction>>().cloned()
                else {
                    return Ok(ToolOutput::text("no interactive frontend"));
                };
                let payload = serde_json::to_value(tabit_protocol::templates::SelectAnyCard {
                    title: "Question".to_string(),
                    body: question,
                    options: Vec::new(),
                    free_text: true,
                    display: None,
                })
                .expect("the select template serializes");
                let reply = interaction
                    .request(tabit_protocol::templates::ui::SELECT_ANY, payload)
                    .await;
                let text = match reply {
                    tabit_engine::tool::interaction::InteractionOutcome::Answered(payload) => {
                        serde_json::from_value::<tabit_protocol::templates::SelectAnswer>(payload)
                            .map(|a| a.text)
                            .ok()
                            .flatten()
                    }
                    tabit_engine::tool::interaction::InteractionOutcome::Dismissed => None,
                };
                Ok(ToolOutput::text(
                    text.unwrap_or_else(|| "dismissed".to_string()),
                ))
            })
        },
    )
}

fn interaction_count(frames: &[EventFrame]) -> usize {
    frames
        .iter()
        .filter(|frame| matches!(frame.event, SessionEvent::InteractionRequest { .. }))
        .count()
}

/// Drive one run to completion, answering every interaction request with
/// `answer(id)`; returns the frames.
async fn run_answering(
    handle: &mut SessionHost,
    link: &crate::SessionCommandLink,
    answer: impl Fn(&str, &str) -> SessionCommand,
) -> Vec<EventFrame> {
    let session = handle.info().session_id.clone();
    handle.message(&session, "go");
    let mut frames = Vec::new();
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), handle.next_event())
            .await
            .expect("the run must keep producing events (or end) within 5s");
        let Some(frame) = frame else { break };
        if let SessionEvent::InteractionRequest { id, .. } = &frame.event {
            let command = answer(&session, id);
            link.send(command);
        }
        if matches!(
            frame.event,
            SessionEvent::RunFinished { .. }
                | SessionEvent::RunAborted { .. }
                | SessionEvent::RunFailed { .. }
        ) {
            handle.close_commands();
        }
        frames.push(frame);
    }
    frames
}

#[tokio::test]
async fn a_permission_card_answered_allow_runs_the_tool() {
    let store = temp_store("permit-allow");
    let session = Factory::new(vec![
        tool_turn("t1", "bash"),
        text_turn("after the command"),
    ])
    .into_builder(store.clone())
    .dynamic_tool(gated_tool())
    .hooks(gated_gate())
    .create("C:/w")
    .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        crate::tests::plain_data(),
    );
    let link = handle.command_link();

    let frames = run_answering(&mut handle, &link, |session, id| {
        SessionCommand::InteractionResponse {
            session: Some(session.to_string()),
            id: id.to_string(),
            payload: json!({"selected": ["Allow"]}),
        }
    })
    .await;

    assert_eq!(interaction_count(&frames), 1, "one card for one gated call");
    let result = frames.iter().find_map(|f| match &f.event {
        SessionEvent::ToolResult { name, content, .. } if name == "bash" => Some(content.clone()),
        _ => None,
    });
    assert_eq!(
        result.as_deref(),
        Some("ran: x"),
        "Allow ran the body — the result is the body's own output"
    );
    assert_eq!(finished_outputs(&frames), vec!["after the command"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn a_permission_denial_skips_the_tool_in_band() {
    let store = temp_store("permit-deny");
    let session = Factory::new(vec![
        tool_turn("t1", "bash"),
        text_turn("understood, not running it"),
    ])
    .into_builder(store.clone())
    .dynamic_tool(gated_tool())
    .hooks(gated_gate())
    .create("C:/w")
    .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        crate::tests::plain_data(),
    );
    let link = handle.command_link();

    let frames = run_answering(&mut handle, &link, |session, id| {
        SessionCommand::InteractionResponse {
            session: Some(session.to_string()),
            id: id.to_string(),
            payload: json!({"selected": ["Deny"], "text": "never in tests"}),
        }
    })
    .await;

    // The body never ran (its "ran: …" text is absent) — the model saw
    // the in-band denial instead, and the run continued to the final
    // turn.
    let result = frames.iter().find_map(|f| match &f.event {
        SessionEvent::ToolResult { name, content, .. } if name == "bash" => Some(content.clone()),
        _ => None,
    });
    let result = result.expect("a denial replaces the body's output");
    assert!(result.contains("denied"), "{result}");
    assert!(
        result.contains("never in tests"),
        "the reason rides: {result}"
    );
    assert!(result.contains("did not run"), "{result}");
    assert_eq!(
        finished_outputs(&frames),
        vec!["understood, not running it"]
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn always_allow_remembers_across_calls_in_the_session() {
    let store = temp_store("permit-always");
    let session = Factory::new(vec![
        tool_turn("t1", "bash"),
        tool_turn("t2", "bash"),
        text_turn("done"),
    ])
    .into_builder(store.clone())
    .dynamic_tool(gated_tool())
    .hooks(gated_gate())
    .create("C:/w")
    .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        crate::tests::plain_data(),
    );
    let link = handle.command_link();

    let frames = run_answering(&mut handle, &link, |session, id| {
        SessionCommand::InteractionResponse {
            session: Some(session.to_string()),
            id: id.to_string(),
            payload: json!({"selected": ["Always allow"]}),
        }
    })
    .await;

    // One card (the first call); the second passes on session memory.
    assert_eq!(interaction_count(&frames), 1);
    assert_eq!(finished_outputs(&frames), vec!["done"]);

    // EXTENSIONS.md ruling: the memory is session state, never persisted —
    // a resumed session (fresh process) asks again.
    let path = handle.info().session_path.clone();
    // The fresh process: the handle AND the command link drop (a live
    // link keeps the worker's command channel open — no EOF, no
    // wind-down).
    drop(link);
    drop(handle);
    // The drop's wind-down is async; the fresh process can open the
    // file once the single-writer claim releases.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match tabit_log::claim_session(std::path::Path::new(&path)) {
                Ok(guard) => {
                    drop(guard);
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(25)).await,
            }
        }
    })
    .await
    .expect("the closed session's claim releases");
    let (session, _report) = Factory::new(vec![tool_turn("t3", "bash"), text_turn("again")])
        .into_builder(store.clone())
        .dynamic_tool(gated_tool())
        .hooks(gated_gate())
        .resume(std::path::Path::new(&path), "C:/w")
        .expect("resume");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        crate::tests::plain_data(),
    );
    let link = handle.command_link();
    let frames = run_answering(&mut handle, &link, |session, id| {
        SessionCommand::InteractionResponse {
            session: Some(session.to_string()),
            id: id.to_string(),
            payload: json!({"selected": ["Allow"]}),
        }
    })
    .await;
    assert_eq!(
        interaction_count(&frames),
        1,
        "a resumed session re-asks: 'Always allow' did not survive the process"
    );
    assert_eq!(finished_outputs(&frames), vec!["again"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn an_ask_user_tool_body_round_trips_the_question_and_answer() {
    let store = temp_store("ask-user");
    let session = Factory::new(vec![
        tool_turn("t1", "ask_user"),
        text_turn("the user said main.rs"),
    ])
    .into_builder(store.clone())
    .dynamic_tool(asking_tool())
    .create("C:/w")
    .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        crate::tests::plain_data(),
    );
    let link = handle.command_link();

    let frames = run_answering(&mut handle, &link, |session, id| {
        SessionCommand::InteractionResponse {
            session: Some(session.to_string()),
            id: id.to_string(),
            payload: json!({"text": "main.rs"}),
        }
    })
    .await;

    assert_eq!(interaction_count(&frames), 1);
    let result = frames.iter().find_map(|f| match &f.event {
        SessionEvent::ToolResult { name, content, .. } if name == "ask_user" => {
            Some(content.clone())
        }
        _ => None,
    });
    assert_eq!(
        result.as_deref(),
        Some("main.rs"),
        "the answer routed back through the hub reached the tool body"
    );
    assert_eq!(finished_outputs(&frames), vec!["the user said main.rs"]);
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn frontend_death_with_a_card_open_winds_the_worker_down() {
    // The orphaned-backend regression (ruled 2026-08: the core dies with
    // the frontend, regardless of state): a card parked on an answer
    // that can never arrive must not pin the worker — the death watcher
    // aborts the run and the worker winds down.
    let store = temp_store("permit-death");
    let session = Factory::new(vec![tool_turn("t1", "bash"), text_turn("unreachable")])
        .into_builder(store.clone())
        .dynamic_tool(gated_tool())
        .hooks(gated_gate())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        crate::tests::plain_data(),
    );
    let mut events = handle.take_events().expect("the event stream");

    handle.message(handle.info().session_id.as_str(), "run it");
    let mut saw_card = false;
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("the card must open within 5s");
        if matches!(
            frame,
            Some(tabit_protocol::EventFrame {
                // The hub's own asks are origin-stamped (the asking
                // participant's speech) — the kind is what identifies
                // the card.
                event: SessionEvent::InteractionRequest { .. },
                ..
            })
        ) {
            saw_card = true;
            break;
        }
        if frame.is_none() {
            break;
        }
    }
    assert!(saw_card, "the card opened before the death");

    // The frontend dies with the card open; the worker must wind down
    // (closing stats appear) rather than await the answer forever.
    drop(events);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if handle.closing_stats().is_some() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the worker must wind down when the frontend dies");

    // The durability half of the ruling: the log survives the death, the
    // interrupted roundtrip NEVER landed (roundtrips commit atomically —
    // the assistant and its results exist together or not at all), and
    // the `aborted` side record is the whole trace.
    let path = handle.info().session_path.clone();
    let records = crate::tests::load_records(std::path::Path::new(&path));
    use crate::entry::SideKind;
    assert!(records.iter().any(|record| matches!(
        record,
        crate::entry::FileRecord::Side(crate::entry::SideRecord {
            kind: SideKind::Aborted,
            ..
        })
    )));
    assert!(
        matches!(
            records.last(),
            Some(crate::entry::FileRecord::Side(crate::entry::SideRecord {
                kind: SideKind::Aborted,
                ..
            }))
        ),
        "the aborted marker is the durable tail — nothing partial landed"
    );
    let (resumed, _report) = Factory::new(vec![text_turn("recovered")])
        .into_builder(store.clone())
        .resume(std::path::Path::new(&path), "C:/w")
        .expect("the log reopens after the death");
    let _ = resumed;
    std::fs::remove_dir_all(store.dir()).ok();
}

#[tokio::test]
async fn abort_with_a_card_open_closes_the_question_totally() {
    let store = temp_store("permit-abort");
    let session = Factory::new(vec![tool_turn("t1", "bash"), text_turn("unreachable")])
        .into_builder(store.clone())
        .dynamic_tool(gated_tool())
        .hooks(gated_gate())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        crate::tests::plain_data(),
    );
    let link = handle.command_link();

    handle.message(handle.info().session_id.as_str(), "run it");
    let mut frames = Vec::new();
    let mut stale_id = None;
    while let Some(frame) = handle.next_event().await {
        if let SessionEvent::InteractionRequest { id, .. } = &frame.event {
            stale_id = Some(id.clone());
            // Abort with the card open: the question dies with the run.
            link.send(SessionCommand::Abort {
                session: handle.info().session_id.clone(),
            });
        }
        if matches!(frame.event, SessionEvent::RunAborted { .. }) {
            // The racing answer, while the host still lives: the id is
            // dead by the terminal, so the hub logs and drops it —
            // nothing hangs, nothing errors. Sent before the close so
            // it genuinely reaches the handler.
            if let Some(id) = &stale_id {
                link.send(SessionCommand::InteractionResponse {
                    session: Some(handle.info().session_id.clone()),
                    id: id.clone(),
                    payload: json!({"selected": ["Allow"]}),
                });
            }
            handle.close_commands();
        }
        frames.push(frame);
    }

    assert!(
        frames
            .iter()
            .any(|f| matches!(f.event, SessionEvent::RunAborted { .. })),
        "abort preempts the parked permission wait"
    );
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f.event, SessionEvent::Notice { .. })),
        "the racing answer is a total no-op — no error frame for it"
    );
    std::fs::remove_dir_all(store.dir()).ok();
}

/// FRONTEND.md §8: concurrent chains may hold several open requests at
/// once, answered in any order. One turn with two gated calls under
/// `TOOL_CONCURRENCY` opens two cards; answering the second one first
/// still runs both and the run finishes normally.
#[tokio::test]
async fn two_open_cards_answered_in_reverse_order_both_run() {
    let store = temp_store("permit-multi");
    // One turn emitting two bash calls, then a closing text turn.
    let turn = vec![
        MockStreamEvent::tool_call("c1", "bash", json!({"command": "echo one"})),
        MockStreamEvent::tool_call("c2", "bash", json!({"command": "echo two"})),
        MockStreamEvent::final_response(Usage::default()),
    ];
    let session = Factory::new(vec![turn, text_turn("both ran")])
        .into_builder(store.clone())
        .dynamic_tool(gated_tool())
        .hooks(gated_gate())
        .create("C:/w")
        .expect("session");
    let mut handle = SessionHost::spawn(
        session,
        Vec::new(),
        plain_wiring(&store),
        crate::tests::plain_data(),
    );
    let link = handle.command_link();

    let session = handle.info().session_id.clone();
    handle.message(&session, "go");
    let mut frames = Vec::new();
    let mut open: Vec<String> = Vec::new();
    while let Some(frame) = handle.next_event().await {
        if let SessionEvent::InteractionRequest { id, .. } = &frame.event {
            open.push(id.clone());
        }
        // Once both cards are standing, answer them in reverse order —
        // the contract allows any order.
        if open.len() == 2 {
            for id in open.iter().rev() {
                link.send(SessionCommand::InteractionResponse {
                    session: Some(session.clone()),
                    id: id.clone(),
                    payload: json!({"selected": ["Allow"]}),
                });
            }
            open.clear();
        }
        if matches!(
            frame.event,
            SessionEvent::RunFinished { .. }
                | SessionEvent::RunAborted { .. }
                | SessionEvent::RunFailed { .. }
        ) {
            handle.close_commands();
        }
        frames.push(frame);
    }

    assert_eq!(interaction_count(&frames), 2, "both gated calls asked");
    let gated_results = frames
        .iter()
        .filter(|f| matches!(&f.event, SessionEvent::ToolResult { name, .. } if name == "bash"))
        .count();
    assert_eq!(gated_results, 2, "both calls ran despite reverse answering");
    assert_eq!(finished_outputs(&frames), vec!["both ran"]);
    std::fs::remove_dir_all(store.dir()).ok();
}
