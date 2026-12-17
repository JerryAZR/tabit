//! The core `python` tool: run a Python-subset script through the sibling
//! `m-python` worker, authorize its staged change set all-or-none, and apply
//! the whole set to the workspace when approved.
//!
//! The worker is a separate killable process: it reads the host filesystem
//! read-only, stages every write in a temp overlay, and publishes the
//! effective final diff as `plan.json`. This tool owns the host side:
//! spawn/kill discipline (the shared process-tree runner), plan validation,
//! the all-or-none authorization request (the host-services capability), and
//! applying the approved plan under the session cwd. The worker binary is
//! resolved once at tool registration; when absent, the assembly does not
//! mount the tool at all.

use std::{
    ffi::OsString,
    fs,
    io::Write as _,
    path::{Component, Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use tabit_derive::rig_tool;
use tabit_engine::tool::services::{ChangeSetDecision, ChangeSetEntry, HostServices};
use tabit_engine::tool::{DynamicTool, ToolContext};
use tabit_providers::tool::{ToolExecutionError, ToolOutput};
use tabit_python_plan::{Action, Change, Kind, Plan};

use crate::{cap_output, dynamic_contextual, run_process, session_cwd};

/// Default seconds a python invocation may run before the worker is killed.
pub const DEFAULT_PYTHON_TIMEOUT_SECS: u64 = 60;

/// The worker binary resolved once at registration: the sibling `m-python`
/// next to the running executable.
static WORKER: OnceLock<Option<PathBuf>> = OnceLock::new();

fn resolve_worker() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let path = dir.join(format!("m-python{}", std::env::consts::EXE_SUFFIX));
    path.is_file().then_some(path)
}

/// The `python` tool, resolved at initialization. The sibling worker must
/// exist; otherwise the tool is not mounted (a broken install registers no
/// tool rather than a tool that fails every call).
pub fn python_tool() -> Option<DynamicTool> {
    WORKER.get_or_init(resolve_worker).as_ref()?;
    Some(dynamic_contextual(Python))
}

fn configured_worker() -> Result<PathBuf, ToolExecutionError> {
    WORKER
        .get()
        .and_then(|worker| worker.clone())
        .ok_or_else(|| {
            ToolExecutionError::other(
                "the `m-python` worker is not available — the tool was not initialized with a worker",
            )
        })
}

/// Run a Python-subset script in the session working directory, staging its
/// filesystem changes and applying them all-or-none after authorization.
/// `mode` is `code` (payload is Python source) or `file` (payload is a script
/// path; relative paths resolve against the session working directory). The
/// script reads anything the host can read (read-only) and writes only under
/// the workspace. No network or subprocesses; unsupported Python features fail
/// clearly. The interpreter times out after 60 seconds unless timeout_secs
/// says otherwise.
#[rig_tool(
    description = "Run a Python-subset script and apply its workspace changes \
                   all-or-none after authorization. `mode` is `code` (payload is \
                   Python source) or `file` (payload is a script path; relative \
                   paths resolve against the session working directory). Reads are \
                   host-wide and read-only; writes are allowed only under the \
                   workspace and are staged, then applied only if authorized. \
                   stdout and stderr are returned separately. No network or \
                   subprocesses; unsupported Python features fail clearly. The \
                   interpreter times out after 60 seconds unless timeout_secs says \
                   otherwise.",
    params(
        mode = "`code` to run inline Python source, or `file` to run a script file",
        payload = "Python source when mode=code, or the script path when mode=file",
        timeout_secs = "Seconds before the interpreter is killed (default 60)"
    )
)]
pub async fn python(
    #[rig(context)] context: &mut ToolContext,
    mode: String,
    payload: String,
    timeout_secs: Option<u64>,
) -> Result<ToolOutput, ToolExecutionError> {
    let worker = configured_worker()?;
    run_python(&worker, context, &mode, &payload, timeout_secs).await
}

enum ChangeOutcome {
    Applied {
        count: usize,
        note: Option<String>,
    },
    Denied {
        reason: String,
        note: Option<String>,
    },
}

async fn run_python(
    worker: &Path,
    context: &mut ToolContext,
    mode: &str,
    payload: &str,
    timeout_secs: Option<u64>,
) -> Result<ToolOutput, ToolExecutionError> {
    let cwd = session_cwd(context)
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| ToolExecutionError::other("cannot resolve a working directory"))?;
    let timeout = Duration::from_secs(timeout_secs.unwrap_or(DEFAULT_PYTHON_TIMEOUT_SECS));
    let script_arg: OsString = match mode {
        "code" => OsString::from(payload),
        "file" => {
            if payload.is_empty() {
                return Err(ToolExecutionError::other(
                    "mode=file requires a script path in payload",
                ));
            }
            let given = Path::new(payload);
            let resolved = if given.is_absolute() {
                given.to_path_buf()
            } else {
                cwd.join(given)
            };
            resolved.into_os_string()
        }
        other => {
            return Err(ToolExecutionError::other(format!(
                "unknown python mode `{other}` — use \"code\" or \"file\""
            )));
        }
    };

    let state = tempfile::Builder::new()
        .prefix("tabit-python-")
        .tempdir()
        .map_err(|error| {
            ToolExecutionError::other(format!("cannot create the python state directory: {error}"))
        })?;
    let mut args: Vec<OsString> = vec![
        OsString::from("--state"),
        state.path().as_os_str().to_owned(),
    ];
    if mode == "code" {
        args.push(OsString::from("-c"));
    }
    args.push(script_arg);

    let output = run_process(
        worker,
        &args,
        Some(cwd.clone()),
        timeout,
        context.get::<tokio_util::sync::CancellationToken>(),
        "python execution",
    )?;

    let code = output.status.code();
    let streams = render_streams(&output.stdout, &output.stderr);
    match code {
        Some(0) | Some(1) => {}
        Some(2) => {
            return Err(with_streams(
                ToolExecutionError::other(
                    "python worker failed during setup or hit an interpreter resource limit; no changes were applied",
                ),
                &streams,
            )
            .with_code("2"));
        }
        Some(65) => {
            return Err(with_streams(
                ToolExecutionError::other(
                    "python worker hit its memory ceiling and was terminated; no changes were applied",
                ),
                &streams,
            )
            .with_code("65"));
        }
        Some(other) => {
            return Err(with_streams(
                ToolExecutionError::other(format!(
                    "python worker exited with status {other}; no changes were applied"
                )),
                &streams,
            )
            .with_code(other.to_string()));
        }
        None => {
            return Err(with_streams(
                ToolExecutionError::other(
                    "python worker terminated abnormally; no changes were applied",
                ),
                &streams,
            ));
        }
    }

    let plan = Plan::load(state.path()).map_err(|error| {
        ToolExecutionError::other(format!(
            "python worker finished without a readable plan: {error}"
        ))
    })?;
    plan.validate().map_err(|error| {
        ToolExecutionError::other(format!("python worker produced an invalid plan: {error}"))
    })?;

    let outcome = if plan.changes.is_empty() {
        Ok(ChangeOutcome::Applied {
            count: 0,
            note: None,
        })
    } else {
        authorize_and_apply(context, &cwd, state.path(), &plan).await
    };

    match outcome {
        Err(error) => {
            let message = if code == Some(1) {
                format!(
                    "python exited with status 1 (uncaught Python exception)\n{}\n{error}",
                    streams
                )
            } else {
                format!("{error}\n{}", streams)
            };
            let message = message.trim_end().to_string();
            let error = cap_message(&message)?;
            let mut execution_error = ToolExecutionError::other(error);
            if code == Some(1) {
                execution_error = execution_error.with_code("1");
            }
            Err(execution_error)
        }
        Ok(ChangeOutcome::Denied { reason, note }) => {
            let mut text = String::new();
            if !streams.is_empty() {
                text.push_str(&streams);
                text.push('\n');
            }
            text.push_str(&format!("python changes were not applied: {reason}"));
            if let Some(note) = note {
                text.push_str(&format!("\nUser note: {note}"));
            }
            if code == Some(1) {
                text.push_str("\npython exited with status 1 (uncaught Python exception)");
            }
            let message = cap_message(text.trim_end())?;
            let mut execution_error = ToolExecutionError::other(message);
            if code == Some(1) {
                execution_error = execution_error.with_code("1");
            }
            Err(execution_error)
        }
        Ok(ChangeOutcome::Applied { count, note }) => {
            let mut text = String::new();
            if !streams.is_empty() {
                text.push_str(&streams);
                text.push('\n');
            }
            if count == 0 {
                if plan.changes.is_empty() {
                    if code == Some(1) {
                        text.push_str("python exited with status 1 (uncaught Python exception)");
                    } else if text.is_empty() {
                        text.push_str("python finished with no output and no changes.");
                    }
                }
            } else {
                text.push_str(&format!(
                    "Applied {count} change{}.",
                    if count == 1 { "" } else { "s" }
                ));
                if let Some(note) = note {
                    text.push_str(&format!("\nUser note: {note}"));
                }
                if code == Some(1) {
                    text.push_str("\npython exited with status 1 (uncaught Python exception)");
                }
            }
            if code == Some(1) {
                let message = cap_message(text.trim_end())?;
                let mut execution_error = ToolExecutionError::other(message);
                execution_error = execution_error.with_code("1");
                return Err(execution_error);
            }
            let (visible, details) = cap_output(text.trim_end(), "python")?;
            tabit_providers::tool::content_parts(visible, details)
        }
    }
}

fn render_streams(stdout: &[u8], stderr: &[u8]) -> String {
    let mut text = String::new();
    if !stdout.is_empty() {
        text.push_str(&String::from_utf8_lossy(stdout));
    }
    if !stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("--- stderr ---\n");
        text.push_str(&String::from_utf8_lossy(stderr));
    }
    text.trim_end().to_string()
}

fn with_streams(mut error: ToolExecutionError, streams: &str) -> ToolExecutionError {
    if streams.is_empty() {
        return error;
    }
    error = ToolExecutionError::other(format!("{error}\n{streams}"));
    error
}

/// Cap a message for the model; truncated messages spill the full text like
/// the shell tool.
fn cap_message(message: &str) -> Result<String, ToolExecutionError> {
    let (visible, _) = cap_output(message, "python")?;
    Ok(visible)
}

async fn authorize_and_apply(
    context: &ToolContext,
    cwd: &Path,
    state: &Path,
    plan: &Plan,
) -> Result<ChangeOutcome, String> {
    let services = context
        .get::<Arc<dyn HostServices>>()
        .cloned()
        .ok_or_else(|| {
            "no authorization service is attached to this session; no changes were applied"
                .to_string()
        })?;
    let entries: Vec<ChangeSetEntry> = plan
        .changes
        .iter()
        .map(|change| ChangeSetEntry {
            path: change.path.clone(),
            detail: change_detail(change).to_string(),
        })
        .collect();
    let summary = change_summary(plan);
    let decision = services
        .authorize_change_set("python", summary, entries)
        .await
        .map_err(|error| format!("cannot authorize python changes: {error}"))?;
    match decision {
        ChangeSetDecision::Deny { reason, note } => Ok(ChangeOutcome::Denied { reason, note }),
        ChangeSetDecision::Apply { note } => {
            let count = apply_plan(cwd, state, plan)?;
            Ok(ChangeOutcome::Applied { count, note })
        }
    }
}

fn change_detail(change: &Change) -> &'static str {
    match change.action {
        Action::Write => "write",
        Action::Mkdir => "mkdir",
        Action::Delete => match change.kind {
            Some(Kind::Directory) => "delete directory",
            _ => "delete",
        },
    }
}

fn change_summary(plan: &Plan) -> String {
    let mut writes = 0usize;
    let mut mkdirs = 0usize;
    let mut deletes = 0usize;
    for change in &plan.changes {
        match change.action {
            Action::Write => writes += 1,
            Action::Mkdir => mkdirs += 1,
            Action::Delete => deletes += 1,
        }
    }
    let plural = |n: usize, word: &str| {
        if n == 1 {
            format!("{n} {word}")
        } else {
            format!("{n} {word}s")
        }
    };
    let mut parts = Vec::new();
    if writes > 0 {
        parts.push(plural(writes, "write"));
    }
    if mkdirs > 0 {
        parts.push(plural(mkdirs, "mkdir"));
    }
    if deletes > 0 {
        parts.push(plural(deletes, "delete"));
    }
    let total = plan.changes.len();
    format!(
        "python staged {total} change{}: {}",
        if total == 1 { "" } else { "s" },
        parts.join(", ")
    )
}

/// Apply the whole plan in plan order (deletes deepest-first, mkdirs
/// shallowest-first, writes sorted). Preflights staged write sources before
/// mutating anything; a mid-apply failure stops and reports how many changes
/// landed (no rollback pretence).
fn apply_plan(cwd: &Path, state: &Path, plan: &Plan) -> Result<usize, String> {
    let upper = state.join("upper");
    for change in &plan.changes {
        if change.action == Action::Write {
            let source = upper.join(&change.path);
            let meta = fs::symlink_metadata(&source).map_err(|error| {
                format!("staged source for `{}` is unreadable: {error}", change.path)
            })?;
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(format!(
                    "staged source for `{}` is not a regular file",
                    change.path
                ));
            }
        }
    }
    let canonical_cwd = fs::canonicalize(cwd)
        .map_err(|error| format!("cannot resolve the workspace {}: {error}", cwd.display()))?;
    let mut applied = 0usize;
    for change in &plan.changes {
        apply_one(cwd, &canonical_cwd, &upper, change).map_err(|error| {
            format!(
                "applied {applied} of {} changes before failing on `{}`: {error}; no rollback was performed",
                plan.changes.len(),
                change.path
            )
        })?;
        applied += 1;
    }
    Ok(applied)
}

fn apply_one(
    cwd: &Path,
    canonical_cwd: &Path,
    upper: &Path,
    change: &Change,
) -> Result<(), String> {
    let rel = Path::new(&change.path);
    let target = validated_target(cwd, canonical_cwd, rel)?;
    match change.action {
        Action::Mkdir => match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => Ok(()),
            Ok(_) => Err("a non-directory already exists at the path".to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = target.parent().unwrap_or(cwd);
                fs::create_dir_all(parent)
                    .map_err(|error| format!("cannot create parent directories: {error}"))?;
                ensure_contained(parent, canonical_cwd)?;
                fs::create_dir(&target)
                    .or_else(|error| {
                        if error.kind() == std::io::ErrorKind::AlreadyExists && target.is_dir() {
                            Ok(())
                        } else {
                            Err(error)
                        }
                    })
                    .map_err(|error| format!("cannot create directory: {error}"))
            }
            Err(error) => Err(format!("cannot inspect the target: {error}")),
        },
        Action::Write => {
            let source = upper.join(rel);
            let bytes = fs::read(&source)
                .map_err(|error| format!("cannot read the staged file: {error}"))?;
            let existing_permissions = match fs::symlink_metadata(&target) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err("refusing to write through a symlink".to_string());
                    }
                    if meta.is_dir() {
                        return Err("the target is a directory".to_string());
                    }
                    Some(meta.permissions())
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(format!("cannot inspect the target: {error}")),
            };
            let parent = target.parent().unwrap_or(cwd);
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create parent directories: {error}"))?;
            ensure_contained(parent, canonical_cwd)?;
            let mut temp = tempfile::NamedTempFile::new_in(parent)
                .map_err(|error| format!("cannot create a temporary file: {error}"))?;
            temp.write_all(&bytes)
                .map_err(|error| format!("cannot write the file: {error}"))?;
            if let Some(permissions) = existing_permissions {
                temp.as_file()
                    .set_permissions(permissions)
                    .map_err(|error| format!("cannot preserve permissions: {error}"))?;
            }
            temp.persist(&target)
                .map_err(|error| format!("cannot replace the file: {}", error.error))?;
            Ok(())
        }
        Action::Delete => {
            let kind = change
                .kind
                .ok_or_else(|| "delete change is missing its kind".to_string())?;
            match fs::symlink_metadata(&target) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(format!("cannot inspect the target: {error}")),
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        // Remove the link itself; never follow it.
                        match fs::remove_file(&target) {
                            Ok(()) => Ok(()),
                            Err(error) => {
                                #[cfg(windows)]
                                if fs::remove_dir(&target).is_ok() {
                                    return Ok(());
                                }
                                Err(format!("cannot remove the link: {error}"))
                            }
                        }
                    } else if meta.is_dir() {
                        if kind != Kind::Directory {
                            return Err("the plan expected a file but the target is a directory"
                                .to_string());
                        }
                        fs::remove_dir_all(&target)
                            .map_err(|error| format!("cannot remove the directory: {error}"))
                    } else {
                        if kind != Kind::File {
                            return Err("the plan expected a directory but the target is a file"
                                .to_string());
                        }
                        fs::remove_file(&target)
                            .map_err(|error| format!("cannot remove the file: {error}"))
                    }
                }
            }
        }
    }
}

/// Resolve a plan path under `cwd`, refusing symlink traversal and any
/// existing ancestor that canonicalizes outside the workspace.
fn validated_target(cwd: &Path, canonical_cwd: &Path, rel: &Path) -> Result<PathBuf, String> {
    if rel.is_absolute() {
        return Err("plan path is absolute".to_string());
    }
    let mut current = cwd.to_path_buf();
    for component in rel.components() {
        match component {
            Component::Normal(part) => current.push(part),
            _ => return Err("plan path is not a normalized relative path".to_string()),
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "refusing to follow symlink `{}`",
                        current.display()
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(format!("cannot inspect `{}`: {error}", current.display())),
        }
    }
    let mut probe = cwd.join(rel);
    loop {
        if fs::symlink_metadata(&probe).is_ok() {
            break;
        }
        let Some(parent) = probe.parent() else {
            break;
        };
        if parent == cwd {
            probe = cwd.to_path_buf();
            break;
        }
        probe = parent.to_path_buf();
    }
    if let Ok(canon) = fs::canonicalize(&probe)
        && !canon.starts_with(canonical_cwd)
    {
        return Err(format!("`{}` escapes the workspace", probe.display()));
    }
    Ok(cwd.join(rel))
}

fn ensure_contained(path: &Path, canonical_cwd: &Path) -> Result<(), String> {
    let canon = fs::canonicalize(path)
        .map_err(|error| format!("cannot resolve `{}`: {error}", path.display()))?;
    if canon.starts_with(canonical_cwd) {
        Ok(())
    } else {
        Err(format!("`{}` is outside the workspace", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::BoxFuture;
    use std::sync::Mutex;
    use tabit_engine::tool::SessionCwd;

    struct FakeServices {
        decision: ChangeSetDecision,
        seen: Mutex<Vec<(String, String, Vec<ChangeSetEntry>)>>,
    }

    impl FakeServices {
        fn new(decision: ChangeSetDecision) -> Self {
            Self {
                decision,
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl HostServices for FakeServices {
        fn model_prompt(
            &self,
            _caller: &str,
            _request: tabit_engine::tool::services::ModelPromptRequest,
        ) -> BoxFuture<'static, Result<tabit_engine::tool::services::ModelPromptOk, String>>
        {
            Box::pin(async { Err("unused".to_string()) })
        }

        fn authorize_modifications(
            &self,
            _caller: &str,
            _paths: Vec<String>,
        ) -> BoxFuture<
            'static,
            Result<Vec<tabit_engine::tool::services::ModificationDecision>, String>,
        > {
            Box::pin(async { Err("unused".to_string()) })
        }

        fn authorize_change_set(
            &self,
            caller: &str,
            summary: String,
            entries: Vec<ChangeSetEntry>,
        ) -> BoxFuture<'static, Result<ChangeSetDecision, String>> {
            self.seen
                .lock()
                .expect("seen lock")
                .push((caller.to_string(), summary, entries));
            let decision = self.decision.clone();
            Box::pin(async move { Ok(decision) })
        }
    }

    fn worker_bin() -> PathBuf {
        let exe = std::env::current_exe().expect("current exe");
        let name = format!("m-python{}", std::env::consts::EXE_SUFFIX);
        exe.ancestors()
            .map(|dir| dir.join(&name))
            .find(|path| path.is_file())
            .unwrap_or_else(|| {
                panic!("workspace binary `{name}` not built — run the workspace gate")
            })
    }

    fn context(cwd: &Path, services: Arc<dyn HostServices>) -> ToolContext {
        let mut ctx = ToolContext::new();
        ctx.insert(SessionCwd(cwd.to_path_buf()));
        ctx.insert(services);
        ctx
    }

    fn output_text(output: ToolOutput) -> String {
        let mut text = String::new();
        for part in output.as_content().iter() {
            if let Some(t) = part.as_text() {
                text.push_str(t);
            }
        }
        text
    }

    #[tokio::test]
    async fn code_mode_authorizes_and_applies_the_plan() {
        let work = tempfile::tempdir().unwrap();
        fs::write(work.path().join("a.txt"), "hello").unwrap();
        let fake = Arc::new(FakeServices::new(ChangeSetDecision::Apply {
            note: Some("ok".to_string()),
        }));
        let services: Arc<dyn HostServices> = fake.clone();
        let mut ctx = context(work.path(), services);
        let output = run_python(
            &worker_bin(),
            &mut ctx,
            "code",
            "from pathlib import Path\nPath('a.txt').write_text('changed')\nPath('b.txt').write_text('new')\nprint('done')\n",
            None,
        )
        .await
        .expect("approved run succeeds");
        let text = output_text(output);
        assert!(text.contains("done"), "{text}");
        assert!(text.contains("Applied 2 changes."), "{text}");
        assert!(text.contains("User note: ok"), "{text}");
        assert_eq!(
            fs::read_to_string(work.path().join("a.txt")).unwrap(),
            "changed"
        );
        assert_eq!(
            fs::read_to_string(work.path().join("b.txt")).unwrap(),
            "new"
        );

        let seen = fake.seen.lock().expect("seen lock");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "python");
        assert!(
            seen[0].1.contains("python staged 2 changes"),
            "{}",
            seen[0].1
        );
        let paths: Vec<&str> = seen[0].2.iter().map(|entry| entry.path.as_str()).collect();
        assert!(
            paths.contains(&"a.txt") && paths.contains(&"b.txt"),
            "{paths:?}"
        );
        assert!(seen[0].2.iter().all(|entry| entry.detail == "write"));
    }

    #[tokio::test]
    async fn denied_change_set_leaves_the_host_untouched() {
        let work = tempfile::tempdir().unwrap();
        fs::write(work.path().join("a.txt"), "hello").unwrap();
        let fake = Arc::new(FakeServices::new(ChangeSetDecision::Deny {
            reason: "too risky".to_string(),
            note: Some("scope it".to_string()),
        }));
        let services: Arc<dyn HostServices> = fake;
        let mut ctx = context(work.path(), services);
        let error = run_python(
            &worker_bin(),
            &mut ctx,
            "code",
            "from pathlib import Path\nPath('a.txt').write_text('changed')\nprint('ran')\n",
            None,
        )
        .await
        .expect_err("denied changes fail the call");
        let message = error.to_string();
        assert!(
            message.contains("changes were not applied: too risky"),
            "{message}"
        );
        assert!(message.contains("User note: scope it"), "{message}");
        assert!(message.contains("ran"), "{message}");
        assert_eq!(
            fs::read_to_string(work.path().join("a.txt")).unwrap(),
            "hello"
        );
    }

    #[tokio::test]
    async fn uncaught_exception_still_authorizes_and_applies_staged_changes() {
        let work = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeServices::new(ChangeSetDecision::Apply { note: None }));
        let services: Arc<dyn HostServices> = fake;
        let mut ctx = context(work.path(), services);
        let error = run_python(
            &worker_bin(),
            &mut ctx,
            "code",
            "from pathlib import Path\nPath('partial.txt').write_text('staged')\nraise ValueError('boom')\n",
            None,
        )
        .await
        .expect_err("an uncaught exception is a failed call");
        assert_eq!(error.code(), Some("1"));
        let message = error.to_string();
        assert!(message.contains("Applied 1 change."), "{message}");
        assert!(message.contains("boom"), "{message}");
        assert_eq!(
            fs::read_to_string(work.path().join("partial.txt")).unwrap(),
            "staged"
        );
    }

    #[tokio::test]
    async fn uncaught_exception_with_no_changes_never_authorizes() {
        let work = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeServices::new(ChangeSetDecision::Apply { note: None }));
        let services: Arc<dyn HostServices> = fake.clone();
        let mut ctx = context(work.path(), services);
        let error = run_python(
            &worker_bin(),
            &mut ctx,
            "code",
            "raise ValueError('boom')\n",
            None,
        )
        .await
        .expect_err("an uncaught exception is a failed call");
        assert_eq!(error.code(), Some("1"));
        assert!(error.to_string().contains("boom"), "{error}");
        assert!(fake.seen.lock().expect("seen lock").is_empty());
    }

    #[tokio::test]
    async fn file_mode_runs_a_relative_script_against_the_session_cwd() {
        let work = tempfile::tempdir().unwrap();
        fs::create_dir_all(work.path().join("scripts")).unwrap();
        fs::write(
            work.path().join("scripts/job.py"),
            "import sys\nfrom pathlib import Path\nassert __name__ == '__main__'\nassert sys.argv[0] == 'job.py', sys.argv\nPath('out.txt').write_text(__file__)\n",
        )
        .unwrap();
        let fake = Arc::new(FakeServices::new(ChangeSetDecision::Apply { note: None }));
        let services: Arc<dyn HostServices> = fake;
        let mut ctx = context(work.path(), services);
        let output = run_python(&worker_bin(), &mut ctx, "file", "scripts/job.py", None)
            .await
            .expect("file mode runs");
        let text = output_text(output);
        assert!(text.contains("Applied 1 change."), "{text}");
        let written = fs::read_to_string(work.path().join("out.txt")).unwrap();
        assert!(written.contains("job.py"), "{written}");
    }

    #[tokio::test]
    async fn unknown_mode_is_rejected_before_spawning() {
        let work = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeServices::new(ChangeSetDecision::Apply { note: None }));
        let services: Arc<dyn HostServices> = fake.clone();
        let mut ctx = context(work.path(), services);
        let error = run_python(&worker_bin(), &mut ctx, "script", "x", None)
            .await
            .expect_err("unknown mode");
        assert!(error.to_string().contains("unknown python mode"), "{error}");
        assert!(fake.seen.lock().expect("seen lock").is_empty());
    }

    #[tokio::test]
    async fn timeout_kills_the_worker_without_applying_changes() {
        let work = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeServices::new(ChangeSetDecision::Apply { note: None }));
        let services: Arc<dyn HostServices> = fake.clone();
        let mut ctx = context(work.path(), services);
        let error = run_python(
            &worker_bin(),
            &mut ctx,
            "code",
            "from pathlib import Path\nPath('staged.txt').write_text('x')\nwhile True:\n    pass\n",
            Some(1),
        )
        .await
        .expect_err("timeout kills the worker");
        assert!(
            error.to_string().contains("exceeded its 1s timeout"),
            "{error}"
        );
        assert!(!work.path().join("staged.txt").exists());
        assert!(fake.seen.lock().expect("seen lock").is_empty());
    }

    #[tokio::test]
    async fn cancellation_kills_the_running_worker_without_applying_changes() {
        let work = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeServices::new(ChangeSetDecision::Apply { note: None }));
        let services: Arc<dyn HostServices> = fake.clone();
        let mut ctx = context(work.path(), services);
        let token = tokio_util::sync::CancellationToken::new();
        ctx.insert(token.clone());
        let cancel = token.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            cancel.cancel();
        });
        let error = run_python(
            &worker_bin(),
            &mut ctx,
            "code",
            "from pathlib import Path\nPath('staged.txt').write_text('x')\nimport time\nwhile True:\n    time.sleep(0.05)\n",
            None,
        )
        .await
        .expect_err("cancellation kills the worker");
        canceller.join().expect("canceller");
        assert!(error.to_string().contains("interrupted before"), "{error}");
        assert!(!work.path().join("staged.txt").exists());
        assert!(fake.seen.lock().expect("seen lock").is_empty());
    }

    #[tokio::test]
    async fn pre_cancelled_token_does_not_spawn_the_worker() {
        let work = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeServices::new(ChangeSetDecision::Apply { note: None }));
        let services: Arc<dyn HostServices> = fake.clone();
        let mut ctx = context(work.path(), services);
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        ctx.insert(token);
        let error = run_python(&worker_bin(), &mut ctx, "code", "print('x')\n", None)
            .await
            .expect_err("pre-cancelled");
        assert!(error.to_string().contains("did not run"), "{error}");
        assert!(fake.seen.lock().expect("seen lock").is_empty());
    }

    #[test]
    fn apply_reports_partial_failure_without_rollback() {
        let work = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        fs::create_dir_all(state.path().join("upper")).unwrap();
        fs::write(state.path().join("upper/a.txt"), "A").unwrap();
        fs::create_dir_all(state.path().join("upper/b.txt")).unwrap();
        fs::write(state.path().join("upper/b.txt/sub.txt"), "B").unwrap();
        fs::write(work.path().join("a.txt"), "old").unwrap();
        fs::write(work.path().join("b.txt"), "blocker").unwrap();
        let plan = Plan {
            version: tabit_python_plan::PLAN_VERSION,
            changes: vec![
                Change {
                    path: "a.txt".to_string(),
                    action: Action::Write,
                    kind: None,
                },
                Change {
                    path: "b.txt/sub.txt".to_string(),
                    action: Action::Write,
                    kind: None,
                },
            ],
        };
        let error = apply_plan(work.path(), state.path(), &plan).expect_err("second write fails");
        assert!(
            error.contains("applied 1 of 2 changes before failing"),
            "{error}"
        );
        assert!(error.contains("no rollback was performed"), "{error}");
        assert_eq!(fs::read_to_string(work.path().join("a.txt")).unwrap(), "A");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn applying_refuses_to_overwrite_a_symlink_file() {
        use std::os::unix::fs::symlink;
        let work = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("target.txt"), "original").unwrap();
        symlink(
            outside.path().join("target.txt"),
            work.path().join("link.txt"),
        )
        .unwrap();
        let fake = Arc::new(FakeServices::new(ChangeSetDecision::Apply { note: None }));
        let services: Arc<dyn HostServices> = fake;
        let mut ctx = context(work.path(), services);
        let error = run_python(
            &worker_bin(),
            &mut ctx,
            "code",
            "from pathlib import Path\nPath('link.txt').write_text('changed')\n",
            None,
        )
        .await
        .expect_err("writing over a symlink must fail");
        assert!(error.to_string().contains("symlink"), "{error}");
        assert_eq!(
            fs::read_to_string(outside.path().join("target.txt")).unwrap(),
            "original"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replacing_a_symlinked_directory_stays_inside_the_workspace() {
        use std::os::unix::fs::symlink;
        let work = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), work.path().join("link")).unwrap();
        let fake = Arc::new(FakeServices::new(ChangeSetDecision::Apply { note: None }));
        let services: Arc<dyn HostServices> = fake;
        let mut ctx = context(work.path(), services);
        let output = run_python(
            &worker_bin(),
            &mut ctx,
            "code",
            "from pathlib import Path\nPath('link/inside.txt').write_text('ok')\n",
            None,
        )
        .await
        .expect("the symlink is replaced by a real directory");
        let text = output_text(output);
        assert!(text.contains("Applied"), "{text}");
        assert!(!outside.path().join("inside.txt").exists());
        let link = work.path().join("link");
        assert!(fs::symlink_metadata(&link).unwrap().is_dir());
        assert_eq!(fs::read_to_string(link.join("inside.txt")).unwrap(), "ok");
    }
}
