//! The host-service capability extension envelopes dispatch to:
//! `model_prompt` — one bare, capped completion billed to the session
//! under the calling extension's name — and `authorize_modifications`
//! (extension protocol v7) — per-path verdicts from the composition's
//! existing write-path policy.
//!
//! One capability per run, inserted into the tool context beside the
//! hub capability (hooks and tools see one set); the binary's proxies
//! and hook forwarders lift it onto every pipe call, and the
//! supervisor's pending table holds it while the call runs. The
//! selection is the run's snapshot — a mid-run model switch reaches
//! the next run's requests, like every other per-open snapshot.
//!
//! `model_prompt` is a BARE completion: no session preamble, no
//! tools, no history — its own standalone conversation, so nothing
//! it does can touch the session's context or its prompt cache
//! identity (it gets its own cache key, the subagent ruling applied
//! to extensions: a divergent suffix on the session's route buys
//! nothing and concentrates misses).
//!
//! Modification authorization resolves relative paths against the
//! session cwd and returns one decision per input in order. Static
//! allow/deny comes straight from the injected resolver. The ask subset
//! uses `native:tree_select` when an approval channel exists, with all
//! ask paths initially selected. Without one, `ask` resolves to deny
//! with an explicit reason; no raw ask crosses the service boundary.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::StreamExt as _;
use futures::future::BoxFuture;
use tabit_config::TabitConfig;
use tabit_engine::agent::{Agent, MultiTurnStreamItem};
use tabit_engine::streaming::StreamingPrompt as _;
use tabit_engine::tool::interaction::{InteractionOutcome, UserInteraction};
use tabit_engine::tool::services::{
    ChangeSetDecision, ChangeSetEntry, HostServices, ModelPromptOk, ModelPromptRequest,
    ModificationDecision, ServiceUsage, WritePolicy, WritePolicyResolver,
};
use tabit_protocol::ModelSelection;
use tabit_protocol::templates::{
    DisplayBlock, SelectAnswer, SelectOneCard, SelectOption, TreeSelectAnswer, ui,
};
use tabit_providers::completion::Usage;

use crate::session::ModelFactory;
use crate::session::assemble::build_agent;
use crate::stats::UsageLedger;

/// The hard output cap for extension completions (a dial): they are
/// short by design — titles, summaries, classifications — and a
/// runaway one must not burn the session's budget. Callers may ask
/// lower; nobody asks higher.
const MODEL_PROMPT_MAX_TOKENS: u64 = 4096;

/// The per-run capability: the host-service surface extension
/// envelopes dispatch to. (The interaction hub once rode here for
/// the ask verb; asks are grammar emissions now, and the hub reaches
/// extensions no other way.)
pub struct ExtensionServices {
    model_factory: ModelFactory,
    config: Arc<TabitConfig>,
    /// The fallback selection for a `model_prompt` that names no
    /// model — `None` when the session itself is selection-less (a
    /// run open guarantees one, so `None` only reaches a directly
    /// constructed capability; the failure is then a graceful,
    /// named error at the call, not a crash).
    selection: Option<ModelSelection>,
    /// The session's live ledger — shared with the session itself, so
    /// extension spend is part of the session's totals the moment it
    /// happens. Not persisted (no log entry carries it): a reload
    /// counts the turns' usage, not the extensions' — recorded as a
    /// v1 gap.
    ledger: Arc<Mutex<UsageLedger>>,
    /// The composition's write-path policy. `None` is possible only for
    /// manually assembled embedders; tabit-app always installs either
    /// its built-in policy or the explicit disabled-gate allow-all.
    write_policy: Option<Arc<dyn WritePolicyResolver>>,
    /// The base for relative modification paths, matching direct tools.
    cwd: PathBuf,
    /// The approval channel for ask paths. Absence denies asks, matching
    /// the built-in gate's headless behavior.
    interaction: Option<Arc<dyn UserInteraction>>,
}

impl ExtensionServices {
    pub fn new(
        model_factory: ModelFactory,
        config: Arc<TabitConfig>,
        selection: impl Into<Option<ModelSelection>>,
        ledger: Arc<Mutex<UsageLedger>>,
        write_policy: Option<Arc<dyn WritePolicyResolver>>,
        cwd: PathBuf,
    ) -> Self {
        Self {
            model_factory,
            config,
            selection: selection.into(),
            ledger,
            write_policy,
            cwd,
            interaction: None,
        }
    }

    /// Attach the session's approval channel without changing the model or
    /// policy construction surface used by embedders and tests.
    pub fn with_interaction(mut self, interaction: Option<Arc<dyn UserInteraction>>) -> Self {
        self.interaction = interaction;
        self
    }
}

impl HostServices for ExtensionServices {
    fn model_prompt(
        &self,
        caller: &str,
        request: ModelPromptRequest,
    ) -> BoxFuture<'static, Result<ModelPromptOk, String>> {
        let factory = self.model_factory.clone();
        let config = self.config.clone();
        let fallback_selection = self.selection.clone();
        let ledger = self.ledger.clone();
        let caller = caller.to_string();
        Box::pin(async move {
            let selection = match &request.model {
                Some(reference) => match config.resolve_model_ref(reference) {
                    Ok((provider, model)) => ModelSelection::new(provider, model),
                    Err(message) => {
                        return Err(format!("model reference `{reference}`: {message}"));
                    }
                },
                None => match fallback_selection {
                    Some(selection) => selection,
                    None => {
                        return Err(
                            "no model selected — pass `model` in the request, or select one \
                             with the `model` command"
                                .to_string(),
                        );
                    }
                },
            };
            // The extension's own cache route (clamped like every
            // cache key): its prompts share nothing with the
            // session's prefix.
            let cache_key: String = format!("ext-{caller}").chars().take(64).collect();
            let max_tokens = request
                .max_tokens
                .unwrap_or(MODEL_PROMPT_MAX_TOKENS)
                .min(MODEL_PROMPT_MAX_TOKENS);
            let agent: Agent = build_agent(
                &factory,
                &config,
                &selection,
                &cache_key,
                None,
                &[],
                Some(max_tokens),
            )
            .map_err(|error| error.to_string())?;
            // The bare completion: one turn, no tools, its own
            // conversation; collect the final response only.
            let mut stream = agent.stream_prompt(request.prompt).max_turns(1).await;
            let mut text = String::new();
            let mut usage = Usage::default();
            while let Some(item) = stream.next().await {
                match item {
                    Ok(MultiTurnStreamItem::FinalResponse(response)) => {
                        text = response.output;
                        usage = response.usage;
                    }
                    Ok(_) => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            if text.is_empty() && usage.total_tokens == 0 {
                return Err("the completion ended without a response".to_string());
            }
            // Bill: the serving model's row, plus the extension's own
            // tally — spend is visible and attributed. Dollars are the
            // invoice fact (stamped now, never re-derived).
            let cost = crate::model::turn_cost(&config, &selection, &usage);
            tabit_log::lock::lock(&ledger).add_extension(
                &caller,
                &selection.provider,
                &selection.model,
                selection.thinking_level.as_deref(),
                usage,
                cost,
            );
            Ok(ModelPromptOk {
                text,
                usage: ServiceUsage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    total_tokens: usage.total_tokens,
                },
            })
        })
    }

    fn authorize_modifications(
        &self,
        caller: &str,
        paths: Vec<String>,
    ) -> BoxFuture<'static, Result<Vec<ModificationDecision>, String>> {
        let resolver = self.write_policy.clone();
        let cwd = self.cwd.clone();
        let interaction = self.interaction.clone();
        let caller = caller.to_string();
        Box::pin(async move {
            if paths.is_empty() {
                return Ok(Vec::new());
            }
            if paths.iter().any(|path| path.is_empty()) {
                return Err("modification paths must not be empty".to_string());
            }
            let Some(resolver) = resolver else {
                return Err("no write policy resolver is attached to this session".to_string());
            };

            let mut allowed = 0;
            let mut denied = 0;
            let mut decisions = Vec::with_capacity(paths.len());
            let mut ask_paths = Vec::new();
            for (index, path) in paths.into_iter().enumerate() {
                let path = Path::new(&path);
                let resolved = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    cwd.join(path)
                };
                let resolved = resolved.to_string_lossy().into_owned();
                let check = resolver.check_write(&resolved);
                match check.policy {
                    WritePolicy::Allow => {
                        allowed += 1;
                        decisions.push(ModificationDecision::Allow);
                    }
                    WritePolicy::Ask => {
                        let reason = check.reason;
                        let no_ui_reason = match &reason {
                            Some(reason) => {
                                format!("{reason} (batch approval is not available)")
                            }
                            None => {
                                "modification requires approval; batch approval is not available"
                                    .to_string()
                            }
                        };
                        ask_paths.push((index, resolved, reason));
                        decisions.push(ModificationDecision::Deny {
                            reason: Some(no_ui_reason),
                        });
                    }
                    WritePolicy::Deny => {
                        denied += 1;
                        decisions.push(ModificationDecision::Deny {
                            reason: check.reason,
                        });
                    }
                }
            }

            if !ask_paths.is_empty()
                && let Some(interaction) = interaction
            {
                let card_paths: Vec<(usize, String)> = ask_paths
                    .iter()
                    .map(|(index, path, _)| (*index, path.clone()))
                    .collect();
                let card =
                    crate::modification::approval_card(&caller, allowed, denied, &card_paths);
                let payload = serde_json::to_value(&card)
                    .map_err(|error| format!("cannot serialize approval card: {error}"))?;
                let selected = match interaction.request(ui::TREE_SELECT, payload).await {
                    InteractionOutcome::Answered(answer) => {
                        match serde_json::from_value::<TreeSelectAnswer>(answer) {
                            Ok(answer) => card.expand_selection(&answer.selected).ok(),
                            Err(_) => None,
                        }
                    }
                    InteractionOutcome::Dismissed => None,
                };
                for (index, _, reason) in ask_paths {
                    let approved = selected
                        .as_ref()
                        .is_some_and(|ids| ids.contains(&crate::modification::leaf_id(index)));
                    if let Some(decision) = decisions.get_mut(index) {
                        *decision = if approved {
                            ModificationDecision::Allow
                        } else {
                            ModificationDecision::Deny {
                                reason: Some(match reason {
                                    Some(reason) => format!("{reason} (not approved)"),
                                    None => {
                                        "modification requires approval (not approved)".to_string()
                                    }
                                }),
                            }
                        };
                    }
                }
            }
            Ok(decisions)
        })
    }

    fn authorize_change_set(
        &self,
        caller: &str,
        summary: String,
        entries: Vec<ChangeSetEntry>,
    ) -> BoxFuture<'static, Result<ChangeSetDecision, String>> {
        let resolver = self.write_policy.clone();
        let cwd = self.cwd.clone();
        let interaction = self.interaction.clone();
        let caller = caller.to_string();
        Box::pin(async move {
            if entries.is_empty() {
                return Ok(ChangeSetDecision::Apply { note: None });
            }
            if entries.iter().any(|entry| entry.path.is_empty()) {
                return Err("change-set paths must not be empty".to_string());
            }
            let Some(resolver) = resolver else {
                return Err("no write policy resolver is attached to this session".to_string());
            };

            // Evaluate every path's static policy first: any deny aborts the
            // whole set without prompting (all-or-none).
            let mut display_entries: Vec<(String, String, bool)> =
                Vec::with_capacity(entries.len());
            let mut ask = false;
            for entry in entries {
                let path = Path::new(&entry.path);
                let resolved = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    cwd.join(path)
                };
                let resolved = resolved.to_string_lossy().into_owned();
                let check = resolver.check_write(&resolved);
                match check.policy {
                    WritePolicy::Allow => display_entries.push((entry.path, entry.detail, true)),
                    WritePolicy::Ask => {
                        ask = true;
                        display_entries.push((entry.path, entry.detail, false));
                    }
                    WritePolicy::Deny => {
                        let reason = check.reason.unwrap_or_else(|| {
                            format!("modification denied by policy: {resolved}")
                        });
                        return Ok(ChangeSetDecision::Deny { reason, note: None });
                    }
                }
            }
            if !ask {
                return Ok(ChangeSetDecision::Apply { note: None });
            }
            let Some(interaction) = interaction else {
                return Ok(ChangeSetDecision::Deny {
                    reason: "modification approval requires an interactive frontend".to_string(),
                    note: None,
                });
            };
            let (roots, collapsed) = crate::modification::change_set_display(&display_entries);
            let card = SelectOneCard {
                title: format!("Apply {caller} changes?"),
                body: summary,
                options: vec![SelectOption::new("Apply"), SelectOption::new("Deny")],
                free_text: true,
                display: Some(DisplayBlock::Tree { roots, collapsed }),
            };
            let payload = serde_json::to_value(card)
                .map_err(|error| format!("cannot serialize approval card: {error}"))?;
            let outcome = interaction.request(ui::SELECT_ONE, payload).await;
            match outcome {
                InteractionOutcome::Dismissed => Ok(ChangeSetDecision::Deny {
                    reason: "modification approval was dismissed".to_string(),
                    note: None,
                }),
                InteractionOutcome::Answered(answer) => {
                    let Ok(answer) = serde_json::from_value::<SelectAnswer>(answer) else {
                        return Ok(ChangeSetDecision::Deny {
                            reason: "malformed approval answer".to_string(),
                            note: None,
                        });
                    };
                    let note = answer.text.filter(|text| !text.is_empty());
                    if matches!(answer.selected.as_slice(), [only] if only == "Apply") {
                        Ok(ChangeSetDecision::Apply { note })
                    } else {
                        Ok(ChangeSetDecision::Deny {
                            reason: "changes were not approved".to_string(),
                            note,
                        })
                    }
                }
            }
        })
    }
}

#[cfg(test)]
#[path = "services_tests.rs"]
mod tests;
