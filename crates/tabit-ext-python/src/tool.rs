//! The SDK-facing Python tool. The library boundary exposes this one entry
//! point; interpreter, overlay, and change-planning types stay internal.

use std::sync::{Arc, LazyLock};

use serde_json::{Value, json};
use tabit_ext_sdk::{Ctx, Output};
use tabit_protocol::{NoticeLevel, SessionEvent};
use tokio::sync::Mutex;

use crate::{ApplyReport, EXECUTION_MEMORY_BYTES, EffectiveChange, Workspace, execute};

/// Monty's allocator ceiling is process-wide. The permit moves into the
/// blocking task so a cancelled, detached run still serializes the next one.
static EXECUTION_SERIAL: LazyLock<Arc<Mutex<()>>> =
    LazyLock::new(|| Arc::new(Mutex::const_new(())));

/// Execute one tool call. The binary installs Monty's allocator before serving;
/// arming it here keeps the memory budget beside the invocation it bounds.
pub async fn run_python(args: Value, ctx: Ctx) -> Result<Output, String> {
    let code = args
        .get("code")
        .and_then(Value::as_str)
        .ok_or_else(|| "`code` must be a string".to_string())?
        .to_string();
    let workspace = Workspace::new(ctx.cwd()?, tokio::runtime::Handle::current())
        .map_err(|error| format!("cannot stage the workspace: {error}"))?;
    let token = ctx.cancellation_token();
    let permit = tokio::select! {
        biased;
        () = token.cancelled() => return Err("Python execution was cancelled before it started".to_string()),
        permit = EXECUTION_SERIAL.clone().lock_owned() => permit,
    };
    let handle = tokio::runtime::Handle::current();
    let mut execution = tokio::task::spawn_blocking(move || {
        monty_alloc::set_hard_limit(monty_types::memory_limit_with_headroom(
            Some(EXECUTION_MEMORY_BYTES),
            false,
        ))
        .map_err(|error| format!("cannot arm the Monty memory limit: {error}"))?;
        execute(code, workspace, handle).map(|execution| (execution, permit))
    });
    let execution = tokio::select! {
        biased;
        () = token.cancelled() => return Err("Python execution was cancelled; staged changes were discarded".to_string()),
        result = &mut execution => result
            .map_err(|error| format!("Python execution task failed: {error}"))?
            .map_err(|error| format!("Python execution failed; staged changes were discarded: {error}"))?,
    };

    // Keep the owned permit through authorization and application: their
    // buffered change set is still charged to this process-global ceiling.
    let (execution, _permit) = execution;
    let stdout = execution.stdout.clone();
    let stderr = execution.stderr.clone();
    let outcome = execution.outcome.clone();
    let discard_changes = execution.discard_changes;
    let change_set = execution.into_change_set();
    let staged = change_set.changes().to_vec();
    let report = if discard_changes || change_set.is_empty() {
        ApplyReport::default()
    } else {
        let paths = change_set
            .authorization_paths()
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let decisions = ctx.authorize_modifications(paths).await?;
        change_set
            .apply_with_cancellation(decisions, || token.is_cancelled())
            .map_err(|error| format!("cannot apply authorized Python changes: {error}"))?
    };

    if report.cancelled {
        let warning = cancellation_warning(&report);
        ctx.emit(SessionEvent::notice_transient(
            "extension.report",
            NoticeLevel::Warn,
            warning.clone(),
        ));
        return Err(warning);
    }

    Ok(Output::with_details(
        format_report(&outcome, &stdout, &stderr, &report, discard_changes),
        json!({
            "runtime": "Monty 1.7.0 (Python subset)",
            "changes_discarded": discard_changes,
            "application_cancelled": report.cancelled,
            "completed_operations": report.completed_operations,
            "incomplete": report.incomplete.iter().map(change_json).collect::<Vec<_>>(),
            "staged": staged.iter().map(change_json).collect::<Vec<_>>(),
            "outcome": outcome,
            "stdout": stdout,
            "stderr": stderr,
            "applied": report.applied.iter().map(change_json).collect::<Vec<_>>(),
            "denied": report.denied.iter().map(|denied| json!({
                "change": change_json(&denied.change),
                "reason": denied.reason,
            })).collect::<Vec<_>>(),
        }),
    ))
}

fn cancellation_warning(report: &ApplyReport) -> String {
    fn paths(paths: &[std::path::PathBuf]) -> String {
        const SHOWN: usize = 12;
        let mut text = paths
            .iter()
            .take(SHOWN)
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        if paths.len() > SHOWN {
            text.push_str(&format!(", … {} more", paths.len() - SHOWN));
        }
        text
    }
    let mut warning = format!(
        "Python application was cancelled; no further host operations were started. {} operation(s) completed",
        report.completed_operations.len()
    );
    if !report.completed_operations.is_empty() {
        warning.push_str(&format!(" [{}]", paths(&report.completed_operations)));
    }
    if report.incomplete.is_empty() {
        warning.push_str("; all authorized changes completed before cancellation was observed");
    } else {
        warning.push_str(&format!(
            "; {} change(s) were not fully applied",
            report.incomplete.len()
        ));
    }
    if !report.incomplete.is_empty() {
        warning.push_str(&format!(
            " [{}]",
            report
                .incomplete
                .iter()
                .map(change_text)
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    warning.push_str(". Applied operations were not rolled back.");
    warning
}

fn format_report(
    outcome: &str,
    stdout: &str,
    stderr: &str,
    report: &ApplyReport,
    discard_changes: bool,
) -> String {
    let mut text = format!("Monty outcome: {outcome}");
    if !stdout.is_empty() {
        text.push_str("\n\nstdout:\n");
        text.push_str(stdout);
    }
    if !stderr.is_empty() {
        text.push_str("\n\nstderr:\n");
        text.push_str(stderr);
    }
    if discard_changes {
        text.push_str("\n\nStaged changes discarded after an execution limit failure.");
    } else if report.applied.is_empty() && report.denied.is_empty() {
        text.push_str("\n\nNo workspace changes.");
    } else {
        text.push_str(&format!(
            "\n\nWorkspace changes: {} applied, {} denied.",
            report.applied.len(),
            report.denied.len()
        ));
        for change in &report.applied {
            text.push_str("\napplied: ");
            text.push_str(&change_text(change));
        }
        for denied in &report.denied {
            text.push_str("\ndenied: ");
            text.push_str(&change_text(&denied.change));
            if let Some(reason) = &denied.reason {
                text.push_str(" (");
                text.push_str(reason);
                text.push(')');
            }
        }
    }
    text
}

fn change_text(change: &EffectiveChange) -> String {
    match change {
        EffectiveChange::Write { path, kind } => format!("{kind:?} {}", path.display()),
        EffectiveChange::CreateDirectory { path } => format!("mkdir {}", path.display()),
        EffectiveChange::Delete { path, kind } => format!("delete {kind:?} {}", path.display()),
        EffectiveChange::Move { from, to, kind } => {
            format!("move {kind:?} {} -> {}", from.display(), to.display())
        }
    }
}

fn change_json(change: &EffectiveChange) -> Value {
    match change {
        EffectiveChange::Write { path, kind } => json!({
            "operation": "write", "kind": format!("{kind:?}"), "path": path,
        }),
        EffectiveChange::CreateDirectory { path } => json!({
            "operation": "create_directory", "path": path,
        }),
        EffectiveChange::Delete { path, kind } => json!({
            "operation": "delete", "kind": format!("{kind:?}"), "path": path,
        }),
        EffectiveChange::Move { from, to, kind } => json!({
            "operation": "move", "kind": format!("{kind:?}"), "from": from, "to": to,
        }),
    }
}
