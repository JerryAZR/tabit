//! Synchronous Monty execution over an invocation-local [`Workspace`].
//!
//! Python completion and uncaught Python exceptions are both successful
//! adapter outcomes: either one is paired with the changes staged so far.
//! Only adapter failures (currently change-set planning) return `Err`. Every
//! filesystem mutation goes to the overlay; this module never writes to the
//! host workspace itself.
//!
//! The environment, clock, and entropy come from the extension process, the
//! same trust surface as `bash`. Clocks use Monty's system-clock policy and
//! entropy its OS policy; sleeps remain host-bounded with a cumulative budget
//! so a loop that only sleeps cannot pin the invocation. There are deliberately
//! no host functions, host objects, network, or subprocess services. `Resolve`
//! is lexical, like
//! Monty's own direct-mount adapter; symlink creation is not offered by
//! `OsFunctionCall` and is not emulated here. Monty 1.7.0 has no separate
//! `ImportTypeFile` variant: local source imports (including imports made by
//! the type machinery) use `OsFunctionCall::Import`.
//!
//! Existing symlinks can be inspected or unlinked, but their targets are not
//! followed in this slice. `CreateExclusive` validates Monty's access
//! mask, but virtual-fs stores no Unix permission bits; application preserves
//! only the executable bit policy implemented by `ChangeSet`.

use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use monty::{MontyRun, RunProgress};
use monty_types::{
    CollectedStreams, CompileOptions, DateTimeSource, ExcType, ExtFunctionResult, FileMode,
    ImportArgs, ModuleRead, MontyException, MontyFileHandle, MontyObject, NameLookupResult,
    OsFunctionCall, OsPolicy, PrintStream, PrintWriter, RandomStart, ResourceLimits,
    ResourceTracker, ScanArgs, SleepMode, StringRepr, UnicodeErrorData, UrandomArgs, dir_stat,
    file_stat, find_module_file, normalize_virtual_path,
    scan::{EntryInfo, Listing, ScanSource, collect_scan},
    symlink_stat, unicode_decode_error_msg, utf8_error_reason,
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    runtime::Handle,
};
use virtual_fs::{FileSystem as _, FsError};

use crate::{
    changes::ChangeSet,
    workspace::{Workspace, checked_host_io_path, effective_read_dir, normalize_virtual},
};

const STREAM_CAP_BYTES: usize = 1024 * 1024;
/// The interpreter-memory budget, exported so the SDK tool can arm Monty's
/// allocator with the same value used here for `ResourceLimits`.
pub(crate) const EXECUTION_MEMORY_BYTES: usize = 64 * 1024 * 1024;
const MAX_SCAN_VISITS: usize = 10_000;
const MAX_SCAN_BYTES: usize = 16 * 1024 * 1024;
// Keep the upper copy plus its authorized apply buffer comfortably below
// the process-wide interpreter ceiling; this is a short-script tool.
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 10_000;
const MAX_PATH_BYTES: usize = 4_096;
const MAX_PATH_COMPONENTS: usize = 64;
const MAX_COMPONENT_BYTES: usize = 255;
const MAX_TOTAL_SLEEP: Duration = Duration::from_secs(5);
const MAX_URANDOM_BYTES: u64 = 1024 * 1024;

/// One completed Python invocation and its unapplied staging diff.
#[derive(Debug)]
pub(crate) struct Execution {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    /// The final value's Python `repr`, or the uncaught exception and traceback.
    pub(crate) outcome: String,
    /// Interpreter time/memory limits and the host suspension limit invalidate
    /// the partial execution. Ordinary uncaught Python exceptions leave this
    /// false and may offer their diff. Adapter file-size/scan limits are
    /// deliberately ordinary, catchable Python exceptions: they reject one
    /// operation, not the interpreter's execution state, so earlier staging
    /// remains available.
    pub(crate) discard_changes: bool,
    change_set: ChangeSet,
}

impl Execution {
    #[cfg(test)]
    pub(crate) fn change_set(&self) -> &ChangeSet {
        &self.change_set
    }

    pub(crate) fn into_change_set(self) -> ChangeSet {
        self.change_set
    }
}

/// Execute on a blocking thread. The supplied Tokio handle is used only for
/// virtual-filesystem futures; Monty itself remains synchronous.
pub(crate) fn execute(
    code: String,
    workspace: Workspace,
    handle: Handle,
) -> Result<Execution, String> {
    execute_with_limits(code, workspace, handle, default_limits())
}

fn default_limits() -> ResourceLimits {
    ResourceLimits::default()
        .max_feed_duration(Duration::from_secs(5))
        .max_turn_duration(Duration::from_secs(5))
        .max_recursion_depth(256)
        .max_suspensions(1_024)
        .max_total_sleep(MAX_TOTAL_SLEEP)
        .max_memory(EXECUTION_MEMORY_BYTES)
}

fn execute_with_limits(
    code: String,
    mut workspace: Workspace,
    handle: Handle,
    limits: ResourceLimits,
) -> Result<Execution, String> {
    let max_suspensions = limits.max_suspensions;
    let mut streams = CollectedStreams::default();
    let driven = drive_python(
        code,
        &mut workspace,
        &handle,
        limits,
        max_suspensions,
        &mut streams,
    );
    let change_set = handle
        .block_on(workspace.into_change_set())
        .map_err(|error| format!("cannot plan Python workspace changes: {error}"))?;

    let mut stdout = String::new();
    let mut stderr = String::new();
    for (stream, text) in streams.into_entries() {
        match stream {
            PrintStream::Stdout => stdout.push_str(&text),
            PrintStream::Stderr => stderr.push_str(&text),
        }
    }
    Ok(Execution {
        stdout,
        stderr,
        outcome: driven.outcome,
        discard_changes: driven.discard_changes,
        change_set,
    })
}

/// Drive every suspension to a definite answer. An unsupported request is a
/// Python-visible failure, never a pending host operation.
struct Driven {
    outcome: String,
    discard_changes: bool,
}

impl Driven {
    fn normal(outcome: String) -> Self {
        Self {
            outcome,
            discard_changes: false,
        }
    }

    fn exception(error: MontyException, origin: FailureOrigin) -> Self {
        let discard_changes = match origin {
            // `abort` bypasses Python handlers, so an error in this state is
            // the host's own suspension or sleep-budget termination, not a
            // Python RuntimeError that happens to reuse its message.
            FailureOrigin::SuspensionLimit | FailureOrigin::AdapterLimit => true,
            FailureOrigin::Interpreter => interpreter_resource_failure(&error),
        };
        Self {
            outcome: error.to_string(),
            discard_changes,
        }
    }
}

#[derive(Clone, Copy)]
enum FailureOrigin {
    Interpreter,
    SuspensionLimit,
    AdapterLimit,
}

/// Monty 1.7 converts its typed `ResourceError` to a public `MontyException`
/// and does not retain either that payload or the uncatchable bit. The type
/// and documented message prefix are therefore the only identity available
/// for VM time/memory failures. This deliberately does not classify
/// RuntimeError, so an ordinary Python exception cannot spoof a resource
/// prefix. A hand-raised TimeoutError/MemoryError with the exact corresponding
/// prefix remains indistinguishable at this API boundary.
fn interpreter_resource_failure(error: &MontyException) -> bool {
    let Some(message) = error.message() else {
        return false;
    };
    match error.exc_type() {
        ExcType::TimeoutError => {
            message.starts_with("feed time limit exceeded:")
                || message.starts_with("turn time limit exceeded:")
        }
        ExcType::MemoryError => message.starts_with("memory limit exceeded:"),
        _ => false,
    }
}

fn drive_python(
    code: String,
    workspace: &mut Workspace,
    handle: &Handle,
    limits: ResourceLimits,
    max_suspensions: usize,
    streams: &mut CollectedStreams,
) -> Driven {
    let policy = OsPolicy {
        datetime: DateTimeSource::System,
        sleep: SleepMode::CallHost,
        random_start: RandomStart::System,
        ..OsPolicy::default()
    };
    let runner = match MontyRun::new(code, "main.py", vec![], CompileOptions::default()) {
        Ok(runner) => runner.with_os_policy(policy),
        Err(error) => return Driven::exception(error, FailureOrigin::Interpreter),
    };
    let tracker = ResourceTracker::new(limits);
    let mut progress = match runner.start(
        vec![],
        tracker,
        PrintWriter::CollectStreams(streams, Some(STREAM_CAP_BYTES)),
    ) {
        Ok(progress) => progress,
        Err(error) => return Driven::exception(error, FailureOrigin::Interpreter),
    };
    let mut suspensions = 0_usize;
    let mut slept = Duration::ZERO;

    loop {
        let (next, origin) = match progress {
            RunProgress::Complete(value) => return Driven::normal(value.py_repr()),
            RunProgress::OsCall(call) => {
                suspensions += 1;
                let sleep = match &call.function_call {
                    OsFunctionCall::Sleep(delay)
                    | OsFunctionCall::SystemSleep(delay)
                    | OsFunctionCall::AsyncSleep(delay)
                    | OsFunctionCall::AsyncSystemSleep(delay) => Some(*delay),
                    _ => None,
                };
                if let Some(delay) = sleep {
                    if delay > MAX_TOTAL_SLEEP.saturating_sub(slept) {
                        (
                            call.abort(
                                MontyException::new(
                                    ExcType::TimeoutError,
                                    Some(format!(
                                        "maximum total sleep exceeded: {MAX_TOTAL_SLEEP:?}"
                                    )),
                                ),
                                PrintWriter::CollectStreams(streams, Some(STREAM_CAP_BYTES)),
                            ),
                            FailureOrigin::AdapterLimit,
                        )
                    } else {
                        std::thread::sleep(delay);
                        slept += delay;
                        (
                            call.resume_with(
                                PrintWriter::CollectStreams(streams, Some(STREAM_CAP_BYTES)),
                                |_| ExtFunctionResult::Return(MontyObject::none()),
                            ),
                            FailureOrigin::Interpreter,
                        )
                    }
                } else if suspensions > max_suspensions {
                    (
                        call.abort(
                            suspension_limit(max_suspensions),
                            PrintWriter::CollectStreams(streams, Some(STREAM_CAP_BYTES)),
                        ),
                        FailureOrigin::SuspensionLimit,
                    )
                } else {
                    (
                        call.resume_with(
                            PrintWriter::CollectStreams(streams, Some(STREAM_CAP_BYTES)),
                            |function_call| handle_os_call(function_call, workspace, handle),
                        ),
                        FailureOrigin::Interpreter,
                    )
                }
            }
            RunProgress::FunctionCall(call) => {
                suspensions += 1;
                if suspensions > max_suspensions {
                    (
                        call.abort(
                            suspension_limit(max_suspensions),
                            PrintWriter::CollectStreams(streams, Some(STREAM_CAP_BYTES)),
                        ),
                        FailureOrigin::SuspensionLimit,
                    )
                } else {
                    let name = call.function_name.clone();
                    (
                        call.resume(
                            unsupported_external(format!("external function '{name}'")),
                            PrintWriter::CollectStreams(streams, Some(STREAM_CAP_BYTES)),
                        ),
                        FailureOrigin::Interpreter,
                    )
                }
            }
            RunProgress::NameLookup(lookup) => {
                suspensions += 1;
                if suspensions > max_suspensions {
                    (
                        lookup.abort(
                            suspension_limit(max_suspensions),
                            PrintWriter::CollectStreams(streams, Some(STREAM_CAP_BYTES)),
                        ),
                        FailureOrigin::SuspensionLimit,
                    )
                } else {
                    let name = lookup.name.clone();
                    (
                        lookup.resume(
                            NameLookupResult::Error(unsupported_external(format!(
                                "external name lookup '{name}'"
                            ))),
                            PrintWriter::CollectStreams(streams, Some(STREAM_CAP_BYTES)),
                        ),
                        FailureOrigin::Interpreter,
                    )
                }
            }
            RunProgress::ResolveFutures(waiting) => {
                suspensions += 1;
                let (error, origin) = if suspensions > max_suspensions {
                    (
                        suspension_limit(max_suspensions),
                        FailureOrigin::SuspensionLimit,
                    )
                } else {
                    (
                        unsupported_external(format!(
                            "external futures {:?}",
                            waiting.pending_call_ids()
                        )),
                        FailureOrigin::Interpreter,
                    )
                };
                (
                    waiting.abort(
                        error,
                        PrintWriter::CollectStreams(streams, Some(STREAM_CAP_BYTES)),
                    ),
                    origin,
                )
            }
        };
        match next {
            Ok(next) => progress = next,
            Err(error) => return Driven::exception(error, origin),
        }
    }
}

fn suspension_limit(limit: usize) -> MontyException {
    MontyException::new(
        ExcType::RuntimeError,
        Some(format!("maximum suspension count exceeded: {limit}")),
    )
}

fn unsupported_external(operation: String) -> MontyException {
    MontyException::new(
        ExcType::RuntimeError,
        Some(format!("{operation} is not supported in this environment")),
    )
}

fn urandom(args: &UrandomArgs) -> OsResult {
    if args.size > MAX_URANDOM_BYTES {
        return Err(MontyException::new(
            ExcType::ValueError,
            Some(format!(
                "urandom size exceeds the {MAX_URANDOM_BYTES}-byte limit"
            )),
        ));
    }
    let size = usize::try_from(args.size).map_err(|_| {
        MontyException::new(
            ExcType::OverflowError,
            Some("urandom size is too large".to_string()),
        )
    })?;
    let mut bytes = vec![0_u8; size];
    getrandom::fill(&mut bytes)
        .map_err(|error| MontyException::new(ExcType::OSError, Some(error.to_string())))?;
    Ok(MontyObject::bytes(bytes))
}

/// Complete `OsFunctionCall` dispatch for Monty 1.7.0.
fn handle_os_call(
    call: OsFunctionCall,
    workspace: &mut Workspace,
    handle: &Handle,
) -> ExtFunctionResult {
    let result = match call {
        OsFunctionCall::Exists(path) => path_predicate(path, workspace, Predicate::Exists),
        OsFunctionCall::IsFile(path) => path_predicate(path, workspace, Predicate::IsFile),
        OsFunctionCall::IsDir(path) => path_predicate(path, workspace, Predicate::IsDir),
        OsFunctionCall::IsSymlink(path) => path_predicate(path, workspace, Predicate::IsSymlink),
        OsFunctionCall::ReadText(path) => {
            read_text(path.as_str(), workspace, handle).map(MontyObject::string)
        }
        OsFunctionCall::ReadBytes(path) => {
            read_bytes(path.as_str(), workspace, handle).map(MontyObject::bytes)
        }
        OsFunctionCall::Stat(path) => stat(path.as_str(), workspace),
        OsFunctionCall::Iterdir(path) => iterdir(path.as_str(), workspace),
        OsFunctionCall::Scan(args) => scan(&args, workspace),
        OsFunctionCall::Resolve(path) | OsFunctionCall::Absolute(path) => {
            absolute(path.as_str()).map(MontyObject::path)
        }
        OsFunctionCall::WriteText(args) => {
            let count = text_count(&args.data);
            write_bytes(
                args.path.as_str(),
                args.data.as_bytes(),
                workspace,
                handle,
                WriteMode::Truncate,
            )
            .map(|()| MontyObject::int(count))
        }
        OsFunctionCall::AppendText(args) => {
            let count = text_count(&args.data);
            write_bytes(
                args.path.as_str(),
                args.data.as_bytes(),
                workspace,
                handle,
                WriteMode::Append,
            )
            .map(|()| MontyObject::int(count))
        }
        OsFunctionCall::WriteBytes(args) => {
            let count = byte_count(args.data.len());
            write_bytes(
                args.path.as_str(),
                &args.data,
                workspace,
                handle,
                WriteMode::Truncate,
            )
            .map(|()| MontyObject::int(count))
        }
        OsFunctionCall::AppendBytes(args) => {
            let count = byte_count(args.data.len());
            write_bytes(
                args.path.as_str(),
                &args.data,
                workspace,
                handle,
                WriteMode::Append,
            )
            .map(|()| MontyObject::int(count))
        }
        OsFunctionCall::WriteBytesAt(args) => write_bytes_at(&args, workspace, handle),
        OsFunctionCall::Open(args) => open(args.path.as_str(), args.mode, workspace)
            .map(|()| file_handle(args.path.as_str(), args.mode)),
        OsFunctionCall::CreateExclusive(args) => create_exclusive(&args, workspace),
        OsFunctionCall::Mkdir(args) => mkdir(&args, workspace),
        OsFunctionCall::Unlink(path) => unlink(path.as_str(), workspace),
        OsFunctionCall::Rmdir(path) => rmdir(path.as_str(), workspace),
        OsFunctionCall::Rename(args) => {
            rename(args.src.as_str(), args.dst.as_str(), workspace, handle)
        }
        OsFunctionCall::Import(args) => return import(&args, workspace, handle),
        OsFunctionCall::ImportStubs(_) | OsFunctionCall::GetTypeHints(_) => {
            return call.no_handler_result();
        }
        OsFunctionCall::Getenv(args) => Ok(std::env::var(&args.key)
            .map(MontyObject::string)
            .unwrap_or(args.default)),
        OsFunctionCall::GetEnviron => Ok(MontyObject::dict(std::env::vars_os().filter_map(
            |(key, value)| {
                Some((
                    MontyObject::string(key.to_str()?.to_owned()),
                    MontyObject::string(value.to_str()?.to_owned()),
                ))
            },
        ))),
        OsFunctionCall::Urandom(args) => urandom(&args),
        OsFunctionCall::DateToday
        | OsFunctionCall::DateTimeNow(_)
        | OsFunctionCall::Time(_)
        | OsFunctionCall::Sleep(_)
        | OsFunctionCall::SystemSleep(_)
        | OsFunctionCall::AsyncSleep(_)
        | OsFunctionCall::AsyncSystemSleep(_) => {
            // Clock reads use Monty's System policy and never reach here;
            // sleeps are handled before dispatch. Keep a clear failure for a
            // policy change that would start routing them to the host.
            return ExtFunctionResult::Error(call.on_no_handler());
        }
    };
    match result {
        Ok(value) => ExtFunctionResult::Return(value),
        Err(error) => ExtFunctionResult::Error(error),
    }
}

#[derive(Clone, Copy)]
enum Predicate {
    Exists,
    IsFile,
    IsDir,
    IsSymlink,
}

fn path_predicate(
    path: monty_types::MontyPath,
    workspace: &Workspace,
    predicate: Predicate,
) -> OsResult {
    // pathlib's predicates hide malformed paths and ordinary lookup failures.
    let follow_final = !matches!(predicate, Predicate::IsSymlink);
    let answer =
        checked_path_details(path.as_str(), workspace, follow_final, true).is_ok_and(|checked| {
            if !checked.visible {
                return false;
            }
            let path = checked.path;
            let metadata = match predicate {
                Predicate::IsSymlink => workspace.overlay().symlink_metadata(&path),
                _ => workspace.overlay().metadata(&path),
            };
            match metadata {
                Ok(metadata) => match predicate {
                    Predicate::Exists => true,
                    Predicate::IsFile => metadata.is_file(),
                    Predicate::IsDir => metadata.is_dir(),
                    Predicate::IsSymlink => metadata.file_type().is_symlink(),
                },
                Err(_) => false,
            }
        });
    Ok(MontyObject::bool(answer))
}

type OsResult = Result<MontyObject, MontyException>;

fn guest_path(raw: &str) -> Result<PathBuf, MontyException> {
    if raw.len() > MAX_PATH_BYTES {
        return Err(path_error(ExcType::OSError, 36, raw));
    }
    let normalized = normalize_virtual_path(raw);
    let path = normalize_virtual(Path::new(normalized.as_ref()))
        .map_err(|_| path_error(ExcType::PermissionError, 13, raw))?;
    let components = path.components().collect::<Vec<_>>();
    if components.len() > MAX_PATH_COMPONENTS
        || components.into_iter().any(|component| {
            matches!(component, Component::Normal(part) if part.len() > MAX_COMPONENT_BYTES)
        })
    {
        return Err(path_error(ExcType::OSError, 36, raw));
    }
    Ok(path)
}

/// Reject every symlink ancestor, and the final link too when the operation
/// would follow it. HostFS itself follows links, so lexical normalization
/// alone is not a workspace boundary for reads.
fn checked_existing_path(
    raw: &str,
    workspace: &Workspace,
    follow_final: bool,
) -> Result<PathBuf, MontyException> {
    let checked = checked_path_details(raw, workspace, follow_final, true)?;
    if checked.visible {
        Ok(checked.path)
    } else {
        Err(path_error(ExcType::FileNotFoundError, 2, raw))
    }
}

fn checked_path_details(
    raw: &str,
    workspace: &Workspace,
    follow_final: bool,
    canonical_final: bool,
) -> Result<CheckedPath, MontyException> {
    let path = guest_path(raw)?;
    check_symlinks(workspace, &path, follow_final, canonical_final, raw)
}

#[derive(Debug)]
struct CheckedPath {
    path: PathBuf,
    visible: bool,
}

fn check_symlinks(
    workspace: &Workspace,
    path: &Path,
    follow_final: bool,
    canonical_final: bool,
    raw: &str,
) -> Result<CheckedPath, MontyException> {
    let overlay = workspace.overlay();
    // OverlayFS's lexical symlink checks cannot see Windows junctions or
    // other reparse points. Keep host containment in the workspace's one
    // platform-aware guard before any lower-layer operation.
    checked_host_io_path(workspace.host_root(), path, follow_final)
        .map_err(|_| path_error(ExcType::PermissionError, 13, raw))?;
    let components = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect::<Vec<_>>();
    let component_count = components.len();
    let mut current = PathBuf::from("/");
    for (index, component) in components.iter().enumerate() {
        let final_component = index + 1 == component_count;
        if final_component && !canonical_final {
            current.push(component);
        } else {
            let entries =
                effective_read_dir(overlay, &current).map_err(|error| fs_error(error, raw))?;
            let mut actual = None;
            for entry in entries {
                let entry = entry.map_err(|error| fs_error(error, raw))?;
                let name = entry.file_name();
                let exact = name == *component;
                #[cfg(windows)]
                let same_name = exact
                    || name.to_string_lossy().to_lowercase()
                        == component.to_string_lossy().to_lowercase();
                #[cfg(not(windows))]
                let same_name = exact;
                if same_name {
                    actual = Some(entry.path);
                    if exact {
                        break;
                    }
                }
            }
            let Some(actual) = actual else {
                current.push(component);
                for remaining in components.iter().skip(index + 1) {
                    current.push(remaining);
                }
                return Ok(CheckedPath {
                    path: current,
                    visible: false,
                });
            };
            current = actual;
        }
        let metadata = match overlay.symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(FsError::EntryNotFound | FsError::BaseNotDirectory) => {
                return Ok(CheckedPath {
                    path: current,
                    visible: false,
                });
            }
            Err(error) => return Err(fs_error(error, raw)),
        };
        if metadata.file_type().is_symlink() && (!final_component || follow_final) {
            return Err(path_error(ExcType::PermissionError, 13, raw));
        }
    }
    Ok(CheckedPath {
        path: current,
        visible: true,
    })
}

fn absolute(raw: &str) -> Result<String, MontyException> {
    let path = guest_path(raw)?;
    posix_path(&path).ok_or_else(|| path_error(ExcType::PermissionError, 13, raw))
}

fn posix_path(path: &Path) -> Option<String> {
    let mut result = String::new();
    for component in path.components() {
        match component {
            Component::RootDir => result.push('/'),
            Component::Normal(part) => {
                if result.len() > 1 {
                    result.push('/');
                }
                result.push_str(part.to_str()?);
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(result)
}

fn reject_root(path: &Path, raw: &str) -> Result<(), MontyException> {
    if path == Path::new("/") {
        Err(path_error(ExcType::PermissionError, 13, raw))
    } else {
        Ok(())
    }
}

fn open_file(
    raw: &str,
    workspace: &Workspace,
    configure: impl for<'a, 'b> FnOnce(
        &'a mut virtual_fs::OpenOptions<'b>,
    ) -> &'a mut virtual_fs::OpenOptions<'b>,
) -> Result<Box<dyn virtual_fs::VirtualFile + Send + Sync>, MontyException> {
    let checked = checked_path_details(raw, workspace, true, true)?;
    let path = checked.path;
    let mut options = workspace.overlay().new_open_options();
    configure(&mut options);
    let config = options.get_config();
    if !checked.visible && !config.create && !config.create_new {
        return Err(path_error(ExcType::FileNotFoundError, 2, raw));
    }
    if checked.visible {
        let metadata = workspace
            .overlay()
            .metadata(&path)
            .map_err(|error| fs_error(error, raw))?;
        if metadata.is_dir() {
            return Err(path_error(ExcType::IsADirectoryError, 21, raw));
        }
        if !metadata.is_file() {
            return Err(path_error(ExcType::PermissionError, 13, raw));
        }
    }
    options.open(&path).map_err(|error| fs_error(error, raw))
}

fn read_bytes(
    raw: &str,
    workspace: &Workspace,
    handle: &Handle,
) -> Result<Vec<u8>, MontyException> {
    let mut file = open_file(raw, workspace, |options| options.read(true))?;
    let mut bytes = Vec::new();
    {
        let mut bounded = (&mut file).take(MAX_FILE_BYTES + 1);
        handle
            .block_on(bounded.read_to_end(&mut bytes))
            .map_err(|error| io_error(error, raw))?;
    }
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_FILE_BYTES {
        return Err(MontyException::new(
            ExcType::MemoryError,
            Some(format!("file exceeds the {MAX_FILE_BYTES}-byte read limit")),
        ));
    }
    // MemFS `ArcFile` handles can share their backing cursor with later
    // copy-on-write readers. Leave it rewindable for change-set planning.
    handle
        .block_on(file.seek(std::io::SeekFrom::Start(0)))
        .map_err(|error| io_error(error, raw))?;
    Ok(bytes)
}

fn read_text(raw: &str, workspace: &Workspace, handle: &Handle) -> Result<String, MontyException> {
    let bytes = read_bytes(raw, workspace, handle)?;
    String::from_utf8(bytes).map_err(|error| {
        let utf8 = error.utf8_error();
        let start = utf8.valid_up_to();
        let end = utf8
            .error_len()
            .map_or(error.as_bytes().len(), |len| start + len);
        let first = error.as_bytes().get(start).copied().unwrap_or_default();
        let reason = utf8_error_reason(first, utf8.error_len());
        MontyException::new(
            ExcType::UnicodeDecodeError,
            Some(unicode_decode_error_msg("utf-8", first, start, end, reason)),
        )
        .with_data(UnicodeErrorData::decode(
            "utf-8",
            error.as_bytes(),
            start,
            end,
            reason,
        ))
    })
}

#[derive(Clone, Copy)]
enum WriteMode {
    Truncate,
    Append,
}

fn write_bytes(
    raw: &str,
    data: &[u8],
    workspace: &Workspace,
    handle: &Handle,
    mode: WriteMode,
) -> Result<(), MontyException> {
    if u64::try_from(data.len()).unwrap_or(u64::MAX) > MAX_FILE_BYTES {
        return Err(file_too_large());
    }
    match mode {
        WriteMode::Truncate => remove_for_truncate(raw, workspace)?,
        WriteMode::Append => {
            let final_len = existing_file_len(raw, workspace)?
                .saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
            if final_len > MAX_FILE_BYTES {
                return Err(file_too_large());
            }
        }
    }
    let mut file = open_file(raw, workspace, |options| match mode {
        WriteMode::Truncate => options.write(true).create(true).truncate(true),
        WriteMode::Append => options.append(true).create(true),
    })?;
    handle
        .block_on(file.write_all(data))
        .map_err(|error| io_error(error, raw))?;
    handle
        .block_on(file.flush())
        .map_err(|error| io_error(error, raw))
}

fn write_bytes_at(
    args: &monty_types::WriteBytesAtArgs,
    workspace: &Workspace,
    handle: &Handle,
) -> OsResult {
    let raw = args.path.as_str();
    args.validate().map_err(value_error)?;
    let previous_len = existing_file_len(raw, workspace)?;
    let final_len = previous_len.max(
        args.offset
            .saturating_add(u64::try_from(args.data.len()).unwrap_or(u64::MAX)),
    );
    if final_len > MAX_FILE_BYTES {
        return Err(file_too_large());
    }
    let mut file = open_file(raw, workspace, |options| options.write(true))?;
    let length = file.size();
    if !args.data.is_empty() && args.offset > length {
        return Err(value_error("write offset is past the end of the file"));
    }
    if !args.data.is_empty() {
        handle
            .block_on(file.seek(std::io::SeekFrom::Start(args.offset)))
            .map_err(|error| io_error(error, raw))?;
        handle
            .block_on(file.write_all(&args.data))
            .map_err(|error| io_error(error, raw))?;
        handle
            .block_on(file.flush())
            .map_err(|error| io_error(error, raw))?;
    }
    Ok(MontyObject::int(byte_count(args.data.len())))
}

fn open(raw: &str, mode: FileMode, workspace: &Workspace) -> Result<(), MontyException> {
    if mode.truncate() {
        remove_for_truncate(raw, workspace)?;
    } else if mode.is_append() && existing_file_len(raw, workspace)? > MAX_FILE_BYTES {
        return Err(file_too_large());
    }
    open_file(raw, workspace, |options| match mode {
        FileMode::Read(_) | FileMode::ReadUpdate(_) => {
            options.read(mode.readable()).write(mode.writable())
        }
        FileMode::Write(_) | FileMode::WriteUpdate(_) => options
            .read(mode.readable())
            .write(true)
            .create(true)
            .truncate(true),
        FileMode::Append(_) | FileMode::AppendUpdate(_) => {
            options.read(mode.readable()).append(true).create(true)
        }
    })?;
    Ok(())
}

fn existing_file_len(raw: &str, workspace: &Workspace) -> Result<u64, MontyException> {
    let checked = checked_path_details(raw, workspace, true, true)?;
    if !checked.visible {
        return Ok(0);
    }
    let metadata = workspace
        .overlay()
        .metadata(&checked.path)
        .map_err(|error| fs_error(error, raw))?;
    if metadata.is_dir() {
        Err(path_error(ExcType::IsADirectoryError, 21, raw))
    } else if !metadata.is_file() {
        Err(path_error(ExcType::PermissionError, 13, raw))
    } else {
        Ok(metadata.len())
    }
}

fn file_too_large() -> MontyException {
    MontyException::new(
        ExcType::MemoryError,
        Some(format!(
            "file operation exceeds the {MAX_FILE_BYTES}-byte staging limit"
        )),
    )
}

/// Replace a lower file with a fresh upper file rather than asking
/// virtual-fs's lazy COW handle to truncate synchronously (which would try to
/// truncate its read-only lower handle instead).
fn remove_for_truncate(raw: &str, workspace: &Workspace) -> Result<(), MontyException> {
    let checked = checked_path_details(raw, workspace, true, true)?;
    if !checked.visible {
        return Ok(());
    }
    let metadata = workspace
        .overlay()
        .metadata(&checked.path)
        .map_err(|error| fs_error(error, raw))?;
    if metadata.is_dir() {
        Err(path_error(ExcType::IsADirectoryError, 21, raw))
    } else if !metadata.is_file() {
        Err(path_error(ExcType::PermissionError, 13, raw))
    } else {
        workspace
            .overlay()
            .remove_file(&checked.path)
            .map_err(|error| fs_error(error, raw))
    }
}

fn create_exclusive(
    args: &monty_types::CreateExclusiveCallArgs,
    workspace: &Workspace,
) -> OsResult {
    args.validate().map_err(value_error)?;
    let raw = args.path.as_str();
    let checked = checked_path_details(raw, workspace, false, true)?;
    if checked.visible {
        return Err(path_error(ExcType::FileExistsError, 17, raw));
    }
    open_file(raw, workspace, |options| {
        options
            .read(args.mode.readable())
            .write(true)
            .create_new(true)
    })?;
    Ok(file_handle(raw, args.mode))
}

fn file_handle(raw: &str, mode: FileMode) -> MontyObject {
    MontyObject::file_handle(MontyFileHandle {
        path: normalize_virtual_path(raw).into_owned(),
        mode,
        position: 0,
    })
}

fn mkdir(args: &monty_types::MkdirCallArgs, workspace: &Workspace) -> OsResult {
    let raw = args.path.as_str();
    let checked = checked_path_details(raw, workspace, false, true)?;
    let path = checked.path;
    if checked.visible {
        let metadata = workspace
            .overlay()
            .symlink_metadata(&path)
            .map_err(|error| fs_error(error, raw))?;
        if metadata.is_dir() && !metadata.file_type().is_symlink() && args.exist_ok {
            return Ok(MontyObject::none());
        }
        return Err(path_error(ExcType::FileExistsError, 17, raw));
    }
    let mut ancestors = path
        .ancestors()
        .filter(|ancestor| *ancestor != Path::new("/"))
        .map(Path::to_path_buf)
        .collect::<Vec<_>>();
    ancestors.reverse();
    let mut created = Vec::new();
    for ancestor in ancestors {
        match workspace.overlay().primary().symlink_metadata(&ancestor) {
            Ok(_) => {}
            Err(FsError::EntryNotFound | FsError::BaseNotDirectory) => {
                // Every host read needed for recreation whiteouts happens
                // before mkdir mutates the upper.
                let lower_children = moved_lower_children(workspace, &ancestor)?;
                created.push((ancestor, lower_children));
            }
            Err(error) => return Err(fs_error(error, raw)),
        }
    }
    let result = if args.parents {
        // OverlayFS can mistake a merged lower child for an already-created
        // parent and skip its upper entry. Materialize every requested
        // ancestor explicitly so descendant whiteouts have a real parent.
        for (directory, _) in &created {
            remove_whiteout(workspace, directory)?;
        }
        virtual_fs::create_dir_all(workspace.overlay().primary(), &path)
    } else {
        workspace.overlay().create_dir(&path)
    };
    result.map_err(|error| fs_error(error, raw))?;
    for (_, lower_children) in created {
        for child in lower_children {
            match workspace.overlay().primary().symlink_metadata(&child) {
                Ok(_) => continue,
                Err(FsError::EntryNotFound | FsError::BaseNotDirectory) => {}
                Err(error) => return Err(fs_error(error, raw)),
            }
            create_whiteout(workspace, &child)?;
        }
    }
    Ok(MontyObject::none())
}

fn unlink(raw: &str, workspace: &Workspace) -> OsResult {
    let path = checked_existing_path(raw, workspace, false)?;
    reject_root(&path, raw)?;
    let metadata = workspace
        .overlay()
        .symlink_metadata(&path)
        .map_err(|error| fs_error(error, raw))?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        return Err(path_error(ExcType::IsADirectoryError, 21, raw));
    }
    match workspace.overlay().primary().remove_file(&path) {
        Ok(()) | Err(FsError::EntryNotFound | FsError::BaseNotDirectory) => {}
        Err(error) => return Err(fs_error(error, raw)),
    }
    create_whiteout(workspace, &path)?;
    Ok(MontyObject::none())
}

fn rmdir(raw: &str, workspace: &Workspace) -> OsResult {
    let path = checked_existing_path(raw, workspace, false)?;
    reject_root(&path, raw)?;
    let metadata = workspace
        .overlay()
        .symlink_metadata(&path)
        .map_err(|error| fs_error(error, raw))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(path_error(ExcType::NotADirectoryError, 20, raw));
    }
    let mut entries =
        effective_read_dir(workspace.overlay(), &path).map_err(|error| fs_error(error, raw))?;
    if entries.next().is_some() {
        return Err(path_error(ExcType::OSError, 39, raw));
    }
    clear_primary_tree(workspace, &path)?;
    create_whiteout(workspace, &path)?;
    Ok(MontyObject::none())
}

fn rename(src: &str, dst: &str, workspace: &mut Workspace, handle: &Handle) -> OsResult {
    let src_path = checked_existing_path(src, workspace, false)?;
    let destination_check = checked_path_details(dst, workspace, false, false)?;
    let dst_path = destination_check.path;
    reject_root(&src_path, src)?;
    reject_root(&dst_path, dst)?;
    if dst_path.starts_with(&src_path) && dst_path != src_path {
        return Err(value_error("cannot rename a directory into itself"));
    }
    let source = workspace
        .overlay()
        .symlink_metadata(&src_path)
        .map_err(|error| fs_error(error, src))?;
    if source.file_type().is_symlink() || (!source.is_dir() && !source.is_file()) {
        return Err(path_error(ExcType::PermissionError, 13, src));
    }
    if source.is_file() && source.len() > MAX_FILE_BYTES {
        return Err(file_too_large());
    }
    if src_path == dst_path {
        return Ok(MontyObject::none());
    }
    if destination_check.visible {
        let destination = workspace
            .overlay()
            .symlink_metadata(&dst_path)
            .map_err(|error| fs_error(error, dst))?;
        if destination.file_type().is_symlink() {
            return Err(path_error(ExcType::PermissionError, 13, dst));
        }
        match (source.is_dir(), destination.is_dir()) {
            (false, true) => return Err(path_error(ExcType::IsADirectoryError, 21, dst)),
            (true, false) => return Err(path_error(ExcType::FileExistsError, 17, dst)),
            _ => {}
        }
    }

    if source.is_dir() {
        rename_directory(&src_path, &dst_path, workspace, handle)?;
    } else {
        handle
            .block_on(workspace.overlay().rename(&src_path, &dst_path))
            .map_err(|error| fs_error(error, src))?;
    }
    if let Err(error) = workspace.record_rename(&src_path, &dst_path) {
        rename_journal_failed(error);
    }
    Ok(MontyObject::none())
}

#[allow(clippy::panic)]
fn rename_journal_failed(error: crate::workspace::WorkspaceError) -> ! {
    // Both paths already passed guest normalization. A journal error after
    // staging is therefore a bug, not a Python-visible failed rename.
    panic!("failed to journal a normalized staged rename: {error}")
}

/// virtual-fs 0.706's lower-layer rename only copies files. Materialize a
/// directory tree in the upper, then white out the source, all without host
/// mutation. Reads and every destination kind are validated before the first
/// staged write. The commit then touches only the memory upper, with no host
/// operations that can fail midway; a commit failure is an internal invariant
/// breach and cannot become a Python exception with a partial destination.
fn rename_directory(
    src: &Path,
    dst: &Path,
    workspace: &Workspace,
    handle: &Handle,
) -> Result<(), MontyException> {
    let mut tree = Vec::new();
    let mut pending = vec![src.to_path_buf()];
    while let Some(path) = pending.pop() {
        let raw = posix_path(&path).ok_or_else(|| path_error(ExcType::PermissionError, 13, "/"))?;
        // Traversal discovers descendants dynamically; each one needs the
        // same host containment check as the original source before metadata
        // or directory contents are read through a junction/reparse point.
        checked_host_io_path(workspace.host_root(), &path, true)
            .map_err(|_| path_error(ExcType::PermissionError, 13, &raw))?;
        let metadata = workspace
            .overlay()
            .symlink_metadata(&path)
            .map_err(|error| fs_error(error, &raw))?;
        if metadata.file_type().is_symlink() {
            return Err(path_error(ExcType::PermissionError, 13, &raw));
        }
        if metadata.is_dir() {
            tree.push((path.clone(), true));
            let entries = effective_read_dir(workspace.overlay(), &path)
                .map_err(|error| fs_error(error, &raw))?;
            for entry in entries {
                let entry = entry.map_err(|error| fs_error(error, &raw))?;
                pending.push(entry.path);
                if tree.len().saturating_add(pending.len()) > MAX_DIRECTORY_ENTRIES {
                    return Err(MontyException::new(
                        ExcType::MemoryError,
                        Some(format!(
                            "directory rename exceeds {MAX_DIRECTORY_ENTRIES} entries"
                        )),
                    ));
                }
            }
        } else if metadata.is_file() {
            tree.push((path, false));
        } else {
            return Err(path_error(ExcType::PermissionError, 13, &raw));
        }
    }

    let mut entries = Vec::with_capacity(tree.len());
    for (source, is_directory) in tree {
        let relative = source
            .strip_prefix(src)
            .map_err(|_| value_error("directory rename source escaped its tree"))?;
        let destination = posix_path(&dst.join(relative))
            .ok_or_else(|| value_error("invalid rename destination"))?;
        let checked = checked_path_details(&destination, workspace, false, false)?;
        if checked.visible {
            let metadata = workspace
                .overlay()
                .symlink_metadata(&checked.path)
                .map_err(|error| fs_error(error, &destination))?;
            if metadata.file_type().is_symlink() {
                return Err(path_error(ExcType::PermissionError, 13, &destination));
            }
            match (is_directory, metadata.is_dir()) {
                (true, false) => {
                    return Err(path_error(ExcType::FileExistsError, 17, &destination));
                }
                (false, true) => {
                    return Err(path_error(ExcType::IsADirectoryError, 21, &destination));
                }
                (false, false) if !metadata.is_file() => {
                    return Err(path_error(ExcType::PermissionError, 13, &destination));
                }
                _ => {}
            }
        }
        let data = if is_directory {
            None
        } else {
            let source = posix_path(&source).ok_or_else(|| value_error("invalid rename source"))?;
            Some(read_bytes(&source, workspace, handle)?)
        };
        entries.push(DirectoryRenameEntry {
            destination: checked.path,
            is_directory,
            data,
        });
    }
    entries.sort_by_key(|entry| entry.destination.components().count());

    if let Err(error) = materialize_directory_rename(src, workspace, handle, entries) {
        prevalidated_directory_rename_failed(error);
    }
    Ok(())
}

#[allow(clippy::panic)]
fn prevalidated_directory_rename_failed(error: MontyException) -> ! {
    panic!("prevalidated memory-only directory rename failed: {error}")
}

struct DirectoryRenameEntry {
    destination: PathBuf,
    is_directory: bool,
    data: Option<Vec<u8>>,
}

fn materialize_directory_rename(
    src: &Path,
    workspace: &Workspace,
    handle: &Handle,
    entries: Vec<DirectoryRenameEntry>,
) -> Result<(), MontyException> {
    let primary = workspace.overlay().primary();
    for entry in entries.iter().filter(|entry| entry.is_directory) {
        prepare_primary_directory(workspace, &entry.destination)?;
    }
    for entry in entries.into_iter().filter(|entry| !entry.is_directory) {
        let raw = posix_path(&entry.destination)
            .ok_or_else(|| value_error("invalid rename destination"))?;
        remove_whiteout(workspace, &entry.destination)?;
        let mut file = primary
            .new_open_options()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&entry.destination)
            .map_err(|error| fs_error(error, &raw))?;
        let data = entry
            .data
            .ok_or_else(|| value_error("rename file has no staged contents"))?;
        handle
            .block_on(file.write_all(&data))
            .map_err(|error| io_error(error, &raw))?;
        handle
            .block_on(file.flush())
            .map_err(|error| io_error(error, &raw))?;
    }
    clear_primary_tree(workspace, src)?;
    create_whiteout(workspace, src)
}

/// Create a destination using only the already-validated memory upper. In
/// particular, do not repeat OverlayFS operations that could read a changing
/// host lower after earlier destination entries had already been committed.
fn prepare_primary_directory(workspace: &Workspace, path: &Path) -> Result<(), MontyException> {
    let mut ancestors = path
        .ancestors()
        .filter(|ancestor| *ancestor != Path::new("/"))
        .map(Path::to_path_buf)
        .collect::<Vec<_>>();
    ancestors.reverse();
    for ancestor in ancestors {
        remove_whiteout(workspace, &ancestor)?;
    }
    virtual_fs::create_dir_all(workspace.overlay().primary(), path)
        .map_err(|error| fs_error(error, "rename destination"))
}

/// Remove actual upper entries, including whiteout marker files left by
/// earlier staged deletes. OverlayFS cannot do this itself: it tries to add a
/// directory whiteout before removing that directory from the primary.
fn clear_primary_tree(workspace: &Workspace, root: &Path) -> Result<(), MontyException> {
    let primary = workspace.overlay().primary();
    let mut tree = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = match primary.symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(FsError::EntryNotFound | FsError::BaseNotDirectory) => continue,
            Err(error) => return Err(fs_error(error, "rename source")),
        };
        if metadata.is_dir() {
            tree.push((path.clone(), true));
            let entries = match primary.read_dir(&path) {
                Ok(entries) => entries,
                Err(FsError::EntryNotFound | FsError::BaseNotDirectory) => continue,
                Err(error) => return Err(fs_error(error, "rename source")),
            };
            for entry in entries {
                let entry = entry.map_err(|error| fs_error(error, "rename source"))?;
                pending.push(entry.path);
            }
        } else {
            tree.push((path, false));
        }
    }
    tree.sort_by(|(left, _), (right, _)| {
        right.components().count().cmp(&left.components().count())
    });
    for (path, is_directory) in tree {
        let result = if is_directory {
            primary.remove_dir(&path)
        } else {
            primary.remove_file(&path)
        };
        match result {
            Ok(()) | Err(FsError::EntryNotFound | FsError::BaseNotDirectory) => {}
            Err(error) => return Err(fs_error(error, "rename source")),
        }
    }
    Ok(())
}

fn whiteout_marker(path: &Path) -> Result<PathBuf, MontyException> {
    let name = path
        .file_name()
        .ok_or_else(|| value_error("cannot white out the workspace root"))?;
    let parent = path
        .parent()
        .ok_or_else(|| value_error("whiteout has no parent directory"))?;
    Ok(parent.join(format!(".wh.{}", name.to_string_lossy())))
}

fn create_whiteout(workspace: &Workspace, path: &Path) -> Result<(), MontyException> {
    let marker = whiteout_marker(path)?;
    let parent = marker
        .parent()
        .ok_or_else(|| value_error("whiteout has no parent directory"))?;
    let primary = workspace.overlay().primary();
    virtual_fs::create_dir_all(primary, parent)
        .map_err(|error| fs_error(error, "rename source"))?;
    primary
        .new_open_options()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&marker)
        .map_err(|error| fs_error(error, "rename source"))?;
    Ok(())
}

fn remove_whiteout(workspace: &Workspace, path: &Path) -> Result<(), MontyException> {
    let marker = whiteout_marker(path)?;
    match workspace.overlay().primary().remove_file(&marker) {
        Ok(()) | Err(FsError::EntryNotFound | FsError::BaseNotDirectory) => Ok(()),
        Err(error) => Err(fs_error(error, "whiteout")),
    }
}

/// Recreating a directory below a moved source must not merge the old lower
/// children back into the new upper directory. Capture each direct lower
/// child before mkdir; the caller whites them out after creation. If Python
/// later recreates one of those children as a directory, this same rule adds
/// the next level's whiteouts at that time.
fn moved_lower_children(
    workspace: &Workspace,
    path: &Path,
) -> Result<Vec<PathBuf>, MontyException> {
    if !workspace
        .renames
        .iter()
        .rev()
        .any(|record| path.starts_with(&record.from))
    {
        return Ok(Vec::new());
    }
    let raw = posix_path(path).ok_or_else(|| value_error("invalid recreated directory"))?;
    let host_path = checked_host_io_path(workspace.host_root(), path, true)
        .map_err(|_| path_error(ExcType::PermissionError, 13, &raw))?;
    let entries = match std::fs::read_dir(host_path) {
        Ok(entries) => entries,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(io_error(error, &raw)),
    };
    entries
        .map(|entry| {
            entry
                .map(|entry| path.join(entry.file_name()))
                .map_err(|error| io_error(error, &raw))
        })
        .collect()
}

fn stat(raw: &str, workspace: &Workspace) -> OsResult {
    let path = checked_existing_path(raw, workspace, true)?;
    let metadata = workspace
        .overlay()
        .metadata(&path)
        .map_err(|error| fs_error(error, raw))?;
    let mtime = metadata.modified() as f64 / 1_000_000_000.0;
    let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
    Ok(if metadata.is_dir() {
        dir_stat(0o755, mtime)
    } else if metadata.file_type().is_symlink() {
        symlink_stat(0o777, mtime)
    } else {
        file_stat(0o644, size, mtime)
    })
}

fn iterdir(raw: &str, workspace: &Workspace) -> OsResult {
    let path = checked_existing_path(raw, workspace, true)?;
    let metadata = workspace
        .overlay()
        .metadata(&path)
        .map_err(|error| fs_error(error, raw))?;
    if !metadata.is_dir() {
        return Err(path_error(ExcType::NotADirectoryError, 20, raw));
    }
    let entries =
        effective_read_dir(workspace.overlay(), &path).map_err(|error| fs_error(error, raw))?;
    let mut result = Vec::new();
    for entry in entries {
        if result.len() >= MAX_DIRECTORY_ENTRIES {
            return Err(MontyException::new(
                ExcType::MemoryError,
                Some(format!(
                    "directory listing exceeds {MAX_DIRECTORY_ENTRIES} entries"
                )),
            ));
        }
        let entry = entry.map_err(|error| fs_error(error, raw))?;
        let path = posix_path(&entry.path).ok_or_else(|| path_error(ExcType::OSError, 0, raw))?;
        result.push(MontyObject::path(path));
    }
    Ok(MontyObject::list(result))
}

fn import(args: &ImportArgs, workspace: &Workspace, handle: &Handle) -> ExtFunctionResult {
    find_module_file(args, |path| match read_text(path, workspace, handle) {
        Ok(source) => ModuleRead::Text(source),
        Err(error) => ModuleRead::from_exception(error),
    })
    .unwrap_or_else(|| ExtFunctionResult::NotFound(monty_types::IMPORT_CALL.to_owned()))
}

fn scan(args: &ScanArgs, workspace: &Workspace) -> OsResult {
    let root = absolute(args.path.as_str())?;
    let mut source = OverlayScanSource {
        workspace,
        root,
        visits: 0,
        charged: 0,
    };
    match collect_scan(args, &mut source)? {
        Some(reply) => Ok(reply.into_object()),
        None => Err(path_error(
            ExcType::FileNotFoundError,
            2,
            args.path.as_str(),
        )),
    }
}

struct OverlayScanSource<'a> {
    workspace: &'a Workspace,
    root: String,
    visits: usize,
    charged: usize,
}

impl OverlayScanSource<'_> {
    fn path(&self, relative: &str) -> Option<PathBuf> {
        let joined = if self.root == "/" {
            format!("/{relative}")
        } else if relative.is_empty() {
            self.root.clone()
        } else {
            format!("{}/{relative}", self.root)
        };
        let normalized = normalize_virtual_path(&joined).into_owned();
        let inside = self.root == "/"
            || normalized == self.root
            || normalized.starts_with(&format!("{}/", self.root));
        inside.then(|| guest_path(&normalized).ok()).flatten()
    }

    fn info(&self, relative: &str) -> Result<Option<EntryInfo>, MontyException> {
        let Some(path) = self.path(relative) else {
            return Ok(None);
        };
        let checked = check_symlinks(self.workspace, &path, false, true, &self.root)?;
        if !checked.visible {
            return Ok(None);
        }
        let path = checked.path;
        let link = match self.workspace.overlay().symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(FsError::EntryNotFound | FsError::BaseNotDirectory) => return Ok(None),
            Err(error) => return Err(fs_error(error, &self.root)),
        };
        let is_symlink = link.file_type().is_symlink();
        Ok(Some(EntryInfo {
            is_dir: !is_symlink && link.is_dir(),
            is_file: !is_symlink && link.is_file(),
            is_symlink,
        }))
    }
}

impl ScanSource for OverlayScanSource<'_> {
    type Error = MontyException;

    fn list(&mut self, dir: &str) -> Result<Option<Listing>, Self::Error> {
        let Some(path) = self.path(dir) else {
            return Ok(None);
        };
        let checked = check_symlinks(self.workspace, &path, false, true, &self.root)?;
        if !checked.visible {
            return Ok(None);
        }
        let entries = match effective_read_dir(self.workspace.overlay(), &checked.path) {
            Ok(entries) => entries,
            Err(_) => return Ok(None),
        };
        let mut result = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                return Ok(None);
            };
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let relative = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            let Some(info) = self.info(&relative)? else {
                continue;
            };
            result.push((name, info));
        }
        Ok(Some(Arc::from(result)))
    }

    fn lookup(&mut self, path: &str) -> Result<Option<EntryInfo>, Self::Error> {
        self.info(path)
    }

    fn visit(&mut self) -> Result<(), Self::Error> {
        self.visits = self.visits.saturating_add(1);
        if self.visits > MAX_SCAN_VISITS {
            Err(unsupported_external(format!(
                "directory scan exceeded {MAX_SCAN_VISITS} visits"
            )))
        } else {
            Ok(())
        }
    }

    fn charge(&mut self, bytes: usize) -> Result<(), Self::Error> {
        self.charged = self.charged.saturating_add(bytes);
        if self.charged > MAX_SCAN_BYTES {
            Err(MontyException::new(
                ExcType::MemoryError,
                Some(format!("directory scan exceeded {MAX_SCAN_BYTES} bytes")),
            ))
        } else {
            Ok(())
        }
    }

    fn match_capacity(&self) -> usize {
        MAX_SCAN_VISITS
    }
}

fn text_count(text: &str) -> i64 {
    i64::try_from(text.chars().count()).unwrap_or(i64::MAX)
}

fn byte_count(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

fn value_error(message: impl Into<String>) -> MontyException {
    MontyException::new(ExcType::ValueError, Some(message.into()))
}

fn io_error(error: std::io::Error, path: &str) -> MontyException {
    fs_error(FsError::from(error), path)
}

fn fs_error(error: FsError, path: &str) -> MontyException {
    let (kind, errno) = match error {
        FsError::EntryNotFound => (ExcType::FileNotFoundError, 2),
        FsError::BaseNotDirectory => (ExcType::NotADirectoryError, 20),
        FsError::NotAFile => (ExcType::IsADirectoryError, 21),
        FsError::AlreadyExists => (ExcType::FileExistsError, 17),
        FsError::PermissionDenied | FsError::Unsupported => (ExcType::PermissionError, 13),
        FsError::DirectoryNotEmpty => (ExcType::OSError, 39),
        FsError::CrossesDevices => (ExcType::OSError, 18),
        FsError::InvalidInput | FsError::InvalidData => (ExcType::ValueError, 22),
        FsError::StorageFull => (ExcType::OSError, 28),
        FsError::TimedOut => (ExcType::TimeoutError, 110),
        _ => (ExcType::OSError, 5),
    };
    path_error(kind, errno, path)
}

fn path_error(kind: ExcType, errno: i32, path: &str) -> MontyException {
    let description = match kind {
        ExcType::FileNotFoundError => "No such file or directory",
        ExcType::NotADirectoryError => "Not a directory",
        ExcType::IsADirectoryError => "Is a directory",
        ExcType::FileExistsError => "File exists",
        ExcType::PermissionError => "Permission denied",
        ExcType::TimeoutError => "Operation timed out",
        ExcType::ValueError => "Invalid argument",
        ExcType::OSError if errno == 36 => "File name too long",
        ExcType::OSError if errno == 39 => "Directory not empty",
        ExcType::OSError if errno == 18 => "Invalid cross-device link",
        ExcType::OSError if errno == 28 => "No space left on device",
        _ => "I/O error",
    };
    MontyException::new(
        kind,
        Some(format!(
            "[Errno {errno}] {description}: {}",
            StringRepr(path)
        )),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, Instant},
    };

    use monty_types::{
        CreateExclusiveCallArgs, ExcType, ExtFunctionResult, FileMode, MontyPath, OsFunctionCall,
    };
    use tabit_ext_sdk::ModificationDecision;

    use super::{Execution, default_limits, execute, execute_with_limits, handle_os_call};
    use crate::{
        changes::{EffectiveChange, EntryKind, WriteKind},
        workspace::Workspace,
    };

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "tabit-python-runtime-{label}-{}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, relative: &str, data: &[u8]) {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, data).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run(temp: &TempDir, code: &str) -> Execution {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let workspace = Workspace::new(&temp.0, runtime.handle().clone()).unwrap();
        execute(code.to_owned(), workspace, runtime.handle().clone()).unwrap()
    }

    fn allow_all(execution: Execution) {
        let changes = execution.into_change_set();
        let decisions = vec![ModificationDecision::Allow; changes.authorization_paths().len()];
        changes.apply(decisions).unwrap();
    }

    #[test]
    fn evaluates_expressions_and_captures_both_streams() {
        let temp = TempDir::new("expression");
        let execution = run(
            &temp,
            "import sys\nprint('answer', 40 + 2)\nprint('warning', file=sys.stderr)\n40 + 2",
        );
        assert_eq!(execution.stdout, "answer 42\n");
        assert_eq!(execution.stderr, "warning\n");
        assert_eq!(execution.outcome, "42");
        assert!(execution.change_set().is_empty());
    }

    #[test]
    fn reads_and_writes_only_the_overlay_until_authorized() {
        let temp = TempDir::new("staged-write");
        temp.write("input.txt", b"before");
        let execution = run(
            &temp,
            "from pathlib import Path\nold = Path('/input.txt').read_text()\ncount = Path('/output.txt').write_text(old + ':after')\n(old, count)",
        );
        assert_eq!(execution.outcome, "('before', 12)");
        assert_eq!(std::fs::read(temp.0.join("input.txt")).unwrap(), b"before");
        assert!(!temp.0.join("output.txt").exists());
        assert!(
            execution
                .change_set()
                .changes()
                .contains(&EffectiveChange::Write {
                    path: PathBuf::from("/output.txt"),
                    kind: WriteKind::Create,
                })
        );
        allow_all(execution);
        assert_eq!(
            std::fs::read(temp.0.join("output.txt")).unwrap(),
            b"before:after"
        );
    }

    #[test]
    fn exception_retains_output_and_staged_changes() {
        let temp = TempDir::new("exception");
        let execution = run(
            &temp,
            "from pathlib import Path\nprint('before failure')\nPath('/partial.txt').write_text('kept')\nraise ValueError('boom')",
        );
        assert_eq!(execution.stdout, "before failure\n");
        assert!(
            execution.outcome.contains("ValueError: boom"),
            "{}",
            execution.outcome
        );
        assert!(!temp.0.join("partial.txt").exists());
        assert!(
            execution
                .change_set()
                .changes()
                .contains(&EffectiveChange::Write {
                    path: PathBuf::from("/partial.txt"),
                    kind: WriteKind::Create,
                })
        );
    }

    #[test]
    fn rename_is_journaled_as_a_move() {
        let temp = TempDir::new("rename");
        temp.write("old.txt", b"contents");
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/old.txt').rename('/new.txt')\nPath('/new.txt').read_text()",
        );
        assert_eq!(execution.outcome, "'contents'");
        assert_eq!(std::fs::read(temp.0.join("old.txt")).unwrap(), b"contents");
        assert!(!temp.0.join("new.txt").exists());
        assert_eq!(
            execution.change_set().changes(),
            &[EffectiveChange::Move {
                from: PathBuf::from("/old.txt"),
                to: PathBuf::from("/new.txt"),
                kind: EntryKind::File,
            }]
        );
        allow_all(execution);
        assert!(!temp.0.join("old.txt").exists());
        assert_eq!(std::fs::read(temp.0.join("new.txt")).unwrap(), b"contents");
    }

    #[test]
    fn truncating_writes_and_open_truncate_existing_host_files() {
        let temp = TempDir::new("truncate-lower");
        temp.write("bytes.bin", b"abcdef");
        temp.write("text.txt", b"old text");
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/bytes.bin').write_bytes(b'XY')\nPath('/text.txt').open('w').close()",
        );
        assert!(
            !execution.outcome.contains("Error"),
            "{}",
            execution.outcome
        );
        assert_eq!(std::fs::read(temp.0.join("bytes.bin")).unwrap(), b"abcdef");
        assert_eq!(std::fs::read(temp.0.join("text.txt")).unwrap(), b"old text");
        allow_all(execution);
        assert_eq!(std::fs::read(temp.0.join("bytes.bin")).unwrap(), b"XY");
        assert_eq!(std::fs::read(temp.0.join("text.txt")).unwrap(), b"");
    }

    #[test]
    fn truncating_writes_enforce_the_size_limit_before_staging_a_delete() {
        let temp = TempDir::new("truncate-limit");
        temp.write("data.bin", b"original");
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/data.bin').write_bytes(b'x' * (16 * 1024 * 1024 + 1))",
        );
        assert!(
            execution.outcome.contains("MemoryError"),
            "{}",
            execution.outcome
        );
        assert!(execution.change_set().is_empty());
        assert_eq!(std::fs::read(temp.0.join("data.bin")).unwrap(), b"original");
    }

    #[test]
    fn exclusive_create_refuses_lower_layer_collisions() {
        let temp = TempDir::new("exclusive-collision");
        temp.write("existing.txt", b"original");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut workspace = Workspace::new(&temp.0, runtime.handle().clone()).unwrap();
        let result = handle_os_call(
            OsFunctionCall::CreateExclusive(CreateExclusiveCallArgs {
                path: MontyPath::from("/existing.txt"),
                mode: FileMode::Write(false),
                permissions: 0o600,
            }),
            &mut workspace,
            runtime.handle(),
        );
        let ExtFunctionResult::Error(error) = result else {
            panic!("exclusive creation must fail");
        };
        assert_eq!(error.exc_type(), ExcType::FileExistsError);
        #[cfg(windows)]
        {
            let result = handle_os_call(
                OsFunctionCall::CreateExclusive(CreateExclusiveCallArgs {
                    path: MontyPath::from("/EXISTING.TXT"),
                    mode: FileMode::Write(false),
                    permissions: 0o600,
                }),
                &mut workspace,
                runtime.handle(),
            );
            let ExtFunctionResult::Error(error) = result else {
                panic!("case-variant exclusive creation must fail");
            };
            assert_eq!(error.exc_type(), ExcType::FileExistsError);
        }
        let changes = runtime.block_on(workspace.into_change_set()).unwrap();
        assert!(changes.is_empty());
        assert_eq!(
            std::fs::read(temp.0.join("existing.txt")).unwrap(),
            b"original"
        );
    }

    #[test]
    fn unlink_and_rmdir_enforce_types_and_effective_emptiness() {
        let unlink_temp = TempDir::new("unlink-directory");
        unlink_temp.write("dir/child.txt", b"child");
        let execution = run(
            &unlink_temp,
            "from pathlib import Path\nPath('/dir').unlink()",
        );
        assert!(
            execution.outcome.contains("IsADirectoryError"),
            "{}",
            execution.outcome
        );
        assert!(execution.change_set().is_empty());
        assert_eq!(
            std::fs::read(unlink_temp.0.join("dir/child.txt")).unwrap(),
            b"child"
        );

        let rmdir_temp = TempDir::new("rmdir-nonempty");
        rmdir_temp.write("dir/child.txt", b"child");
        let execution = run(
            &rmdir_temp,
            "from pathlib import Path\nPath('/dir').rmdir()",
        );
        assert!(
            execution.outcome.contains("Directory not empty"),
            "{}",
            execution.outcome
        );
        assert!(execution.change_set().is_empty());
        assert_eq!(
            std::fs::read(rmdir_temp.0.join("dir/child.txt")).unwrap(),
            b"child"
        );
    }

    #[test]
    fn rmdir_after_deleting_children_removes_whiteout_markers() {
        let temp = TempDir::new("rmdir-after-unlink");
        temp.write("dir/child.txt", b"child");
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/dir/child.txt').unlink()\nPath('/dir').rmdir()",
        );
        assert_eq!(execution.outcome, "None");
        assert!(temp.0.join("dir/child.txt").exists());
        allow_all(execution);
        assert!(!temp.0.join("dir").exists());
    }

    #[cfg(unix)]
    #[test]
    fn unlink_removes_a_broken_lower_symlink() {
        let temp = TempDir::new("broken-symlink");
        std::os::unix::fs::symlink("missing-target", temp.0.join("broken")).unwrap();
        let execution = run(&temp, "from pathlib import Path\nPath('/broken').unlink()");
        assert_eq!(execution.outcome, "None");
        assert!(temp.0.join("broken").symlink_metadata().is_ok());
        allow_all(execution);
        let error = std::fs::symlink_metadata(temp.0.join("broken")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn lower_directory_rename_is_staged_and_journaled() {
        let temp = TempDir::new("directory-rename");
        temp.write("old/nested/data.txt", b"directory contents");
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/old').rename('/new')\nprint(Path('/new/nested/data.txt').read_text())\nPath('/old/nested/data.txt').read_text()",
        );
        assert!(
            execution.outcome.contains("FileNotFoundError"),
            "{}",
            execution.outcome
        );
        assert_eq!(execution.stdout, "directory contents\n");
        assert!(
            execution
                .change_set()
                .changes()
                .contains(&EffectiveChange::Move {
                    from: PathBuf::from("/old"),
                    to: PathBuf::from("/new"),
                    kind: EntryKind::Directory,
                })
        );
        assert_eq!(
            std::fs::read(temp.0.join("old/nested/data.txt")).unwrap(),
            b"directory contents"
        );
        assert!(!temp.0.join("new").exists());
        allow_all(execution);
        assert!(!temp.0.join("old").exists());
        assert_eq!(
            std::fs::read(temp.0.join("new/nested/data.txt")).unwrap(),
            b"directory contents"
        );
    }

    #[test]
    fn failed_directory_rename_preserves_the_pre_rename_overlay() {
        let temp = TempDir::new("directory-rename-conflict");
        temp.write("old/a.txt", b"source a");
        temp.write("old/conflict", b"source conflict");
        temp.write("new/conflict/keep.txt", b"destination child");
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/keep.txt').write_text('kept')\ntry:\n    Path('/old').rename('/new')\nexcept OSError:\n    pass\n(Path('/old/a.txt').read_text(), Path('/old/conflict').read_text(), Path('/new/conflict/keep.txt').read_text(), Path('/new/a.txt').exists(), Path('/keep.txt').read_text())",
        );
        assert_eq!(
            execution.outcome,
            "('source a', 'source conflict', 'destination child', False, 'kept')"
        );
        assert_eq!(
            execution.change_set().changes(),
            &[EffectiveChange::Write {
                path: PathBuf::from("/keep.txt"),
                kind: WriteKind::Create,
            }]
        );
        allow_all(execution);
        assert_eq!(
            std::fs::read(temp.0.join("old/a.txt")).unwrap(),
            b"source a"
        );
        assert_eq!(
            std::fs::read(temp.0.join("old/conflict")).unwrap(),
            b"source conflict"
        );
        assert_eq!(
            std::fs::read(temp.0.join("new/conflict/keep.txt")).unwrap(),
            b"destination child"
        );
        assert!(!temp.0.join("new/a.txt").exists());
    }

    #[test]
    fn directory_rename_prevalidates_destination_directories() {
        let temp = TempDir::new("directory-rename-directory-conflict");
        temp.write("old/a.txt", b"source a");
        temp.write("old/conflict/child.txt", b"source child");
        temp.write("new/conflict", b"destination file");
        let execution = run(
            &temp,
            "from pathlib import Path\ntry:\n    Path('/old').rename('/new')\nexcept OSError:\n    pass\n(Path('/new/a.txt').exists(), Path('/new/conflict').read_text(), Path('/old/conflict/child.txt').read_text())",
        );
        assert_eq!(
            execution.outcome,
            "(False, 'destination file', 'source child')"
        );
        assert!(execution.change_set().is_empty());
        assert!(!temp.0.join("new/a.txt").exists());
        assert_eq!(
            std::fs::read(temp.0.join("new/conflict")).unwrap(),
            b"destination file"
        );
    }

    #[test]
    fn recreating_a_renamed_source_directory_does_not_resurrect_lower_children() {
        let temp = TempDir::new("rename-recreate-source");
        temp.write("old/nested/child.txt", b"child");
        let execution = run(
            &temp,
            "from pathlib import Path\nold = Path('/old')\nold.rename('/new')\nold.mkdir()\n(list(old.iterdir()), Path('/new/nested/child.txt').read_text())",
        );
        assert_eq!(execution.outcome, "([], 'child')");
        allow_all(execution);
        assert!(temp.0.join("old").is_dir());
        assert_eq!(std::fs::read_dir(temp.0.join("old")).unwrap().count(), 0);
        assert_eq!(
            std::fs::read(temp.0.join("new/nested/child.txt")).unwrap(),
            b"child"
        );
    }

    #[test]
    fn recreating_nested_rename_sources_with_parents_hides_each_lower_level() {
        let temp = TempDir::new("rename-recreate-source-parents");
        temp.write("old/nested/child.txt", b"child");
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/old').rename('/new')\nPath('/old/nested').mkdir(parents=True)\n(list(Path('/old').iterdir()), list(Path('/old/nested').iterdir()), Path('/new/nested/child.txt').read_text())",
        );
        assert_eq!(
            execution.outcome,
            "([PosixPath('/old/nested')], [], 'child')"
        );
        allow_all(execution);
        assert!(temp.0.join("old/nested").is_dir());
        assert_eq!(
            std::fs::read_dir(temp.0.join("old/nested"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            std::fs::read(temp.0.join("new/nested/child.txt")).unwrap(),
            b"child"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reads_cannot_escape_through_preexisting_symlinks() {
        let temp = TempDir::new("symlink-root");
        let outside = TempDir::new("symlink-outside");
        outside.write("secret.txt", b"secret");
        std::os::unix::fs::symlink(&outside.0, temp.0.join("link")).unwrap();
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/link/secret.txt').read_text()",
        );
        assert!(
            execution.outcome.contains("PermissionError"),
            "{}",
            execution.outcome
        );
        assert!(execution.change_set().is_empty());
        assert_eq!(
            std::fs::read(outside.0.join("secret.txt")).unwrap(),
            b"secret"
        );
    }

    #[cfg(windows)]
    #[test]
    fn reads_cannot_escape_through_preexisting_junctions() {
        let temp = TempDir::new("junction-root");
        let outside = TempDir::new("junction-outside");
        outside.write("secret.txt", b"secret");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(temp.0.join("link"))
            .arg(&outside.0)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "could not create test junction");
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/link/secret.txt').read_text()",
        );
        assert!(
            execution.outcome.contains("PermissionError"),
            "{}",
            execution.outcome
        );
        assert!(execution.change_set().is_empty());
        assert_eq!(
            std::fs::read(outside.0.join("secret.txt")).unwrap(),
            b"secret"
        );
    }

    #[cfg(windows)]
    #[test]
    fn directory_rename_rejects_nested_junctions_before_staging() {
        let temp = TempDir::new("directory-rename-junction");
        let outside = TempDir::new("directory-rename-junction-outside");
        temp.write("old/a.txt", b"source");
        outside.write("secret.txt", b"secret");
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(temp.0.join("old").join("link"))
            .arg(&outside.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "could not create test junction: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let execution = run(
            &temp,
            "from pathlib import Path\ntry:\n    Path('/old').rename('/new')\nexcept OSError:\n    pass\n(Path('/new/a.txt').exists(), Path('/old/a.txt').read_text())",
        );
        assert_eq!(execution.outcome, "(False, 'source')");
        assert!(execution.change_set().is_empty());
        assert!(!temp.0.join("new").exists());
        assert_eq!(
            std::fs::read(outside.0.join("secret.txt")).unwrap(),
            b"secret"
        );
    }

    #[test]
    fn imports_python_source_from_the_overlay() {
        let temp = TempDir::new("import");
        temp.write("helper.py", b"def answer():\n    return 42\n");
        let execution = run(&temp, "import helper\nhelper.answer()");
        assert_eq!(execution.outcome, "42");
        assert!(execution.change_set().is_empty());
    }

    #[test]
    fn missing_files_are_python_exceptions_not_adapter_failures() {
        let temp = TempDir::new("not-found");
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/absent').read_text()",
        );
        assert!(
            execution.outcome.contains("FileNotFoundError"),
            "{}",
            execution.outcome
        );
        assert!(execution.change_set().is_empty());
        let execution = run(
            &temp,
            "from pathlib import Path\nlist(Path('/absent').iterdir())",
        );
        assert!(
            execution.outcome.contains("FileNotFoundError"),
            "{}",
            execution.outcome
        );
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/absent').rename('/absent')",
        );
        assert!(
            execution.outcome.contains("FileNotFoundError"),
            "{}",
            execution.outcome
        );
    }

    #[test]
    fn environment_clock_entropy_and_urandom_are_available() {
        let temp = TempDir::new("host-services");
        let execution = run(
            &temp,
            "import os, random, time\nfrom datetime import date, datetime\nall([\n    os.getenv('__TABIT_MISSING_ENV__', 'fallback') == 'fallback',\n    len(os.environ) > 0,\n    date.today().year >= 2020,\n    datetime.now().year >= 2020,\n    time.time() > 0,\n    time.monotonic() >= 0,\n    0 <= random.random() < 1,\n    len(os.urandom(16)) == 16,\n])",
        );
        assert_eq!(execution.outcome, "True");
        assert!(execution.change_set().is_empty());
    }

    #[test]
    fn datetime_and_time_calendar_helpers_work() {
        let temp = TempDir::new("calendar");
        let execution = run(
            &temp,
            "import time\nfrom datetime import datetime, timezone\n[\n    time.gmtime(0).tm_year == 1970,\n    time.strftime('%Y', time.gmtime(0)) == '1970',\n    datetime.now(timezone.utc).tzinfo is not None,\n]",
        );
        assert_eq!(execution.outcome, "[True, True, True]");
    }

    #[test]
    fn urandom_has_an_explicit_allocation_cap() {
        let temp = TempDir::new("urandom-cap");
        let execution = run(&temp, "import os\nos.urandom(1024 * 1024 + 1)");
        assert!(
            execution.outcome.contains("ValueError"),
            "{}",
            execution.outcome
        );
        assert!(execution.change_set().is_empty());
    }

    #[test]
    fn asyncio_sleep_uses_the_same_host_wait() {
        let temp = TempDir::new("async-sleep");
        let execution = run(
            &temp,
            "import asyncio\nasyncio.run(asyncio.sleep(0.01))\n'ok'",
        );
        assert_eq!(execution.outcome, "'ok'");
    }

    #[test]
    fn sleep_waits_and_the_cumulative_budget_stops_a_sleep_loop() {
        let temp = TempDir::new("sleep");
        let started = Instant::now();
        let execution = run(&temp, "import time\ntime.sleep(0.01)\n'ok'");
        assert_eq!(execution.outcome, "'ok'");
        assert!(started.elapsed() >= Duration::from_millis(5));

        let started = Instant::now();
        let execution = run(&temp, "import time\ntime.sleep(10)");
        assert!(
            execution.outcome.contains("TimeoutError"),
            "{}",
            execution.outcome
        );
        assert!(execution.discard_changes);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "an over-budget sleep must abort before waiting"
        );
    }

    #[test]
    fn runtime_error_cannot_spoof_an_interpreter_resource_failure() {
        let temp = TempDir::new("spoofed-resource-error");
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/partial.txt').write_text('kept')\nraise RuntimeError('feed time limit exceeded: spoofed')",
        );
        assert!(execution.outcome.contains("RuntimeError"));
        assert!(!execution.discard_changes);
        assert!(
            execution
                .change_set()
                .changes()
                .contains(&EffectiveChange::Write {
                    path: PathBuf::from("/partial.txt"),
                    kind: WriteKind::Create,
                })
        );
    }

    #[test]
    fn infinite_loop_hits_the_execution_budget() {
        let temp = TempDir::new("timeout");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let workspace = Workspace::new(&temp.0, runtime.handle().clone()).unwrap();
        let limits = default_limits()
            .max_feed_duration(Duration::from_millis(50))
            .max_turn_duration(Duration::from_millis(50));
        let execution = execute_with_limits(
            "open('/partial.txt', 'w').write('partial')\nwhile True:\n    pass".to_owned(),
            workspace,
            runtime.handle().clone(),
            limits,
        )
        .unwrap();
        assert!(
            execution.outcome.contains("TimeoutError"),
            "{}",
            execution.outcome
        );
        assert!(
            execution.outcome.contains("time limit exceeded"),
            "{}",
            execution.outcome
        );
        assert!(execution.discard_changes);
        assert!(
            !execution.change_set().is_empty(),
            "the test retains staging internally so the caller's discard policy is observable"
        );
        assert!(!temp.0.join("partial.txt").exists());
    }

    #[test]
    fn open_modes_and_positional_writes_have_correct_effects_and_counts() {
        let temp = TempDir::new("file-modes");
        let execution = run(
            &temp,
            "from pathlib import Path\np = Path('/data.bin')\np.write_bytes(b'abcd')\nwith p.open('wb+') as f:\n    f.write(b'abcd')\n    f.seek(1)\n    count = f.write(b'XY')\nwith p.open('ab') as f:\n    appended = f.write(b'!')\n(count, appended)",
        );
        assert_eq!(execution.outcome, "(2, 1)");
        assert!(!temp.0.join("data.bin").exists());
        allow_all(execution);
        assert_eq!(std::fs::read(temp.0.join("data.bin")).unwrap(), b"aXYd!");
    }

    #[test]
    fn scans_the_effective_overlay_tree() {
        let temp = TempDir::new("scan");
        temp.write("dir/host.txt", b"host");
        let execution = run(
            &temp,
            "from pathlib import Path\nPath('/dir/staged.txt').write_text('staged')\nsorted(p.name for p in Path('/dir').iterdir())",
        );
        assert_eq!(execution.outcome, "['host.txt', 'staged.txt']");
        assert!(!temp.0.join("dir/staged.txt").exists());
    }

    #[test]
    fn rejects_unrooted_and_unnormalized_paths_before_overlay_access() {
        assert!(super::normalize_virtual(&PathBuf::from("/../escape.txt")).is_err());
        assert!(super::guest_path("/safe.txt").is_ok());
        assert!(super::guest_path(&"/a".repeat(65)).is_err());
        assert!(super::guest_path(&format!("/{}", "x".repeat(256))).is_err());
    }
}
