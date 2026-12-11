//! The host-service capability's own tests: `model_prompt` against a
//! mock factory — the bare completion, the fail-closed ask without a
//! hub, and the ledger's attribution (the model's row plus the
//! extension's tally, the session's totals carrying both). The
//! per-run insertion and the wire roundtrip are the e2e's surface.
//! `authorize_modifications` covers path resolution, ordered per-path
//! decisions, missing policy, and the no-batch-UI ask denial here.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tabit_config::TabitConfig;
use tabit_engine::agent::ModelHandle;
use tabit_engine::test_utils::{MockCompletionModel, MockStreamEvent};
use tabit_engine::tool::interaction::{InteractionOutcome, UserInteraction};
use tabit_engine::tool::services::{
    HostServices as _, ModelPromptRequest, ModificationDecision, WritePolicy, WritePolicyCheck,
    WritePolicyResolver,
};
use tabit_protocol::ModelSelection;
use tabit_protocol::templates::TreeSelectCard;

use crate::services::ExtensionServices;
use crate::session::ModelFactory;
use crate::stats::UsageLedger;

fn config() -> Arc<TabitConfig> {
    Arc::new(
        TabitConfig::from_toml_str(
            r#"
[providers.mock]
base_url = "http://127.0.0.1:9/v1"
api = "openai-completions"

[[providers.mock.models]]
id = "m"
"#,
            std::path::Path::new("providers.toml"),
        )
        .expect("test config"),
    )
}

fn factory() -> ModelFactory {
    let turns = vec![vec![
        MockStreamEvent::text("a short title"),
        MockStreamEvent::final_response_with_total_tokens(37),
    ]];
    Arc::new(move |_, _, _| {
        Ok(ModelHandle::new(MockCompletionModel::from_stream_turns(
            turns.clone(),
        )))
    })
}

fn prompt(text: &str) -> ModelPromptRequest {
    ModelPromptRequest {
        prompt: text.to_string(),
        model: None,
        max_tokens: None,
    }
}

fn test_cwd() -> PathBuf {
    PathBuf::from("session-test-cwd")
}

#[derive(Default)]
struct StaticWritePolicy {
    paths: std::sync::Mutex<Vec<PathBuf>>,
}

impl WritePolicyResolver for StaticWritePolicy {
    fn check_write(&self, path: &str) -> WritePolicyCheck {
        tabit_log::lock::lock(&self.paths).push(PathBuf::from(path));
        match Path::new(path).file_name().and_then(|name| name.to_str()) {
            Some("allow.txt") => WritePolicyCheck::new(WritePolicy::Allow, None),
            Some("ask.txt") => {
                WritePolicyCheck::new(WritePolicy::Ask, Some("approval is required".to_string()))
            }
            Some("ask-without-reason.txt") => WritePolicyCheck::new(WritePolicy::Ask, None),
            Some("deny.txt") => {
                WritePolicyCheck::new(WritePolicy::Deny, Some("protected by policy".to_string()))
            }
            _ => panic!("unexpected modification path: {path}"),
        }
    }
}

#[tokio::test]
async fn a_model_prompt_completes_bare_and_bills_the_extension() {
    let ledger = Arc::new(std::sync::Mutex::new(UsageLedger::new()));
    let services = ExtensionServices::new(
        factory(),
        config(),
        ModelSelection::new("mock", "m"),
        ledger.clone(),
        None,
        test_cwd(),
    );

    let ok = services
        .model_prompt("autotitle", prompt("title this session"))
        .await
        .expect("the prompt completes");
    assert_eq!(ok.text, "a short title");
    assert_eq!(ok.usage.total_tokens, 37, "the result carries usage");

    // The billing: the model's row, the session's totals, and the
    // extension's own tally — one record, three views.
    let ledger = tabit_log::lock::lock(&ledger).clone();
    assert_eq!(ledger.per_model().len(), 1, "the serving model is billed");
    let extension = ledger
        .extension_usage()
        .get("autotitle")
        .expect("the extension is attributed");
    assert_eq!(extension.total_tokens, ok.usage.total_tokens);
    assert_eq!(ledger.total_usage().total_tokens, ok.usage.total_tokens);
}

#[tokio::test]
async fn a_model_prompt_without_interaction_still_serves_and_asks_dismiss() {
    let services = ExtensionServices::new(
        factory(),
        config(),
        ModelSelection::new("mock", "m"),
        Arc::new(std::sync::Mutex::new(UsageLedger::new())),
        None,
        test_cwd(),
    );
    // (The ask half of this capability is gone with the envelope
    // verb — asks ride the grammar now.) The prompt half serves
    // without an interaction hub.
    services
        .model_prompt("x", prompt("anything"))
        .await
        .expect("the prompt completes without an interaction hub");
}

#[tokio::test]
async fn a_prompt_without_any_selection_is_a_named_error() {
    // The selection-less session's door: no `model` in the request,
    // no fallback on the capability — a graceful, named error (never
    // a crash), and nothing is billed.
    let ledger = Arc::new(std::sync::Mutex::new(UsageLedger::new()));
    let services =
        ExtensionServices::new(factory(), config(), None, ledger.clone(), None, test_cwd());
    let error = services
        .model_prompt("x", prompt("anything"))
        .await
        .expect_err("no selection anywhere");
    assert!(error.contains("no model selected"), "{error}");
    assert!(
        tabit_log::lock::lock(&ledger).total_usage().total_tokens == 0,
        "nothing billed for a prompt that never opened"
    );
}

#[tokio::test]
async fn a_stream_failure_surfaces_as_the_calls_error() {
    // The completion's in-stream error is the prompt's error — no
    // partial text, no billing.
    let failing: crate::session::ModelFactory = Arc::new(|_, _, _| {
        Ok(ModelHandle::new(MockCompletionModel::from_stream_turns(
            vec![vec![
                MockStreamEvent::text("half a"),
                MockStreamEvent::error("the wire broke"),
            ]],
        )))
    });
    let ledger = Arc::new(std::sync::Mutex::new(UsageLedger::new()));
    let services = ExtensionServices::new(
        failing,
        config(),
        ModelSelection::new("mock", "m"),
        ledger.clone(),
        None,
        test_cwd(),
    );
    let error = services
        .model_prompt("x", prompt("anything"))
        .await
        .expect_err("the stream error surfaces");
    assert!(error.contains("the wire broke"), "{error}");
    assert!(
        tabit_log::lock::lock(&ledger).total_usage().total_tokens == 0,
        "nothing billed for a failed completion"
    );
}

#[tokio::test]
async fn a_completion_without_a_response_is_an_error() {
    // The empty-completion guard: the stream closed having produced
    // no text and no usage — an error, not an empty Ok.
    let silent: crate::session::ModelFactory = Arc::new(|_, _, _| {
        Ok(ModelHandle::new(MockCompletionModel::from_stream_turns(
            vec![vec![MockStreamEvent::final_response_with_total_tokens(0)]],
        )))
    });
    let services = ExtensionServices::new(
        silent,
        config(),
        ModelSelection::new("mock", "m"),
        Arc::new(std::sync::Mutex::new(UsageLedger::new())),
        None,
        test_cwd(),
    );
    let error = services
        .model_prompt("x", prompt("anything"))
        .await
        .expect_err("an empty completion is an error");
    assert!(error.contains("without a response"), "{error}");
}

#[tokio::test]
async fn a_bad_model_reference_errors_without_billing() {
    let ledger = Arc::new(std::sync::Mutex::new(UsageLedger::new()));
    let services = ExtensionServices::new(
        factory(),
        config(),
        ModelSelection::new("mock", "m"),
        ledger.clone(),
        None,
        test_cwd(),
    );
    let mut request = prompt("anything");
    request.model = Some("no-such-model".to_string());
    let error = services
        .model_prompt("x", request)
        .await
        .expect_err("the reference does not resolve");
    assert!(error.contains("no-such-model"), "{error}");
    assert!(
        tabit_log::lock::lock(&ledger).total_usage().total_tokens == 0,
        "nothing billed for a failed reference"
    );
}

#[tokio::test]
async fn a_valid_model_override_serves_and_bills_that_models_row() {
    // The middle branch of the resolution match: a resolvable
    // reference overrides the session's fallback, and the ledger
    // bills the override's own row (the None twin pins the fallback
    // and the Err twin the refusal).
    let two = Arc::new(
        TabitConfig::from_toml_str(
            r#"
[providers.mock]
base_url = "http://127.0.0.1:9/v1"
api = "openai-completions"

[[providers.mock.models]]
id = "m"

[[providers.mock.models]]
id = "other"
"#,
            std::path::Path::new("providers.toml"),
        )
        .expect("test config"),
    );
    let ledger = Arc::new(std::sync::Mutex::new(UsageLedger::new()));
    let services = ExtensionServices::new(
        factory(),
        two,
        ModelSelection::new("mock", "m"),
        ledger.clone(),
        None,
        test_cwd(),
    );
    let mut request = prompt("anything");
    request.model = Some("mock/other".to_string());
    let ok = services
        .model_prompt("x", request)
        .await
        .expect("the override resolves and serves");
    assert_eq!(ok.text, "a short title");
    let ledger = tabit_log::lock::lock(&ledger).clone();
    let rows = ledger.per_model();
    assert_eq!(rows.len(), 1, "one row: the override's");
    assert_eq!(
        (rows[0].provider.as_str(), rows[0].model.as_str()),
        ("mock", "other"),
        "billed at the override's row, never the fallback"
    );
}

#[tokio::test]
async fn modification_authorization_resolves_relative_paths_and_preserves_order() {
    let cwd = test_cwd();
    let write_policy = Arc::new(StaticWritePolicy::default());
    let services = ExtensionServices::new(
        factory(),
        config(),
        ModelSelection::new("mock", "m"),
        Arc::new(std::sync::Mutex::new(UsageLedger::new())),
        Some(write_policy.clone()),
        cwd.clone(),
    );

    let decisions = services
        .authorize_modifications(
            "authorizer",
            vec![
                "allow.txt".to_string(),
                "ask.txt".to_string(),
                "deny.txt".to_string(),
            ],
        )
        .await
        .expect("the policy resolves every path");

    assert_eq!(
        decisions,
        vec![
            ModificationDecision::Allow,
            ModificationDecision::Deny {
                reason: Some("approval is required (batch approval is not available)".to_string()),
            },
            ModificationDecision::Deny {
                reason: Some("protected by policy".to_string()),
            },
        ]
    );
    assert_eq!(
        tabit_log::lock::lock(&write_policy.paths).as_slice(),
        &[
            cwd.join("allow.txt"),
            cwd.join("ask.txt"),
            cwd.join("deny.txt"),
        ]
    );
}

#[tokio::test]
async fn ask_denials_explain_that_batch_approval_is_unavailable() {
    let services = ExtensionServices::new(
        factory(),
        config(),
        ModelSelection::new("mock", "m"),
        Arc::new(std::sync::Mutex::new(UsageLedger::new())),
        Some(Arc::new(StaticWritePolicy::default())),
        test_cwd(),
    );

    let decisions = services
        .authorize_modifications(
            "authorizer",
            vec!["ask.txt".to_string(), "ask-without-reason.txt".to_string()],
        )
        .await
        .expect("ask policies become explicit denials");

    assert_eq!(
        decisions,
        vec![
            ModificationDecision::Deny {
                reason: Some("approval is required (batch approval is not available)".to_string()),
            },
            ModificationDecision::Deny {
                reason: Some(
                    "modification requires approval; batch approval is not available".to_string()
                ),
            },
        ]
    );
}

#[tokio::test]
async fn modification_authorization_rejects_an_empty_path() {
    let services = ExtensionServices::new(
        factory(),
        config(),
        ModelSelection::new("mock", "m"),
        Arc::new(std::sync::Mutex::new(UsageLedger::new())),
        None,
        test_cwd(),
    );

    let error = services
        .authorize_modifications("authorizer", vec![String::new()])
        .await
        .expect_err("an empty path is invalid input, not the session cwd");
    assert!(error.contains("paths must not be empty"), "{error}");
}

#[tokio::test]
async fn modification_authorization_without_a_resolver_rejects_nonempty_paths() {
    let services = ExtensionServices::new(
        factory(),
        config(),
        ModelSelection::new("mock", "m"),
        Arc::new(std::sync::Mutex::new(UsageLedger::new())),
        None,
        test_cwd(),
    );

    let error = services
        .authorize_modifications("authorizer", vec!["allow.txt".to_string()])
        .await
        .expect_err("a nonempty batch needs a write policy");
    assert!(error.contains("no write policy resolver"), "{error}");
}

struct ScriptedInteraction {
    answer: serde_json::Value,
    seen: std::sync::Mutex<Option<(String, serde_json::Value)>>,
}

impl UserInteraction for ScriptedInteraction {
    fn request(
        &self,
        ui_type: &str,
        payload: serde_json::Value,
    ) -> futures::future::BoxFuture<'static, InteractionOutcome> {
        *self.seen.lock().expect("interaction lock") = Some((ui_type.to_string(), payload));
        let answer = self.answer.clone();
        Box::pin(async move { InteractionOutcome::Answered(answer) })
    }
}

#[tokio::test]
async fn modification_authorization_uses_tree_selection_for_ask_paths() {
    let interaction = Arc::new(ScriptedInteraction {
        answer: serde_json::json!({"selected": ["m1"]}),
        seen: std::sync::Mutex::new(None),
    });
    let services = ExtensionServices::new(
        factory(),
        config(),
        ModelSelection::new("mock", "m"),
        Arc::new(std::sync::Mutex::new(UsageLedger::new())),
        Some(Arc::new(StaticWritePolicy::default())),
        test_cwd(),
    )
    .with_interaction(Some(interaction.clone()));

    let decisions = services
        .authorize_modifications(
            "authorizer",
            vec![
                "allow.txt".to_string(),
                "ask.txt".to_string(),
                "ask-without-reason.txt".to_string(),
                "deny.txt".to_string(),
            ],
        )
        .await
        .expect("the approval resolves");
    assert_eq!(
        decisions,
        vec![
            ModificationDecision::Allow,
            ModificationDecision::Allow,
            ModificationDecision::Deny {
                reason: Some("modification requires approval (not approved)".to_string()),
            },
            ModificationDecision::Deny {
                reason: Some("protected by policy".to_string()),
            },
        ]
    );

    let (ui_type, payload) = interaction
        .seen
        .lock()
        .expect("interaction lock")
        .clone()
        .expect("one approval card");
    assert_eq!(ui_type, "native:tree_select");
    let card: TreeSelectCard = serde_json::from_value(payload).expect("tree card");
    card.validate().expect("valid card");
    assert!(card.detail.as_deref().is_some_and(|detail| {
        detail.contains("authorizer") && detail.contains("1 allowed and 1 denied")
    }));
    assert!(
        card.expand_selection(&card.selected)
            .expect("initial selection")
            .is_superset(&["m1".to_string(), "m2".to_string()].into_iter().collect())
    );
}

#[tokio::test]
async fn modification_authorization_rejects_a_malformed_tree_answer() {
    let interaction = Arc::new(ScriptedInteraction {
        answer: serde_json::json!({"selected": ["missing"]}),
        seen: std::sync::Mutex::new(None),
    });
    let services = ExtensionServices::new(
        factory(),
        config(),
        ModelSelection::new("mock", "m"),
        Arc::new(std::sync::Mutex::new(UsageLedger::new())),
        Some(Arc::new(StaticWritePolicy::default())),
        test_cwd(),
    )
    .with_interaction(Some(interaction));
    let decisions = services
        .authorize_modifications("authorizer", vec!["ask.txt".to_string()])
        .await
        .expect("a malformed answer denies rather than failing the service");
    assert_eq!(
        decisions,
        vec![ModificationDecision::Deny {
            reason: Some("approval is required (not approved)".to_string()),
        }]
    );
}

#[tokio::test]
async fn modification_authorization_without_a_resolver_allows_an_empty_batch() {
    let services = ExtensionServices::new(
        factory(),
        config(),
        ModelSelection::new("mock", "m"),
        Arc::new(std::sync::Mutex::new(UsageLedger::new())),
        None,
        test_cwd(),
    );

    let decisions = services
        .authorize_modifications("authorizer", Vec::new())
        .await
        .expect("an empty batch needs no write policy");
    assert!(decisions.is_empty());
}
