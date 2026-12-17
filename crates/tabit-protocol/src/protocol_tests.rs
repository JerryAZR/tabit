use super::*;

fn round_trip<T>(value: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let json = serde_json::to_string(value).expect("serialize");
    serde_json::from_str(&json).expect("parse")
}

#[test]
fn commands_round_trip_with_snake_case_tags() {
    let commands = vec![
        SessionCommand::Message {
            session: "0197".to_string(),
            text: "hello".to_string(),
            origin: MessageOrigin::Human,
        },
        SessionCommand::Abort {
            session: "0197".to_string(),
        },
        SessionCommand::InteractionResponse {
            session: Some("0197".to_string()),
            id: "0197-ask".to_string(),
            payload: serde_json::json!({
                "option": "Deny",
                "text": "never delete build dirs"
            }),
        },
        SessionCommand::InteractionResponse {
            session: Some("0197".to_string()),
            id: "0198-ask".to_string(),
            payload: serde_json::json!({"text": "use python"}),
        },
        SessionCommand::NewSession,
        SessionCommand::OpenSession {
            id: "0196".to_string(),
        },
        SessionCommand::Checkout {
            session: "0195".to_string(),
            entry_id: "0197".to_string(),
        },
        SessionCommand::Model {
            session: "0197".to_string(),
            provider: "p".to_string(),
            model: "m".to_string(),
            thinking_level: None,
        },
        SessionCommand::Model {
            session: "0197".to_string(),
            provider: "p".to_string(),
            model: "m".to_string(),
            thinking_level: Some("high".to_string()),
        },
        SessionCommand::Login {
            provider: "anthropic".to_string(),
            api_key: ApiKey("sk-ant-test".to_string()),
        },
        SessionCommand::Logout {
            provider: "anthropic".to_string(),
        },
    ];
    for command in &commands {
        assert_eq!(&round_trip(command), command);
    }
    assert_eq!(
        serde_json::to_string(&SessionCommand::Abort {
            session: "s1".to_string()
        })
        .expect("serialize"),
        r#"{"type":"abort","session":"s1"}"#
    );
    assert_eq!(
        serde_json::to_string(&SessionCommand::Message {
            session: "s1".to_string(),
            text: "hi".to_string(),
            origin: MessageOrigin::Human,
        })
        .expect("serialize"),
        r#"{"type":"message","session":"s1","text":"hi","origin":"human"}"#
    );
    assert_eq!(
        serde_json::to_string(&SessionCommand::NewSession).expect("serialize"),
        r#"{"type":"new_session"}"#
    );
    assert_eq!(
        serde_json::to_string(&SessionCommand::OpenSession {
            id: "s2".to_string()
        })
        .expect("serialize"),
        r#"{"type":"open_session","id":"s2"}"#
    );
    assert_eq!(
        serde_json::to_string(&SessionCommand::Checkout {
            session: "s1".to_string(),
            entry_id: "e9".to_string()
        })
        .expect("serialize"),
        r#"{"type":"checkout","session":"s1","entry_id":"e9"}"#
    );
    assert_eq!(
        serde_json::to_string(&SessionCommand::Model {
            session: "s1".to_string(),
            provider: "p".to_string(),
            model: "m".to_string(),
            thinking_level: Some("high".to_string()),
        })
        .expect("serialize"),
        r#"{"type":"model","session":"s1","provider":"p","model":"m","thinking_level":"high"}"#
    );
    // An absent thinking level is None (the `#[serde(default)]` door).
    assert_eq!(
        serde_json::from_str::<SessionCommand>(
            r#"{"type":"model","session":"s1","provider":"p","model":"m"}"#
        )
        .expect("deserialize"),
        SessionCommand::Model {
            session: "s1".to_string(),
            provider: "p".to_string(),
            model: "m".to_string(),
            thinking_level: None,
        }
    );
    assert_eq!(
        serde_json::to_string(&SessionCommand::InteractionResponse {
            session: Some("s1".to_string()),
            id: "0197".to_string(),
            payload: serde_json::json!({"option": "Deny"}),
        })
        .expect("serialize"),
        r#"{"type":"interaction_response","session":"s1","id":"0197","payload":{"option":"Deny"}}"#
    );
}

#[test]
fn event_frames_serialize_flat_with_the_stream_beside_the_tag() {
    let frame = EventFrame {
        origin: None,
        ttl: None,
        stream: Some(StreamId::new("0197-session")),
        event: SessionEvent::TextDelta {
            turn_id: "t1".to_string(),
            text: "He".to_string(),
        },
    };
    let json = serde_json::to_string(&frame).expect("serialize");
    assert_eq!(
        json,
        r#"{"stream":"0197-session","type":"text_delta","turn_id":"t1","text":"He"}"#
    );
    assert_eq!(round_trip(&frame), frame);
}

#[test]
fn backend_level_lines_parse_as_events_with_no_stream() {
    // The optional-stream ruling on the wire: a backend notice
    // carries no faked stamp, and the untagged ServerFrame still
    // resolves it to the event variant (a GUI-side regression once
    // left this shape unparsed-looking; the parse was always fine,
    // the stamp was not).
    let line = r#"{"type":"notice","id":"session.command","level":"warn","text":"no session with id `019a`"}"#;
    match serde_json::from_str::<ServerFrame>(line).expect("the unstamped line parses") {
        ServerFrame::Event(frame) => {
            assert_eq!(frame.stream, None);
            assert!(
                matches!(frame.event, SessionEvent::Notice { ref text, .. } if text.contains("019a"))
            );
        }
        other => panic!("the event variant, got {other:?}"),
    }
}

#[test]
fn checked_out_carries_its_suffix_seam_as_an_explicit_null() {
    // `base_id` stays on the wire even in full-re-render mode (null):
    // the reserved suffix upgrade flips it to Some without a shape
    // change the day a measured problem wants it.
    let frame = EventFrame {
        origin: None,
        ttl: None,
        stream: Some(StreamId::new("s1")),
        event: SessionEvent::CheckedOut {
            entry_id: "e9".to_string(),
            base_id: None,
        },
    };
    let json = serde_json::to_string(&frame).expect("serialize");
    assert_eq!(
        json,
        r#"{"stream":"s1","type":"checked_out","entry_id":"e9","base_id":null}"#
    );
    assert_eq!(round_trip(&frame), frame);
    // The suffix mode's future shape parses today.
    assert_eq!(
        serde_json::from_str::<EventFrame>(
            r#"{"stream":"s1","type":"checked_out","entry_id":"e9","base_id":"e3"}"#
        )
        .expect("suffix shape"),
        EventFrame {
            origin: None,
            ttl: None,
            stream: Some(StreamId::new("s1")),
            event: SessionEvent::CheckedOut {
                entry_id: "e9".to_string(),
                base_id: Some("e3".to_string()),
            },
        }
    );
}

#[test]
fn sampled_event_variants_survive_the_frame_envelope() {
    let frames = vec![
        EventFrame {
            origin: None,
            ttl: None,
            stream: Some(StreamId::new("s1")),
            event: SessionEvent::UserMessage {
                text: "hi".to_string(),
                entry_id: "e0".to_string(),
                expanded: None,
            },
        },
        EventFrame {
            origin: None,
            ttl: None,
            stream: Some(StreamId::new("s1")),
            event: SessionEvent::TurnStarted {
                id: "t1".to_string(),
                started_at_ms: 1_000,
            },
        },
        EventFrame {
            origin: None,
            ttl: None,
            stream: Some(StreamId::new("s1")),
            event: SessionEvent::ToolCall {
                turn_id: "t1".to_string(),
                name: "echo".to_string(),
                call_id: "c1".to_string(),
                internal_call_id: "i1".to_string(),
                arguments: None,
            },
        },
        EventFrame {
            origin: None,
            ttl: None,
            stream: Some(StreamId::new("s1")),
            event: SessionEvent::TurnCommitted {
                id: "t1".to_string(),
                completed_at_ms: 2_000,
            },
        },
        EventFrame {
            origin: None,
            ttl: None,
            stream: Some(StreamId::new("s1")),
            event: SessionEvent::ToolResult {
                turn_id: "t1".to_string(),
                entry_id: "e1".to_string(),
                name: "echo".to_string(),
                internal_call_id: "i1".to_string(),
                content: String::new(),
                status: crate::ToolResultStatus::Success,
                details: None,
            },
        },
        EventFrame {
            origin: None,
            ttl: None,
            stream: Some(StreamId::new("s1")),
            event: SessionEvent::RunFinished {
                output: "done".to_string(),
                durable: true,
                started_at_ms: 1_000,
                completed_at_ms: 9_000,
            },
        },
        EventFrame {
            origin: None,
            ttl: None,
            stream: Some(StreamId::new("s1")),
            event: SessionEvent::RunFailed {
                message: "boom".to_string(),
                kind: crate::RunFailedKind::PROVIDER.to_string(),
                started_at_ms: 1_000,
                completed_at_ms: 9_000,
            },
        },
        EventFrame {
            origin: None,
            ttl: None,
            stream: Some(StreamId::new("s1")),
            event: SessionEvent::RunAborted {
                output: "partial".to_string(),
                started_at_ms: 1_000,
                completed_at_ms: 9_000,
            },
        },
        EventFrame {
            origin: None,
            ttl: None,
            stream: Some(StreamId::new("s1")),
            event: SessionEvent::CheckedOut {
                entry_id: "0197".to_string(),
                base_id: None,
            },
        },
        EventFrame {
            origin: None,
            ttl: None,
            stream: Some(StreamId::new("s1")),
            event: SessionEvent::InteractionRequest {
                id: "0199".to_string(),
                ui_type: crate::templates::ui::SELECT_ONE.to_string(),
                payload: serde_json::to_value(crate::templates::SelectOneCard {
                    title: "Run command?".to_string(),
                    body: "rm -rf target".to_string(),
                    options: vec![
                        crate::templates::SelectOption::new("Allow"),
                        crate::templates::SelectOption {
                            label: "Always allow".to_string(),
                            description: Some("for this session".to_string()),
                        },
                        crate::templates::SelectOption::new("Deny"),
                    ],
                    free_text: true,
                    display: None,
                })
                .expect("payload"),
            },
        },
    ];
    for frame in &frames {
        assert_eq!(&round_trip(frame), frame);
    }
}

#[test]
fn message_origin_is_required_and_uses_snake_case() {
    for (origin, wire) in [
        (MessageOrigin::Human, "human"),
        (MessageOrigin::Agent, "agent"),
        (MessageOrigin::SystemReminder, "system_reminder"),
    ] {
        let line = format!(r#"{{"type":"message","session":"s1","text":"hi","origin":"{wire}"}}"#);
        let command: SessionCommand = serde_json::from_str(&line).expect("origin parses");
        assert_eq!(
            command,
            SessionCommand::Message {
                session: "s1".to_string(),
                text: "hi".to_string(),
                origin,
            }
        );
        assert_eq!(serde_json::to_string(&command).expect("serialize"), line);
    }

    assert!(
        serde_json::from_str::<SessionCommand>(r#"{"type":"message","session":"s1","text":"hi"}"#)
            .is_err(),
        "a missing origin must not acquire a compatibility default"
    );
}

#[test]
fn client_lines_are_bare_commands() {
    // v19: the handshake died with the report model — a client line
    // IS a command, from the spawner's very first line onward.
    let command: SessionCommand =
        serde_json::from_str(r#"{"type":"message","session":"s1","text":"hi","origin":"human"}"#)
            .expect("command");
    assert_eq!(
        command,
        SessionCommand::Message {
            session: "s1".to_string(),
            text: "hi".to_string(),
            origin: MessageOrigin::Human,
        }
    );
    let open: SessionCommand =
        serde_json::from_str(r#"{"type":"open_session","id":"s2"}"#).expect("open");
    assert_eq!(
        open,
        SessionCommand::OpenSession {
            id: "s2".to_string()
        }
    );
    assert!(serde_json::from_str::<SessionCommand>("not json at all").is_err());
}

#[test]
fn server_control_frames_round_trip_and_stay_distinct_from_events() {
    let report = ServerControlFrame::Report {
        protocol_version: PROTOCOL_VERSION,
    };
    assert_eq!(round_trip(&report), report);

    let error = ServerControlFrame::ProtocolError {
        message: "unparseable line".to_string(),
    };
    assert_eq!(round_trip(&error), error);

    // v26: the catalog channel's transient boot frame.
    let checking = ServerControlFrame::CatalogStatus {
        state: crate::CatalogState::Checking,
    };
    assert_eq!(round_trip(&checking), checking);
    assert_eq!(
        serde_json::to_string(&checking).expect("serialize"),
        r#"{"type":"catalog_status","state":"checking"}"#
    );

    // The umbrella parses either kind of server line.
    let line = serde_json::to_string(&error).expect("serialize");
    let frame: ServerFrame = serde_json::from_str(&line).expect("umbrella");
    assert_eq!(frame, ServerFrame::Control(error));

    let event_line = serde_json::to_string(&EventFrame {
        origin: None,
        ttl: None,
        stream: Some(StreamId::new("s1")),
        event: SessionEvent::RunFailed {
            message: "boom".to_string(),
            kind: crate::RunFailedKind::PROVIDER.to_string(),
            started_at_ms: 1_000,
            completed_at_ms: 9_000,
        },
    })
    .expect("serialize");
    let frame: ServerFrame = serde_json::from_str(&event_line).expect("umbrella");
    // `run_failed` is an event, not a protocol error, despite both
    // carrying a `message` field.
    assert!(matches!(frame, ServerFrame::Event(_)));
}

#[test]
fn stream_ids_are_the_session_ids() {
    let stream = StreamId::new("0197-session");
    assert_eq!(stream.as_str(), "0197-session");
    assert_eq!(stream, StreamId::new("0197-session"));
    assert_ne!(stream, StreamId::new("0196-other"));
}

#[test]
fn the_compaction_bracket_and_command_round_trip() {
    // The command: session id plus reserved directives (absent by
    // default on the wire).
    let command: SessionCommand =
        serde_json::from_str(r#"{"type":"compact","session":"s1"}"#).expect("parse");
    assert_eq!(
        round_trip(&command),
        SessionCommand::Compact {
            session: "s1".to_string(),
            directives: None,
        }
    );
    let with_directives: SessionCommand =
        serde_json::from_str(r#"{"type":"compact","session":"s1","directives":"focus on task X"}"#)
            .expect("parse");
    assert_eq!(
        round_trip(&with_directives),
        SessionCommand::Compact {
            session: "s1".to_string(),
            directives: Some("focus on task X".to_string()),
        }
    );

    // The compaction envelope (v15): begin, positional deltas, a step
    // per committed pass (the entry id, the fresh report, the recorded
    // dollars), retried discards, the end's final length, and the
    // invocation-level failure.
    assert_eq!(
        round_trip(&SessionEvent::CompactionBegin),
        SessionEvent::CompactionBegin
    );
    assert_eq!(
        round_trip(&SessionEvent::CompactionDelta {
            text: "## Goal".to_string(),
        }),
        SessionEvent::CompactionDelta {
            text: "## Goal".to_string(),
        }
    );
    let step = SessionEvent::CompactionStep {
        id: "c1".to_string(),
        usage: crate::Usage {
            input_tokens: 900,
            output_tokens: 60,
            total_tokens: 960,
            ..crate::Usage::default()
        },
        cost: Some(0.00096),
    };
    assert_eq!(round_trip(&step), step);
    assert_eq!(
        round_trip(&SessionEvent::CompactionRetried),
        SessionEvent::CompactionRetried
    );
    assert_eq!(
        round_trip(&SessionEvent::CompactionEnd { tokens_after: 4321 }),
        SessionEvent::CompactionEnd { tokens_after: 4321 }
    );
    assert_eq!(
        round_trip(&SessionEvent::CompactionFailed {
            message: "cancelled".to_string(),
        }),
        SessionEvent::CompactionFailed {
            message: "cancelled".to_string(),
        }
    );
}

/// Every command's `tag()` is its serde `type` — the routing layer's
/// by-type tables key on the same string the wire carries, so the
/// agreement is pinned, not assumed (the event twin lives in
/// events_tests).
#[test]
fn every_command_tag_agrees_with_the_wire() {
    use serde_json::Value;

    fn tag_of(command: crate::SessionCommand) -> &'static str {
        let line = crate::to_wire_line(&command);
        let value: Value = serde_json::from_str(&line).expect("a command serializes");
        let wire_tag = value["type"].as_str().expect("the type tag").to_string();
        assert_eq!(wire_tag, command.tag(), "the wire tag and tag() disagree");
        command.tag()
    }

    let every = [
        tag_of(crate::SessionCommand::Message {
            session: "s".to_string(),
            text: String::new(),
            origin: MessageOrigin::Human,
        }),
        tag_of(crate::SessionCommand::Abort {
            session: "s".to_string(),
        }),
        tag_of(crate::SessionCommand::Continue {
            session: "s".to_string(),
        }),
        tag_of(crate::SessionCommand::InteractionResponse {
            session: None,
            id: "a-1".to_string(),
            payload: serde_json::json!({}),
        }),
        tag_of(crate::SessionCommand::NewSession),
        tag_of(crate::SessionCommand::OpenSession {
            id: "s".to_string(),
        }),
        tag_of(crate::SessionCommand::Checkout {
            session: "s".to_string(),
            entry_id: "e-1".to_string(),
        }),
        tag_of(crate::SessionCommand::Model {
            session: "s".to_string(),
            provider: "p".to_string(),
            model: "m".to_string(),
            thinking_level: None,
        }),
        tag_of(crate::SessionCommand::Compact {
            session: "s".to_string(),
            directives: None,
        }),
        tag_of(crate::SessionCommand::Login {
            provider: "p".to_string(),
            api_key: crate::ApiKey("k".to_string()),
        }),
        tag_of(crate::SessionCommand::Logout {
            provider: "p".to_string(),
        }),
    ];
    // Eleven commands, eleven distinct tags.
    let mut seen = every.to_vec();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), every.len(), "every command tag is distinct");
}

#[test]
fn the_login_key_is_plain_on_the_wire_and_redacted_in_debug() {
    // The redaction ruling: the key crosses the wire once (a plain
    // string — a hand-rolled frontend writes it) and lands only in
    // auth.toml; Debug — the shape any frame trace would print —
    // never carries it.
    let command = SessionCommand::Login {
        provider: "anthropic".to_string(),
        api_key: ApiKey("sk-ant-SECRET".to_string()),
    };
    assert_eq!(
        serde_json::to_string(&command).expect("serialize"),
        r#"{"type":"login","provider":"anthropic","api_key":"sk-ant-SECRET"}"#
    );
    let debug = format!("{command:?}");
    assert!(
        !debug.contains("sk-ant-SECRET"),
        "Debug redacts the key: {debug}"
    );
    assert!(debug.contains("redacted"), "{debug}");
}
