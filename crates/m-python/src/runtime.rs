//! Synchronous Monty execution over the [`StagedWorkspace`]. The drive loop
//! and `OsFunctionCall` dispatch are adapted from the retired extension's
//! adapter, but run entirely on `std::fs` — no async runtime, no VFS.
//!
//! Python completion and uncaught Python exceptions are both successful
//! adapter outcomes; either is paired with the changes staged so far. Only an
//! interpreter resource failure invalidates the staging. Every filesystem
//! mutation goes to the overlay; this module never writes the host workdir.
//!
//! Clocks use Monty's system-clock policy, entropy its OS policy. Sleeps are
//! host-served; the wall-clock bound is the host killing the worker, not an
//! in-interpreter budget. There are no host functions, network, or subprocess
//! services. Symlink creation is not offered by `OsFunctionCall`.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use monty::{MontyRun, RunProgress};
use monty_types::{
    CompileOptions, DateTimeSource, ExcType, ExtFunctionResult, FileMode, ImportArgs, ModuleRead,
    MontyException, MontyFileHandle, MontyObject, NameLookupResult, OsFunctionCall, OsPolicy,
    PrintWriter, RandomStart, ResourceLimits, ResourceTracker, ScanArgs, SleepMode, StringRepr,
    UnicodeErrorData, UrandomArgs, dir_stat, file_stat, find_module_file, normalize_virtual_path,
    scan::{EntryInfo, Listing, ScanSource, collect_scan},
    symlink_stat, unicode_decode_error_msg, utf8_error_reason,
};

use crate::{
    namespace::{Namespace, NamespaceError, Resolved},
    staged::{MAX_DIRECTORY_ENTRIES, MAX_FILE_BYTES, StagedError, StagedWorkspace},
};

/// The interpreter-memory budget, shared with the allocator arming in main.
pub const EXECUTION_MEMORY_BYTES: usize = 64 * 1024 * 1024;
const MAX_SCAN_VISITS: usize = 10_000;
const MAX_SCAN_BYTES: usize = 16 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 4_096;
const MAX_PATH_COMPONENTS: usize = 64;
const MAX_COMPONENT_BYTES: usize = 255;
const MAX_URANDOM_BYTES: u64 = 1024 * 1024;

/// One completed Python invocation.
#[derive(Debug)]
pub struct Execution {
    /// The final value's Python `repr`, or the uncaught exception and traceback.
    pub outcome: String,
    /// Whether the script completed without an uncaught exception.
    pub success: bool,
    /// Interpreter time/memory failures invalidate the partial staging.
    pub discard_changes: bool,
}

/// Execute `code` against the namespace and staging overlay with the
/// default `main.py` script name.
pub fn execute(code: String, ns: &Namespace, staged: &mut StagedWorkspace) -> Execution {
    execute_named(code, "main.py", ns, staged)
}

/// Execute `code` with an explicit script name for tracebacks, `__file__`, and
/// `sys.argv[0]` (the file's basename in file mode).
pub fn execute_named(
    code: String,
    script_name: &str,
    ns: &Namespace,
    staged: &mut StagedWorkspace,
) -> Execution {
    let limits = ResourceLimits::default()
        .max_feed_duration(Duration::from_secs(5))
        .max_turn_duration(Duration::from_secs(5))
        .max_recursion_depth(256)
        .max_suspensions(1_024)
        .max_memory(EXECUTION_MEMORY_BYTES);
    drive_python(code, script_name, ns, staged, limits)
}

fn drive_python(
    code: String,
    script_name: &str,
    ns: &Namespace,
    staged: &mut StagedWorkspace,
    limits: ResourceLimits,
) -> Execution {
    let max_suspensions = limits.max_suspensions;
    let policy = OsPolicy {
        datetime: DateTimeSource::System,
        sleep: SleepMode::CallHost,
        random_start: RandomStart::System,
        ..OsPolicy::default()
    };
    let runner = match MontyRun::new(code, script_name, vec![], CompileOptions::default()) {
        Ok(mut runner) => {
            runner.set_cwd(ns.workdir_virtual());
            runner.with_os_policy(policy)
        }
        Err(error) => return exception_outcome(error, FailureOrigin::Interpreter),
    };
    let tracker = ResourceTracker::new(limits);
    let mut progress = match runner.start(vec![], tracker, PrintWriter::Stdout) {
        Ok(progress) => progress,
        Err(error) => return exception_outcome(error, FailureOrigin::Interpreter),
    };
    let mut suspensions = 0_usize;

    loop {
        let (next, origin) = match progress {
            RunProgress::Complete(value) => {
                return Execution {
                    outcome: value.py_repr(),
                    success: true,
                    discard_changes: false,
                };
            }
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
                    std::thread::sleep(delay);
                    (
                        call.resume_with(PrintWriter::Stdout, |_| {
                            ExtFunctionResult::Return(MontyObject::none())
                        }),
                        FailureOrigin::Interpreter,
                    )
                } else if suspensions > max_suspensions {
                    (
                        call.abort(suspension_limit(max_suspensions), PrintWriter::Stdout),
                        FailureOrigin::SuspensionLimit,
                    )
                } else {
                    (
                        call.resume_with(PrintWriter::Stdout, |function_call| {
                            handle_os_call(function_call, ns, staged)
                        }),
                        FailureOrigin::Interpreter,
                    )
                }
            }
            RunProgress::FunctionCall(call) => {
                suspensions += 1;
                if suspensions > max_suspensions {
                    (
                        call.abort(suspension_limit(max_suspensions), PrintWriter::Stdout),
                        FailureOrigin::SuspensionLimit,
                    )
                } else {
                    let name = call.function_name.clone();
                    (
                        call.resume(
                            unsupported_external(format!("external function '{name}'")),
                            PrintWriter::Stdout,
                        ),
                        FailureOrigin::Interpreter,
                    )
                }
            }
            RunProgress::NameLookup(lookup) => {
                suspensions += 1;
                if suspensions > max_suspensions {
                    (
                        lookup.abort(suspension_limit(max_suspensions), PrintWriter::Stdout),
                        FailureOrigin::SuspensionLimit,
                    )
                } else {
                    let name = lookup.name.clone();
                    (
                        lookup.resume(
                            NameLookupResult::Error(unsupported_external(format!(
                                "external name lookup '{name}'"
                            ))),
                            PrintWriter::Stdout,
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
                (waiting.abort(error, PrintWriter::Stdout), origin)
            }
        };
        match next {
            Ok(next) => progress = next,
            Err(error) => return exception_outcome(error, origin),
        }
    }
}

#[derive(Clone, Copy)]
enum FailureOrigin {
    Interpreter,
    SuspensionLimit,
}

fn exception_outcome(error: MontyException, origin: FailureOrigin) -> Execution {
    let discard_changes = match origin {
        FailureOrigin::SuspensionLimit => true,
        FailureOrigin::Interpreter => interpreter_resource_failure(&error),
    };
    Execution {
        outcome: error.to_string(),
        success: false,
        discard_changes,
    }
}

/// Monty 1.7 converts its typed resource error to a public `MontyException`
/// without retaining the uncatchable bit; the documented message prefix is the
/// only identity available for VM time/memory failures.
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

// ---- path resolution ------------------------------------------------------

/// A resolved target: staged (writable) or read-only host.
enum Target {
    Staged(PathBuf),
    Host(PathBuf),
}

fn guest_path(raw: &str) -> Result<String, MontyException> {
    if raw.len() > MAX_PATH_BYTES {
        return Err(path_error(ExcType::OSError, 36, raw));
    }
    let normalized = normalize_virtual_path(raw).into_owned();
    let components: Vec<_> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    if components.len() > MAX_PATH_COMPONENTS
        || components
            .iter()
            .any(|part| part.len() > MAX_COMPONENT_BYTES)
    {
        return Err(path_error(ExcType::OSError, 36, raw));
    }
    Ok(normalized)
}

fn resolve_target(ns: &Namespace, raw: &str) -> Result<Target, MontyException> {
    let virtual_path = guest_path(raw)?;
    match ns.resolve(&virtual_path) {
        Ok(Resolved::Workdir { relative, .. }) => Ok(Target::Staged(relative)),
        Ok(Resolved::ReadOnly { host }) => Ok(Target::Host(host)),
        Err(error) => Err(namespace_error(error, raw)),
    }
}

fn writable_target(ns: &Namespace, raw: &str) -> Result<PathBuf, MontyException> {
    match resolve_target(ns, raw)? {
        Target::Staged(rel) => Ok(rel),
        Target::Host(_) => Err(path_error(ExcType::PermissionError, 13, raw)),
    }
}

// ---- OS-call dispatch -----------------------------------------------------

type OsResult = Result<MontyObject, MontyException>;

fn handle_os_call(
    call: OsFunctionCall,
    ns: &Namespace,
    staged: &mut StagedWorkspace,
) -> ExtFunctionResult {
    match call {
        OsFunctionCall::Import(args) => import(ns, staged, &args),
        OsFunctionCall::ImportStubs(_) | OsFunctionCall::GetTypeHints(_) => {
            call.no_handler_result()
        }
        OsFunctionCall::DateToday
        | OsFunctionCall::DateTimeNow(_)
        | OsFunctionCall::Time(_)
        | OsFunctionCall::Sleep(_)
        | OsFunctionCall::SystemSleep(_)
        | OsFunctionCall::AsyncSleep(_)
        | OsFunctionCall::AsyncSystemSleep(_) => ExtFunctionResult::Error(call.on_no_handler()),
        other => match dispatch(other, ns, staged) {
            Ok(value) => ExtFunctionResult::Return(value),
            Err(error) => ExtFunctionResult::Error(error),
        },
    }
}

/// The `Result`-producing OS calls. Special arms (import, type hints, clocks,
/// sleeps) are handled in [`handle_os_call`] before dispatch.
#[allow(clippy::unreachable)]
fn dispatch(call: OsFunctionCall, ns: &Namespace, staged: &mut StagedWorkspace) -> OsResult {
    match call {
        OsFunctionCall::Exists(path) => Ok(MontyObject::bool(predicate(
            ns,
            staged,
            path.as_str(),
            Predicate::Exists,
        ))),
        OsFunctionCall::IsFile(path) => Ok(MontyObject::bool(predicate(
            ns,
            staged,
            path.as_str(),
            Predicate::IsFile,
        ))),
        OsFunctionCall::IsDir(path) => Ok(MontyObject::bool(predicate(
            ns,
            staged,
            path.as_str(),
            Predicate::IsDir,
        ))),
        OsFunctionCall::IsSymlink(path) => Ok(MontyObject::bool(predicate(
            ns,
            staged,
            path.as_str(),
            Predicate::IsSymlink,
        ))),
        OsFunctionCall::ReadText(path) => {
            read_text(ns, staged, path.as_str()).map(MontyObject::string)
        }
        OsFunctionCall::ReadBytes(path) => {
            read_bytes(ns, staged, path.as_str()).map(MontyObject::bytes)
        }
        OsFunctionCall::Stat(path) => stat(ns, staged, path.as_str()),
        OsFunctionCall::Iterdir(path) => iterdir(ns, staged, path.as_str()),
        OsFunctionCall::Scan(args) => scan(ns, staged, &args),
        OsFunctionCall::Resolve(path) | OsFunctionCall::Absolute(path) => {
            guest_path(path.as_str()).map(MontyObject::path)
        }
        OsFunctionCall::WriteText(args) => {
            let count = text_count(&args.data);
            write_bytes(ns, staged, args.path.as_str(), args.data.as_bytes(), false)
                .map(|()| MontyObject::int(count))
        }
        OsFunctionCall::AppendText(args) => {
            let count = text_count(&args.data);
            write_bytes(ns, staged, args.path.as_str(), args.data.as_bytes(), true)
                .map(|()| MontyObject::int(count))
        }
        OsFunctionCall::WriteBytes(args) => {
            let count = byte_count(args.data.len());
            write_bytes(ns, staged, args.path.as_str(), &args.data, false)
                .map(|()| MontyObject::int(count))
        }
        OsFunctionCall::AppendBytes(args) => {
            let count = byte_count(args.data.len());
            write_bytes(ns, staged, args.path.as_str(), &args.data, true)
                .map(|()| MontyObject::int(count))
        }
        OsFunctionCall::WriteBytesAt(args) => write_bytes_at(ns, staged, &args),
        OsFunctionCall::Open(args) => {
            let rel = writable_target(ns, args.path.as_str())?;
            staged
                .open(&rel, args.mode)
                .map_err(|error| staged_error(error, args.path.as_str()))?;
            Ok(file_handle(args.path.as_str(), args.mode))
        }
        OsFunctionCall::CreateExclusive(args) => {
            args.validate().map_err(value_error)?;
            let rel = writable_target(ns, args.path.as_str())?;
            staged
                .create_exclusive(&rel)
                .map_err(|error| staged_error(error, args.path.as_str()))?;
            Ok(file_handle(args.path.as_str(), args.mode))
        }
        OsFunctionCall::Mkdir(args) => {
            let rel = writable_target(ns, args.path.as_str())?;
            staged
                .mkdir(&rel, args.parents, args.exist_ok)
                .map_err(|error| staged_error(error, args.path.as_str()))?;
            Ok(MontyObject::none())
        }
        OsFunctionCall::Unlink(path) => {
            let rel = writable_target(ns, path.as_str())?;
            staged
                .unlink(&rel)
                .map_err(|error| staged_error(error, path.as_str()))?;
            Ok(MontyObject::none())
        }
        OsFunctionCall::Rmdir(path) => {
            let rel = writable_target(ns, path.as_str())?;
            staged
                .rmdir(&rel)
                .map_err(|error| staged_error(error, path.as_str()))?;
            Ok(MontyObject::none())
        }
        OsFunctionCall::Rename(args) => {
            let src = writable_target(ns, args.src.as_str())?;
            let dst = writable_target(ns, args.dst.as_str())?;
            staged
                .rename(&src, &dst)
                .map_err(|error| staged_error(error, args.src.as_str()))?;
            Ok(MontyObject::none())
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
        OsFunctionCall::Import(_)
        | OsFunctionCall::ImportStubs(_)
        | OsFunctionCall::GetTypeHints(_)
        | OsFunctionCall::DateToday
        | OsFunctionCall::DateTimeNow(_)
        | OsFunctionCall::Time(_)
        | OsFunctionCall::Sleep(_)
        | OsFunctionCall::SystemSleep(_)
        | OsFunctionCall::AsyncSleep(_)
        | OsFunctionCall::AsyncSystemSleep(_) => {
            unreachable!("special OS calls are handled before dispatch")
        }
    }
}

#[derive(Clone, Copy)]
enum Predicate {
    Exists,
    IsFile,
    IsDir,
    IsSymlink,
}

fn predicate(ns: &Namespace, staged: &StagedWorkspace, raw: &str, predicate: Predicate) -> bool {
    let Ok(target) = resolve_target(ns, raw) else {
        return false;
    };
    let meta = match target {
        Target::Staged(rel) => staged.stat(&rel, !matches!(predicate, Predicate::IsSymlink)),
        Target::Host(path) => {
            if matches!(predicate, Predicate::IsSymlink) {
                std::fs::symlink_metadata(&path).map_err(StagedError::Io)
            } else {
                std::fs::metadata(&path).map_err(StagedError::Io)
            }
        }
    };
    match meta {
        Ok(meta) => match predicate {
            Predicate::Exists => true,
            Predicate::IsFile => meta.is_file(),
            Predicate::IsDir => meta.is_dir(),
            Predicate::IsSymlink => meta.file_type().is_symlink(),
        },
        Err(_) => false,
    }
}

fn read_bytes(
    ns: &Namespace,
    staged: &StagedWorkspace,
    raw: &str,
) -> Result<Vec<u8>, MontyException> {
    match resolve_target(ns, raw)? {
        Target::Staged(rel) => staged
            .read_bytes(&rel)
            .map_err(|error| staged_error(error, raw)),
        Target::Host(path) => host_read_bounded(&path, raw),
    }
}

fn read_text(
    ns: &Namespace,
    staged: &StagedWorkspace,
    raw: &str,
) -> Result<String, MontyException> {
    let bytes = read_bytes(ns, staged, raw)?;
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

fn stat(ns: &Namespace, staged: &StagedWorkspace, raw: &str) -> OsResult {
    let meta = match resolve_target(ns, raw)? {
        Target::Staged(rel) => staged
            .stat(&rel, true)
            .map_err(|error| staged_error(error, raw))?,
        Target::Host(path) => {
            std::fs::metadata(&path).map_err(|error| host_io_error(error, raw))?
        }
    };
    Ok(metadata_stat(&meta))
}

fn metadata_stat(meta: &std::fs::Metadata) -> MontyObject {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0);
    let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
    if meta.is_dir() {
        dir_stat(0o755, mtime)
    } else if meta.file_type().is_symlink() {
        symlink_stat(0o777, mtime)
    } else {
        file_stat(0o644, size, mtime)
    }
}

fn iterdir(ns: &Namespace, staged: &StagedWorkspace, raw: &str) -> OsResult {
    let virtual_path = guest_path(raw)?;
    let children = match resolve_target(ns, raw)? {
        Target::Staged(rel) => staged
            .read_dir(&rel)
            .map_err(|error| staged_error(error, raw))?,
        Target::Host(path) => {
            let meta = std::fs::metadata(&path).map_err(|error| host_io_error(error, raw))?;
            if !meta.is_dir() {
                return Err(path_error(ExcType::NotADirectoryError, 20, raw));
            }
            let mut names = Vec::new();
            for entry in std::fs::read_dir(&path).map_err(|error| host_io_error(error, raw))? {
                let entry = entry.map_err(|error| host_io_error(error, raw))?;
                if let Some(name) = entry.file_name().to_str() {
                    let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    names.push((name.to_owned(), is_dir));
                }
            }
            names.sort();
            names
        }
    };
    if children.len() > MAX_DIRECTORY_ENTRIES {
        return Err(MontyException::new(
            ExcType::MemoryError,
            Some(format!(
                "directory listing exceeds {MAX_DIRECTORY_ENTRIES} entries"
            )),
        ));
    }
    let mut result = Vec::new();
    for (name, _) in children {
        result.push(MontyObject::path(Namespace::child_virtual(
            &virtual_path,
            &name,
        )));
    }
    Ok(MontyObject::list(result))
}

fn write_bytes(
    ns: &Namespace,
    staged: &mut StagedWorkspace,
    raw: &str,
    data: &[u8],
    append: bool,
) -> Result<(), MontyException> {
    let rel = writable_target(ns, raw)?;
    staged
        .write_bytes(&rel, data, append)
        .map_err(|error| staged_error(error, raw))
}

fn write_bytes_at(
    ns: &Namespace,
    staged: &mut StagedWorkspace,
    args: &monty_types::WriteBytesAtArgs,
) -> OsResult {
    args.validate().map_err(value_error)?;
    let rel = writable_target(ns, args.path.as_str())?;
    staged
        .write_bytes_at(&rel, args.offset, &args.data)
        .map_err(|error| staged_error(error, args.path.as_str()))?;
    Ok(MontyObject::int(byte_count(args.data.len())))
}

fn file_handle(raw: &str, mode: FileMode) -> MontyObject {
    MontyObject::file_handle(MontyFileHandle {
        path: normalize_virtual_path(raw).into_owned(),
        mode,
        position: 0,
    })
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

fn import(ns: &Namespace, staged: &StagedWorkspace, args: &ImportArgs) -> ExtFunctionResult {
    find_module_file(args, |path| match read_text(ns, staged, path) {
        Ok(source) => ModuleRead::Text(source),
        Err(error) => ModuleRead::from_exception(error),
    })
    .unwrap_or_else(|| ExtFunctionResult::NotFound(monty_types::IMPORT_CALL.to_owned()))
}

// ---- scan -----------------------------------------------------------------

fn scan(ns: &Namespace, staged: &StagedWorkspace, args: &ScanArgs) -> OsResult {
    let root = guest_path(args.path.as_str())?;
    let mut source = MergedScanSource {
        ns,
        staged,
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

struct MergedScanSource<'a> {
    ns: &'a Namespace,
    staged: &'a StagedWorkspace,
    root: String,
    visits: usize,
    charged: usize,
}

impl MergedScanSource<'_> {
    fn virtual_path(&self, relative: &str) -> Option<String> {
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
        let Some(virtual_path) = self.virtual_path(relative) else {
            return Ok(None);
        };
        let Ok(target) = resolve_target(self.ns, &virtual_path) else {
            return Ok(None);
        };
        let (path, meta) = match target {
            Target::Staged(rel) => match self.staged.stat(&rel, false) {
                Ok(meta) => {
                    let Some(path) = self.staged.visible_path(&rel) else {
                        return Ok(None);
                    };
                    (path, meta)
                }
                Err(StagedError::NotFound) => return Ok(None),
                Err(error) => return Err(staged_error(error, &virtual_path)),
            },
            Target::Host(path) => match std::fs::symlink_metadata(&path) {
                Ok(meta) => (path, meta),
                Err(_) => return Ok(None),
            },
        };
        Ok(Some(entry_info_at(&path, &meta)))
    }
}

fn entry_info_at(path: &Path, meta: &std::fs::Metadata) -> EntryInfo {
    let is_symlink = meta.file_type().is_symlink();
    let (is_dir, is_file) = if is_symlink {
        match std::fs::metadata(path) {
            Ok(followed) => (followed.is_dir(), followed.is_file()),
            Err(_) => (false, false),
        }
    } else {
        (meta.is_dir(), meta.is_file())
    };
    EntryInfo {
        is_dir,
        is_file,
        is_symlink,
    }
}

impl ScanSource for MergedScanSource<'_> {
    type Error = MontyException;

    fn list(&mut self, dir: &str) -> Result<Option<Listing>, Self::Error> {
        let Some(virtual_path) = self.virtual_path(dir) else {
            return Ok(None);
        };
        let Ok(target) = resolve_target(self.ns, &virtual_path) else {
            return Ok(None);
        };
        let names = match target {
            Target::Staged(rel) => match self.staged.read_dir(&rel) {
                Ok(names) => names,
                Err(_) => return Ok(None),
            },
            Target::Host(path) => {
                let Ok(entries) = std::fs::read_dir(&path) else {
                    return Ok(None);
                };
                let mut names = Vec::new();
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                        names.push((name.to_owned(), is_dir));
                    }
                }
                names
            }
        };
        let mut result = Vec::new();
        for (name, _) in names {
            let relative = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            if let Some(info) = self.info(&relative)? {
                result.push((name, info));
            }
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

// ---- host read helpers ----------------------------------------------------

fn host_read_bounded(path: &Path, raw: &str) -> Result<Vec<u8>, MontyException> {
    let meta = std::fs::metadata(path).map_err(|error| host_io_error(error, raw))?;
    if meta.is_dir() {
        return Err(path_error(ExcType::IsADirectoryError, 21, raw));
    }
    if !meta.is_file() {
        return Err(path_error(ExcType::PermissionError, 13, raw));
    }
    let file = std::fs::File::open(path).map_err(|error| host_io_error(error, raw))?;
    let mut bytes = Vec::new();
    use std::io::Read;
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| host_io_error(error, raw))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(MontyException::new(
            ExcType::MemoryError,
            Some(format!("file exceeds the {MAX_FILE_BYTES}-byte read limit")),
        ));
    }
    Ok(bytes)
}

// ---- error mapping --------------------------------------------------------

fn text_count(text: &str) -> i64 {
    i64::try_from(text.chars().count()).unwrap_or(i64::MAX)
}

fn byte_count(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

fn value_error(message: impl Into<String>) -> MontyException {
    MontyException::new(ExcType::ValueError, Some(message.into()))
}

fn staged_error(error: StagedError, path: &str) -> MontyException {
    let (kind, errno) = match error {
        StagedError::NotFound => (ExcType::FileNotFoundError, 2),
        StagedError::NotADirectory => (ExcType::NotADirectoryError, 20),
        StagedError::IsADirectory => (ExcType::IsADirectoryError, 21),
        StagedError::AlreadyExists => (ExcType::FileExistsError, 17),
        StagedError::Permission => (ExcType::PermissionError, 13),
        StagedError::DirectoryNotEmpty => (ExcType::OSError, 39),
        StagedError::Invalid(_) => (ExcType::ValueError, 22),
        StagedError::FileTooLarge | StagedError::QuotaExceeded => (ExcType::MemoryError, 28),
        StagedError::Io(_) => (ExcType::OSError, 5),
    };
    path_error(kind, errno, path)
}

fn host_io_error(error: std::io::Error, path: &str) -> MontyException {
    let (kind, errno) = match error.kind() {
        std::io::ErrorKind::NotFound => (ExcType::FileNotFoundError, 2),
        std::io::ErrorKind::PermissionDenied => (ExcType::PermissionError, 13),
        std::io::ErrorKind::AlreadyExists => (ExcType::FileExistsError, 17),
        std::io::ErrorKind::NotADirectory => (ExcType::NotADirectoryError, 20),
        std::io::ErrorKind::IsADirectory => (ExcType::IsADirectoryError, 21),
        _ => (ExcType::OSError, 5),
    };
    path_error(kind, errno, path)
}

fn namespace_error(error: NamespaceError, path: &str) -> MontyException {
    match error {
        NamespaceError::NotAbsolute(_) | NamespaceError::NoRoot(_) | NamespaceError::BadUnc(_) => {
            path_error(ExcType::PermissionError, 13, path)
        }
        NamespaceError::Unsupported(_) => path_error(ExcType::OSError, 5, path),
    }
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
