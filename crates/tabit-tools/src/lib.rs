#![cfg_attr(
    test,
    allow(
        clippy::err_expect,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::panic_in_result_fn,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]
//! Tabit's coding tools: file reading and shell execution, implemented
//! as contextual `#[rig_tool]`s (every tool reads the per-run
//! [`ToolContext`]) and erasable into [`DynamicTool`]s for session
//! registration.
//!
//! All paths are taken verbatim from the model; relative paths resolve
//! against the session's working directory (the `SessionCwd`
//! capability — absent it, the process working directory, the same
//! bytes the OS would resolve). Errors are user-facing (external
//! errors): clear, graceful, and never a panic.
//!
//! Native only: these tools touch the filesystem and spawn processes.
//!
//! # Cancellation contract (tool authors read this)
//!
//! Cancellation is cooperative and split by ownership — the engine
//! owns *when* to stop, the tool owns *how* to stop what it started.
//! Three layers:
//!
//! - **The token is the ask**: the runtime cancels a per-invocation
//!   [`CancellationToken`](tokio_util::sync::CancellationToken) on
//!   abort (user stop, session shutdown). Tools receive it through
//!   [`ToolContext`]; plain `#[rig_tool]` functions that never spawn
//!   OS resources can ignore it. On native, bodies poll on an
//!   isolated sidecar runtime (ENGINE.md's execution-substrate
//!   ruling), so abort does not drop the body mid-poll — the token
//!   is the mechanism, and a well-behaved body observes it. The
//!   `bash` tool is the reference implementation: it spawns its
//!   child through `process-wrap` (`JobObject` on Windows, a
//!   process-group leader on Unix) so an explicit `kill()` — and
//!   the drop backstop when the body ends — take down the whole
//!   process tree, and it reads both output pipes up front so a
//!   dead child's pipe never deadlocks the reader.
//! - **Bounded bodies are the expectation**: every chain is bounded
//!   by its own timeout or the user. A body that ignores the token
//!   cannot be force-killed (Rust has no safe thread-kill) — it
//!   leaks a sidecar task until it returns, never stalling the
//!   harness; blocking the thread is safe but wasteful, so prefer
//!   async in bodies. Bodies get a full tokio context on native.
//! - **Process death is the backstop**: on session/process exit all
//!   threads and children die with it.
//! - **Force, no grace**: kills go straight to force (no SIGTERM
//!   grace period). Tool calls are user-cancellable and the model
//!   is told the call was interrupted, so there is no cleanup
//!   contract with the child. Where a grace-then-kill is ever
//!   wanted it lives at the resource-acquisition boundary (the
//!   spawner), never in the engine.
//! - **Report shape**: a cancelled call returns a clear
//!   "interrupted" error/result (the session layer synthesizes the
//!   model-visible record for calls that never answered); it never
//!   returns output that looks like a completed run.

use std::time::{Duration, Instant};
use tabit_derive::rig_tool;
use tabit_engine::tool::{DynamicTool, ToolContext};
use tabit_providers::tool::{ToolExecutionError, ToolOutput};

mod diff;
mod file_io;
mod python;
mod shell;
mod truncate;

/// Default seconds a `bash` command may run.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Maximum seconds a `bash` command may run.
pub const MAX_TIMEOUT_SECS: u64 = 600;

/// Resolve a model-given path for this run: absolute paths pass
/// through; relative paths join the session's working directory (the
/// [`SessionCwd`](tabit_engine::tool::SessionCwd) capability, mounted by
/// the run's opener), falling back to the process cwd for standalone
/// tool use — the same bytes the OS would resolve today.
fn resolve(context: &ToolContext, path: &str) -> std::path::PathBuf {
    let given = std::path::Path::new(path);
    if given.is_absolute() {
        return given.to_path_buf();
    }
    match context
        .get::<tabit_engine::tool::SessionCwd>()
        .map(|cwd| cwd.0.clone())
    {
        Some(cwd) => cwd.join(given),
        // No session scope: a bare relative path, resolved against the
        // process cwd by the OS itself — today's semantics.
        None => std::path::PathBuf::from(path),
    }
}

/// The session's working directory for spawned commands, when the run
/// is session-scoped.
fn session_cwd(context: &ToolContext) -> Option<std::path::PathBuf> {
    context
        .get::<tabit_engine::tool::SessionCwd>()
        .map(|cwd| cwd.0.clone())
}

/// Read a UTF-8 text file page by page, or an image whole. Text output
/// is capped at 50 KiB of whole lines ([`truncate`]) and every
/// truncation notice carries the offset that continues the read: large
/// files are paged, never spilled (the file is already on disk).
/// Images (PNG/JPEG/GIF/WebP, by magic bytes) bypass the text cap
/// entirely and ride as image content parts, capped at
/// [`IMAGE_MAX_BYTES`] — no resize in v1, so oversized images are
/// rejected with guidance (downscaling is a dependency decision,
/// deferred). Directories list their entries inline. Binary and
/// UTF-16/32 text files are rejected loudly. Relative paths resolve
/// against the session's working directory.
#[rig_tool(description = "Read a file (relative paths resolve against the \
                   session's working directory). Images are sent to the \
                   model as an image. Reading a directory lists its entries.")]
pub async fn read(
    #[rig(context)] context: &mut ToolContext,
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<ToolOutput, ToolExecutionError> {
    let resolved = resolve(context, &path);
    let meta = std::fs::metadata(&resolved)
        .map_err(|e| ToolExecutionError::other(format!("cannot read `{path}`: {e}")))?;
    if meta.is_dir() {
        return Ok(ToolOutput::text(list_directory(&resolved, &path)?));
    }
    let bytes = std::fs::read(&resolved)
        .map_err(|e| ToolExecutionError::other(format!("cannot read `{path}`: {e}")))?;
    if let Some(media_type) = image_media_type(&bytes) {
        return image_read(
            &path,
            &bytes,
            media_type,
            offset.is_some() || limit.is_some(),
        );
    }
    Ok(ToolOutput::text(read_text(&path, &bytes, offset, limit)?))
}

/// The largest image read returns, raw bytes. The provider ceiling is
/// ~5 MiB of base64 (~3.75 MiB raw, Anthropic's per-image limit); 3 MiB
/// keeps headroom. v1 has no resize — an image over the cap is rejected
/// with guidance instead of silently downgraded.
pub(crate) const IMAGE_MAX_BYTES: usize = 3 * 1024 * 1024;

/// The image formats every provider carries (magic-byte detected);
/// matches pi's native set. HEIC/HEIF/SVG stay text-path files.
fn image_media_type(bytes: &[u8]) -> Option<tabit_providers::message::ImageMediaType> {
    use tabit_providers::message::ImageMediaType;
    match bytes {
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, ..] => Some(ImageMediaType::PNG),
        [0xff, 0xd8, 0xff, ..] => Some(ImageMediaType::JPEG),
        [b'G', b'I', b'F', b'8', b'7', b'a', ..] | [b'G', b'I', b'F', b'8', b'9', b'a', ..] => {
            Some(ImageMediaType::GIF)
        }
        // RIFF container: the bytes at 8..12 name the codec.
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some(ImageMediaType::WEBP),
        _ => None,
    }
}

/// One image, whole: a text part naming the read plus the image part
/// itself (base64 — the session log and the provider wire both carry
/// base64; raw bytes would serialize as a JSON number array).
fn image_read(
    path: &str,
    bytes: &[u8],
    media_type: tabit_providers::message::ImageMediaType,
    paged_args: bool,
) -> Result<ToolOutput, ToolExecutionError> {
    if paged_args {
        return Err(ToolExecutionError::other(
            "images are read whole — offset/limit apply to text files only",
        ));
    }
    if bytes.len() > IMAGE_MAX_BYTES {
        return Err(ToolExecutionError::other(format!(
            "`{path}` is {} bytes; images are capped at {} bytes ({} KiB). \
             Downscale or crop it first, or extract a region with the shell tool",
            bytes.len(),
            IMAGE_MAX_BYTES,
            IMAGE_MAX_BYTES / 1024
        )));
    }
    use base64::Engine as _;
    use tabit_providers::message::ToolResultContent;
    let mime =
        tabit_providers::completion::message::MimeType::to_mime_type(&media_type).to_string();
    let report = format!("Read image `{path}` ({mime}, {} bytes)", bytes.len());
    let parts = vec![
        ToolResultContent::Text(report.into()),
        ToolResultContent::Image(tabit_providers::message::Image {
            data: tabit_providers::message::DocumentSourceKind::Base64(
                base64::engine::general_purpose::STANDARD.encode(bytes),
            ),
            media_type: Some(media_type),
            detail: None,
            additional_params: None,
        }),
    ];
    // Two parts by construction.
    #[allow(clippy::expect_used)]
    Ok(ToolOutput::content(
        tabit_providers::OneOrMany::many(parts).expect("the parts vector is non-empty"),
    ))
}

/// The text path, unchanged from the days `read` returned a bare
/// string: encoding checks, paging, truncation notices.
fn read_text(
    path: &str,
    bytes: &[u8],
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<String, ToolExecutionError> {
    if let Some(encoding) = non_utf8_bom(bytes) {
        return Err(ToolExecutionError::other(format!(
            "`{path}` is {encoding}-encoded; this tool reads UTF-8 only — \
             re-save the file as UTF-8 or inspect it with the shell tool"
        )));
    }
    let mut text = match String::from_utf8(bytes.to_vec()) {
        Ok(text) => text,
        Err(error) => {
            return Err(ToolExecutionError::other(format!(
                "`{path}` is not valid UTF-8 ({} bytes); binary files are not \
                 supported by this tool ({error})",
                error.utf8_error().valid_up_to()
            )));
        }
    };
    // Strip a UTF-8 BOM: what read shows must be exactly what edit will
    // match later — one file-reading convention for the text tools.
    if text.starts_with('\u{feff}') {
        text.replace_range(..'\u{feff}'.len_utf8(), "");
    }
    if text.is_empty() {
        return Ok("(file is empty)".to_string());
    }

    let lines = truncate::split_lines(&text);
    let total_lines = lines.len();
    // 1-indexed input, 0-indexed slicing; offset 0 reads as 1.
    let start = offset.unwrap_or(1).saturating_sub(1);
    if start >= total_lines {
        return Err(ToolExecutionError::other(format!(
            "offset {} is beyond the end of `{path}` ({total_lines} lines)",
            start + 1
        )));
    }
    let end = limit
        .map(|l| start.saturating_add(l).min(total_lines))
        .unwrap_or(total_lines);
    let selected = lines
        .get(start..end)
        .ok_or_else(|| ToolExecutionError::other(format!("empty line range {start}..{end}")))?
        .join("\n");

    let trunc = truncate::truncate_head(&selected);
    if trunc.first_line_exceeds_limit {
        let line_no = start + 1;
        return Ok(format!(
            "[Line {line_no} of `{path}` alone exceeds the 50 KiB output \
             limit. Use the shell tool to extract a slice of it (bash: \
             sed -n '{line_no}p' \"{path}\" | head -c 51200).]"
        ));
    }
    let mut out = trunc.content;
    if trunc.truncated {
        let last_shown = start + trunc.output_lines;
        out.push_str(&format!(
            "\n\n[Showing lines {}-{last_shown} of {total_lines}. \
             Use offset={} to continue.]",
            start + 1,
            last_shown + 1
        ));
    } else if end < total_lines {
        out.push_str(&format!(
            "\n\n[{} more lines in `{path}`. Use offset={} to continue.]",
            total_lines - end,
            end + 1
        ));
    }
    Ok(out)
}

/// A UTF-16/32 byte-order mark, if present — Windows tooling (PowerShell
/// redirects) writes these; naming the encoding beats a bare
/// invalid-UTF-8 report.
fn non_utf8_bom(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0xff, 0xfe, 0x00, 0x00, ..] => Some("UTF-32 LE"),
        [0x00, 0x00, 0xfe, 0xff, ..] => Some("UTF-32 BE"),
        [0xff, 0xfe, ..] => Some("UTF-16 LE"),
        [0xfe, 0xff, ..] => Some("UTF-16 BE"),
        _ => None,
    }
}

/// Inline directory listing: a header naming the directory, then sorted
/// entry names with `/` on directories — lean on purpose (no size/mtime
/// columns; bash `ls -la` covers metadata). Capped through the shared
/// truncation. I/O runs on the resolved path; the header shows the
/// model-given one.
fn list_directory(resolved: &std::path::Path, display: &str) -> Result<String, ToolExecutionError> {
    let entries = std::fs::read_dir(resolved)
        .map_err(|e| ToolExecutionError::other(format!("cannot list `{display}`: {e}")))?;
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|e| ToolExecutionError::other(format!("listing `{display}`: {e}")))?;
        let mut name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            name.push('/');
        }
        names.push(name);
    }
    names.sort();
    let mut listing = format!("{display} is a directory:\n");
    if names.is_empty() {
        listing.push_str("(empty directory)");
    } else {
        listing.push_str(&names.join("\n"));
    }
    let trunc = truncate::truncate_head(&listing);
    let mut out = trunc.content;
    if trunc.truncated {
        // The header rides line 1 of the listing; entries follow.
        let shown = trunc.output_lines.saturating_sub(1);
        out.push_str(&format!(
            "\n\n[{shown} of {} entries shown; use the shell tool to page \
             the full listing]",
            names.len()
        ));
    }
    Ok(out)
}

/// Write bytes to a path: create new files freely; overwrite only when
/// the model said so (`overwrite: true`). The intent is expressed, never
/// inferred (owner ruling). Parent directories are created as needed and
/// named in the result. Mutations serialize through [`file_io`]'s
/// per-path lock; overwrites are atomic (temp-file + rename) so readers
/// never see a torn file. For targeted changes to existing files, use
/// edit. Relative paths resolve against the session's working
/// directory.
#[rig_tool(
    description = "Write a file (absolute or relative path; relative paths \
                   resolve against the session's working directory). Creates \
                   new files; overwrites an existing file only with \
                   overwrite: true — say so explicitly when replacing \
                   content. Parent directories are created as needed. To \
                   modify an existing file, prefer edit."
)]
pub async fn write(
    #[rig(context)] context: &mut ToolContext,
    path: String,
    content: String,
    overwrite: Option<bool>,
) -> Result<String, ToolExecutionError> {
    let resolved = resolve(context, &path);
    let display = path;
    let _guard = file_io::lock(&resolved).await;
    if resolved.is_dir() {
        return Err(ToolExecutionError::other(format!(
            "`{display}` is a directory — write needs a file path"
        )));
    }
    if resolved.exists() && overwrite != Some(true) {
        let size = std::fs::metadata(&resolved).map(|m| m.len()).unwrap_or(0);
        return Err(ToolExecutionError::other(format!(
            "`{display}` already exists ({size} bytes). Pass overwrite: true \
             to replace it, or use edit for a targeted change."
        )));
    }
    let outcome = file_io::store(&resolved, content.as_bytes()).await?;
    let bytes = content.len();
    let parents = if outcome.parents_created > 0 {
        format!(", created {} parent dirs", outcome.parents_created)
    } else {
        String::new()
    };
    match outcome.previous_len {
        Some(was) => Ok(format!(
            "Overwrote {display} ({bytes} bytes, was {was} bytes{parents})"
        )),
        None => Ok(format!("Created {display} ({bytes} bytes{parents})")),
    }
}

/// Edit a file by exact text replacement: every edit is matched against
/// the file's current bytes (in LF space — the one sanctioned
/// normalization; the file's line endings and BOM are preserved on
/// write). Edits apply **independently** — those that match are applied,
/// those that don't are reported by index with the reason, so the model
/// fixes and resends only the failed ones. Overlapping edits apply only
/// when their shared region agrees; a conflicting pair is rejected
/// together. No fuzzy matching beyond line endings: a miss means the
/// model's view of the file is stale — read it fresh. Relative paths
/// resolve against the session's working directory.
#[rig_tool(
    description = "Edit a file with exact text replacements. Each edit is \
                   independent: those whose old_text matches a unique spot are \
                   applied, the rest are reported by index — fix and resend only \
                   the failed ones. old_text must match the file exactly \
                   (whitespace included; LF/CRLF differences are normalized). \
                   Overlapping edits apply only if their shared content agrees. \
                   Relative paths resolve against the session's working \
                   directory."
)]
pub async fn edit(
    #[rig(context)] context: &mut ToolContext,
    path: String,
    edits: Vec<EditReplacement>,
) -> Result<ToolOutput, ToolExecutionError> {
    let resolved = resolve(context, &path);
    let _guard = file_io::lock(&resolved).await;
    let outcome = edit_core(&resolved.to_string_lossy(), &edits)?;
    tabit_providers::tool::content_parts(outcome.report, outcome.details)
}

/// One targeted replacement: `old_text` must occur exactly once in the
/// file (LF-normalized); `new_text` replaces it.
#[derive(serde::Deserialize, tabit_providers::schemars::JsonSchema)]
#[serde(crate = "tabit_providers::serde")]
#[schemars(crate = "tabit_providers::schemars")]
pub struct EditReplacement {
    /// Exact text to replace (must occur exactly once in the file).
    pub old_text: String,
    /// Replacement text.
    pub new_text: String,
}

/// What one edit call produced: the model-facing report (the faithful
/// copy) and, when anything applied, the presentation cargo for
/// `tool_result.details` (the same facts, structured).
#[derive(Debug)]
struct EditOutcome {
    report: String,
    details: Option<serde_json::Value>,
}

/// The matching + application core, decoupled from the tool wrapper so
/// tests drive it directly. Contract (asserted by the test suite):
///
/// - match in LF-normalized space; restore the file's dominant line
///   ending and BOM on store;
/// - per-edit independence: matched edits apply, failures are reported
///   by index (empty old_text / not found / N occurrences / conflicting
///   overlap) — the applied set never shifts another edit's offsets
///   (application runs in reverse-offset order);
/// - overlapping edits apply only when their shared region agrees;
///   a conflicting pair rejects both;
/// - a call where nothing applies is an error (nothing was edited);
/// - the store rides [`file_io`]: per-path lock across read→match→store,
///   atomic persist.
fn edit_core(path: &str, edits: &[EditReplacement]) -> Result<EditOutcome, ToolExecutionError> {
    if edits.is_empty() {
        return Err(ToolExecutionError::other(
            "edits must contain at least one replacement".to_string(),
        ));
    }
    let display = path.to_string();
    let path = std::path::Path::new(path);
    let meta = std::fs::metadata(path)
        .map_err(|e| ToolExecutionError::other(format!("cannot read `{display}`: {e}")))?;
    if meta.is_dir() {
        return Err(ToolExecutionError::other(format!(
            "`{display}` is a directory — edit needs a file path"
        )));
    }
    let bytes = std::fs::read(path)
        .map_err(|e| ToolExecutionError::other(format!("cannot read `{display}`: {e}")))?;
    if bytes.is_empty() {
        return Err(ToolExecutionError::other(format!(
            "`{display}` is empty — nothing to match against; use write"
        )));
    }
    let raw = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            return Err(ToolExecutionError::other(format!(
                "`{display}` is not valid UTF-8 ({} bytes); binary files are \
                 not supported by this tool ({error})",
                error.utf8_error().valid_up_to()
            )));
        }
    };
    // The BOM is invisible to read, so it is invisible to matching; it is
    // re-attached on store.
    let (bom, content) = match raw.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", raw.as_str()),
    };
    let lf = content.replace("\r\n", "\n");
    let is_crlf = lf.len() != content.len();

    // --- match each edit independently in LF space ---
    let mut matched: Vec<Match> = Vec::new();
    let mut failures: Vec<(usize, String)> = Vec::new();
    for (i, edit) in edits.iter().enumerate() {
        let old = edit.old_text.replace("\r\n", "\n");
        if old.is_empty() {
            failures.push((i, "old_text is empty".to_string()));
            continue;
        }
        let occurrences: Vec<usize> = lf.match_indices(&old).map(|(at, _)| at).collect();
        match occurrences.as_slice() {
            [] => failures.push((
                i,
                "not found — the file may have changed; read it fresh".to_string(),
            )),
            [start] => {
                if edit.new_text == edit.old_text {
                    failures.push((i, "no change — old_text equals new_text".to_string()));
                } else {
                    matched.push(Match {
                        index: i,
                        start: *start,
                        end: start + old.len(),
                        new_text: edit.new_text.replace("\r\n", "\n"),
                    });
                }
            }
            many => failures.push((
                i,
                format!(
                    "{} occurrences — provide more context to make it unique",
                    many.len()
                ),
            )),
        }
    }

    // --- overlapping pairs: identical replacements are compatible
    //     (the shared region agrees — applying both yields the same
    //     result as one); anything else conflicts and rejects both.
    //     Equality is the check, not application-order simulation: two
    //     different replacements whose simulations agree can still
    //     scramble each other's span.
    matched.sort_by_key(|m| m.start);
    let mut accepted: Vec<Match> = Vec::new();
    for m in matched.into_iter() {
        if let Some(prev) = accepted.last_mut().filter(|prev| m.start < prev.end) {
            let compatible =
                prev.start == m.start && prev.end == m.end && prev.new_text == m.new_text;
            if compatible {
                accepted.push(m);
            } else {
                for (loser, other) in [(prev.index, m.index), (m.index, prev.index)] {
                    failures.push((
                        loser,
                        format!(
                            "conflicts with edit[{other}] on the overlapping \
                             region — merge them into one edit"
                        ),
                    ));
                }
                accepted.pop();
            }
            continue;
        }
        accepted.push(m);
    }

    if accepted.is_empty() {
        let mut report = format!("No edits applied to {display}.");
        for (i, reason) in &failures {
            report.push_str(&format!(" edit[{i}]: {reason}."));
        }
        return Err(ToolExecutionError::other(report));
    }

    // --- apply in reverse-offset order so earlier offsets stay valid ---
    let mut new_content = lf.clone();
    let mut accepted_rev: Vec<&Match> = accepted.iter().collect();
    accepted_rev.sort_by_key(|m| std::cmp::Reverse(m.start));
    for m in accepted_rev {
        new_content.replace_range(m.start..m.end, &m.new_text);
    }

    let after = new_content.clone();
    let stored = if is_crlf {
        new_content.replace('\n', "\r\n")
    } else {
        new_content
    };
    let stored = format!("{bom}{stored}");
    file_io::store_sync(path, stored.as_bytes())?;

    // --- report ---
    let (added, removed, first_line) = line_stats(&lf, &accepted);
    let mut out = format!(
        "Edited {display} ({} of {} block{} applied; +{added}/-{removed} lines, first change at line {first_line})",
        accepted.len(),
        edits.len(),
        if accepted.len() == 1 { "" } else { "s" },
    );
    for (i, reason) in &failures {
        out.push_str(&format!(" edit[{i}]: {reason}."));
    }

    // --- presentation cargo: the diff of the LF-space before/after plus
    //     every edit's outcome (the same facts the report carries,
    //     structured — one production site for the reason strings) ---
    let outcomes: Vec<diff::Outcome> = (0..edits.len())
        .map(|i| {
            if accepted.iter().any(|m| m.index == i) {
                diff::Outcome::Applied
            } else {
                let reason = failures
                    .iter()
                    .find(|(fi, _)| *fi == i)
                    .map(|(_, r)| r.clone())
                    .unwrap_or_else(|| "rejected".to_string());
                diff::Outcome::Rejected(reason)
            }
        })
        .collect();
    let details = diff::edit_details(&lf, &after, outcomes);

    Ok(EditOutcome {
        report: out,
        details: Some(details),
    })
}

/// A uniquely-matched edit: where it landed in the LF-normalized file
/// and what replaces the matched span.
struct Match {
    /// The edit's index in the call (for failure reports).
    index: usize,
    start: usize,
    end: usize,
    new_text: String,
}

/// (added, removed, first changed 1-indexed line) for the applied edits.
fn line_stats(lf: &str, accepted: &[Match]) -> (usize, usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut first_byte = usize::MAX;
    for m in accepted {
        removed += lf[m.start..m.end].matches('\n').count();
        added += m.new_text.matches('\n').count();
        first_byte = first_byte.min(m.start);
    }
    let first_line = lf[..first_byte].matches('\n').count() + 1;
    (added, removed, first_line)
}

/// Run a shell command through bash. On Windows this tool is registered
/// only where a Git-for-Windows install was positively identified at
/// registration ([`shell`]): correctness over coverage — a wrong bash
/// (WSL's launcher, a Cygwin root) is worse than none, so nothing is
/// guessed from a bare `bash.exe` on PATH. Combined output (stdout, then
/// stderr) is capped at 16 KiB — oversized output keeps both ends with
/// the middle omitted and the full text spilled to a file (the spill
/// path rides the notice and `tool_result.details.spill_path`); commands
/// that exceed their timeout, or are cancelled through the run's
/// cancellation token, are killed — process tree included (see the
/// crate-level cancellation contract).
#[rig_tool(description = "Run a shell command and return its combined output. \
                   Commands run through bash (POSIX syntax; on Windows this is \
                   Git Bash). Commands time out after 30 seconds unless \
                   timeout_secs says otherwise.")]
pub async fn bash(
    #[rig(context)] context: &mut ToolContext,
    command: String,
    timeout_secs: Option<u64>,
) -> Result<ToolOutput, ToolExecutionError> {
    let interpreter = shell::bash().map_err(ToolExecutionError::other)?;
    run_shell(&interpreter, context, command, timeout_secs).await
}

/// The PowerShell-dialect counterpart of [`bash`], registered on Windows
/// machines with no verified Git Bash — the model always gets a shell
/// whose dialect matches the tool's description.
/// pi's encoding fix: Windows PowerShell 5.1 decodes native command
/// output with the system's ANSI codepage (GBK on Chinese-locale
/// machines), so non-ASCII output would mojibake. Sets the console to
/// UTF-8 for the session; best-effort — a host without the type fails
/// this statement, not the command. Gated with its only consumer (the
/// powershell tool is Windows-only; an ungated const is Linux dead
/// code under CI's -D warnings).
#[cfg(windows)]
const POWERSHELL_UTF8_PREFIX: &str =
    "try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch {}\n";

#[cfg(windows)]
#[rig_tool(description = "Run a shell command and return its combined output. \
                   Commands run through Windows PowerShell — write PowerShell \
                   syntax (Get-ChildItem, $env:NAME, Select-String, ...). \
                   Commands time out after 30 seconds unless timeout_secs \
                   says otherwise.")]
pub async fn powershell(
    #[rig(context)] context: &mut ToolContext,
    command: String,
    timeout_secs: Option<u64>,
) -> Result<ToolOutput, ToolExecutionError> {
    run_shell(
        &shell::powershell(),
        context,
        format!("{POWERSHELL_UTF8_PREFIX}{command}"),
        timeout_secs,
    )
    .await
}

/// The shell tool this machine registers: `bash` where a Git-for-Windows
/// install is positively identified (probe-verified absolute `bash.exe`),
/// `powershell` otherwise on Windows, `bash` on Unix. One decision site —
/// the assembly never branches on the platform's shell itself.
pub fn shell_tool() -> DynamicTool {
    #[cfg(windows)]
    return match shell::resolved() {
        shell::Shell::Bash { .. } => dynamic_contextual(Bash),
        shell::Shell::Powershell => dynamic_contextual(Powershell),
    };
    #[cfg(not(windows))]
    return dynamic_contextual(Bash);
}

/// The shared execution core of the shell tools: spawn under the resolved
/// interpreter, tree-kill discipline, both deadlines (command timeout +
/// cancellation token), combined output, cap. A truncated success is
/// multi-part: the visible report text plus the structured details (the
/// spill path and the counts) for `tool_result.details`.
/// Spawn a program under the tree-kill discipline and wait for it under both
/// deadlines (the command timeout and the run's cancellation token). stdout
/// and stderr are piped and drained on dedicated threads; stdin is null.
/// `noun` names the process in the interruption/timeout messages.
fn run_process(
    program: impl AsRef<std::ffi::OsStr>,
    args: &[std::ffi::OsString],
    cwd: Option<std::path::PathBuf>,
    timeout: Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    noun: &str,
) -> Result<CapturedOutput, ToolExecutionError> {
    // A pre-cancelled token refuses before spawning: "it never ran" is
    // structural, not a race against a fast process.
    if cancel.is_some_and(|token| token.is_cancelled()) {
        return Err(ToolExecutionError::other(format!(
            "{noun} was interrupted before starting — it did not run"
        )));
    }
    let program_display = program.as_ref().to_string_lossy().into_owned();
    let mut wrapped = process_wrap::std::CommandWrap::with_new(program.as_ref(), |cmd| {
        cmd.args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .stdin(std::process::Stdio::null());
        // A session-scoped run works from the session's directory; absent
        // the capability the child inherits the process cwd.
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
    });
    // Tree kill: the process group dies with its leader on Unix; the job
    // object takes the whole tree down on Windows. The drop guard below is
    // the drop-without-cancel backstop.
    #[cfg(unix)]
    wrapped.wrap(process_wrap::std::ProcessGroup::leader());
    // CREATE_NO_WINDOW, layered before JobObject: the wrapper sets its own
    // creation flags and clobbers the command's, so the shim is the one way
    // the flag survives.
    #[cfg(windows)]
    wrapped.wrap(process_wrap::std::CreationFlags(
        windows::Win32::System::Threading::PROCESS_CREATION_FLAGS(0x0800_0000),
    ));
    #[cfg(windows)]
    wrapped.wrap(process_wrap::std::JobObject);
    let mut child = wrapped
        .spawn()
        .map_err(|e| ToolExecutionError::other(format!("cannot start `{program_display}`: {e}")))?;
    // Both pipes up front: a full undrained pipe would block the child
    // while the other stream is still being read.
    let stdout_pipe = child
        .stdout()
        .take()
        .ok_or_else(|| ToolExecutionError::other("stdout pipe missing after spawn"))?;
    let stderr_pipe = child
        .stderr()
        .take()
        .ok_or_else(|| ToolExecutionError::other("stderr pipe missing after spawn"))?;
    let stdout_reader = spawn_reader(Some(stdout_pipe));
    let stderr_reader = spawn_reader(Some(stderr_pipe));
    run_with_deadlines(
        child,
        timeout,
        cancel,
        &program_display,
        stdout_reader,
        stderr_reader,
        noun,
    )
}

async fn run_shell(
    interpreter: &shell::Interpreter,
    context: &mut ToolContext,
    command: String,
    timeout_secs: Option<u64>,
) -> Result<ToolOutput, ToolExecutionError> {
    let timeout = Duration::from_secs(
        timeout_secs
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .min(MAX_TIMEOUT_SECS),
    );
    let mut args: Vec<std::ffi::OsString> = interpreter
        .args
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
    args.push(command.into());
    let output = run_process(
        &interpreter.argv0,
        &args,
        session_cwd(context),
        timeout,
        context.get::<tokio_util::sync::CancellationToken>(),
        "command",
    )?;
    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    if !output.stderr.is_empty() {
        combined.push_str("\n--- stderr ---\n");
        combined.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    let (visible, details) = cap_output(&combined, "bash")?;
    if output.status.success() {
        tabit_providers::tool::content_parts(visible, details)
    } else {
        // The exit status rides structure too (the protocol's
        // `failed { exit_code }`): numeric codes pass through as
        // numbers-in-text, so the frontend colors the row without
        // parsing the prose. Signal kills have no code — the prose
        // already says "abnormal termination".
        let mut error = ToolExecutionError::other(format!(
            "command exited with {}:\n{visible}",
            exit_description(&output.status)
        ));
        if let Some(code) = output.status.code() {
            error = error.with_code(code.to_string());
        }
        Err(error)
    }
}

/// Cap long tool output to both ends (context starts at the top, results
/// end at the bottom) and spill the full text to a temp file: the dropped
/// bytes are unrecoverable without re-running the work. Spill files are never
/// deleted by us: the path was promised to the model; OS temp hygiene owns it.
/// Returns the visible text (with the spill notice) and structured details
/// (None unless truncated).
pub(crate) fn cap_output(
    full: &str,
    kind: &str,
) -> Result<(String, Option<serde_json::Value>), ToolExecutionError> {
    let trunc = truncate::truncate_head_tail(full);
    let mut visible = trunc.content;
    let mut details = None;
    if trunc.truncated {
        let spill = spill_full_output(full, kind)?;
        let detail = if trunc.single_line_split {
            // One line over the whole budget (minified output): say
            // that, not "1 of 1 lines".
            format!("one line of {} bytes, showing both ends", trunc.total_bytes)
        } else {
            format!(
                "showing {} of {} lines from both ends ({} of {} bytes)",
                trunc.output_lines, trunc.total_lines, trunc.output_bytes, trunc.total_bytes
            )
        };
        visible.push_str(&format!("\n\n[{detail}. Full output: {}]", spill.display()));
        // The same facts the notice carries, structured: details.spill_path
        // is enough for the frontend — it reads or displays the spill
        // file itself (owner ruling).
        details = Some(serde_json::json!({
            "truncated": true,
            "output_lines": trunc.output_lines,
            "total_lines": trunc.total_lines,
            "omitted_lines": trunc.total_lines - trunc.output_lines,
            "total_bytes": trunc.total_bytes,
            "spill_path": spill.display().to_string(),
        }));
    }
    Ok((visible, details))
}

/// Write oversized command output to a temp file. Ids are pid + a
/// monotonic counter — unique per process, no randomness dependency.
pub(crate) fn spill_full_output(
    full: &str,
    kind: &str,
) -> Result<std::path::PathBuf, ToolExecutionError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SPILL_COUNT: AtomicU64 = AtomicU64::new(0);
    let n = SPILL_COUNT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("tabit-{kind}-{}-{n}.log", std::process::id()));
    std::fs::write(&path, full).map_err(|e| {
        ToolExecutionError::other(format!(
            "cannot save full output to {}: {e}",
            path.display()
        ))
    })?;
    Ok(path)
}

struct CapturedOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn exit_description(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("status {code}"),
        None => "an abnormal termination signal".to_string(),
    }
}

/// Kills the process tree when dropped while armed — the std-flavor
/// stand-in for process-wrap's tokio-only `KillOnDrop`: if the tool's
/// future is dropped mid-run, the child must not outlive it. Disarmed on
/// every path that observes the exit.
struct TreeKillGuard {
    child: Box<dyn process_wrap::std::ChildWrapper + Send + Sync>,
    armed: bool,
}

impl TreeKillGuard {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    /// Force-kill the tree and reap it.
    fn kill_tree(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for TreeKillGuard {
    fn drop(&mut self) {
        if self.armed {
            self.kill_tree();
        }
    }
}

/// Wait for the child under both deadlines — the command timeout and the
/// run's cancellation token — force-killing the process *tree* when either
/// fires (no grace period: a killed command's partial effects are reported
/// as an interruption, not cleaned up). Piped output is captured by the
/// reader threads handed in by the caller; the guard's Drop is the
/// cancel-without-poll backstop.
///
/// Hand-rolled over the wrapper's `try_wait` on purpose: this crate is
/// sync, `tokio::process` would drag a runtime into a std-only tool crate,
/// and the poll loop below is the entire algorithm. The kill itself is
/// `process-wrap`'s (`killpg` on Unix, job-object termination on Windows).
#[allow(clippy::too_many_arguments)]
fn run_with_deadlines(
    child: Box<dyn process_wrap::std::ChildWrapper + Send + Sync>,
    timeout: Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    argv0: &str,
    stdout_reader: ReaderJoin,
    stderr_reader: ReaderJoin,
    noun: &str,
) -> Result<CapturedOutput, ToolExecutionError> {
    let mut guard = TreeKillGuard { child, armed: true };
    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.is_some_and(|token| token.is_cancelled()) {
            guard.kill_tree();
            // The interrupted-report shape is the subagent tool's
            // verbatim (tabit-session, summary_result's aborted arm)
            // modulo the noun — keep the twins in step when either
            // wording changes.
            return Err(ToolExecutionError::other(format!(
                "{noun} was interrupted before completing — its effects may be \
                 partial; check before relying on anything it wrote"
            )));
        }
        match guard.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    guard.kill_tree();
                    return Err(ToolExecutionError::other(format!(
                        "{noun} exceeded its {}s timeout and was killed \
                         (raise timeout_secs if it legitimately needs longer)",
                        timeout.as_secs()
                    )));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                return Err(ToolExecutionError::other(format!(
                    "waiting for `{argv0}`: {e}"
                )));
            }
        }
    };
    guard.armed = false;
    Ok(CapturedOutput {
        status,
        stdout: join_reader(stdout_reader),
        stderr: join_reader(stderr_reader),
    })
}

type ReaderJoin = Option<std::thread::JoinHandle<Vec<u8>>>;

fn spawn_reader<R>(pipe: Option<R>) -> ReaderJoin
where
    R: std::io::Read + Send + 'static,
{
    pipe.map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            // A failed read still returns what arrived; the tool output
            // cap handles size, and the process exit explains the rest.
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
            buf
        })
    })
}

fn join_reader(handle: ReaderJoin) -> Vec<u8> {
    handle.and_then(|h| h.join().ok()).unwrap_or_default()
}

pub use python::python_tool;
/// The contextual-tool erasure (every tabit tool is contextual — they
/// read the session cwd and the run token from the per-run
/// [`ToolContext`]). The implementation lives with its types in
/// tabit-engine; re-exported here as the tools crate's registration door.
pub use tabit_engine::tool::dynamic_contextual;

#[cfg(test)]
mod tests;
