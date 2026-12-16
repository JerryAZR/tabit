# python-ext

The official Python scripting extension for tabit. It complements `bash` for
structured text/data processing and cross-platform one-off analysis. It is not
a nested-agent orchestration surface or a scripted mass-source-edit backdoor.

## Deliberate choices

- **Monty 1.7.0**, exactly pinned, runs the script inside this extension
  process. The tool advertises **Monty's Python subset**, never general
  CPython compatibility. Unsupported Python behavior fails clearly; there is
  no fallback to a system Python or another interpreter.
- **virtual-fs 0.706.0**, with unrelated default WEBC features disabled,
  supplies a host lower layer and a fresh in-memory upper layer. Monty itself
  remains an ordinary Cargo dependency: staging and authorization are tabit
  workflow logic, not a Monty fork.
- Every invocation starts with a **fresh overlay**. There is no session
  overlay, cross-call pending workspace, turn-end barrier, `sync`, `reset`, or
  implicit persistence.
- The guest sees POSIX virtual paths rooted at `/`. The extension maps those
  paths to `Ctx::cwd()` (the backend workspace) before authorization. Its own
  process cwd remains the package root and is never a workspace fallback.
- Execution has no agent-tool calls, networking, subprocesses, or host-shell
  access. The extension process's environment is available through
  `os.getenv`/`os.environ` (the same trust surface as `bash`), clocks and
  entropy use Monty's system policies, and `time.sleep` is host-bounded.
  Unsupported operations fail rather than receiving invented values.

## Modification contract

Execution writes only the memory upper layer. On successful completion the
extension derives an **effective final change set**, removing identical writes
and create-then-delete no-ops, then authorizes and applies approved changes.
Timeout, cancellation, and host/adapter execution failure discard the overlay
without host writes. A script that reaches a normal Python outcome, including
an uncaught Python exception (a nonzero-exit result), may still offer its
staged changes alongside its stdout/stderr and traceback.

The differ consumes upper-layer entries, whiteouts, and a journal of successful
renames. Rename chains coalesce and round trips cancel. A move is one logical
approval unit: every affected source and destination must be allowed or
neither side is applied. Directory moves include all affected descendants.
Unrelated approved changes still apply when another change is denied.

Application orders directory creation and destination writes before source
deletion, with deepest-first deletion. The model is the only workspace writer;
there are deliberately no base hashes, optimistic-concurrency checks, or
conflict-merge subsystem.

The core's `Ctx::authorize_modifications` is the only modification-policy path.
Relative authorization paths are avoided: the extension supplies host paths.
Approval covers this change set only and creates no durable grant.

## References borrowed, and not borrowed

- **just-bash** contributes the behavioral corpus: whiteout resurrection,
  directory merges, sorted final diffs, and no-op elimination.
- **pi-overlayfs** contributes host-space path mapping, deepest-first deletes,
  shallowest-first writes, and per-path outcomes.
- Their turn-end barriers, automatic project approval, one all-outside-paths
  boolean, and persistent fork/merge machinery are intentionally absent.

## Current compatibility boundary

The published Monty 1.7.0 crate's documented Python 3.14 subset is the
language contract. This extension
supports ordinary local file and directory inspection, reads, writes, mkdir,
unlink, rmdir, and rename through the virtual filesystem. Local imports are
loaded from the same overlay. Creating symlinks is unsupported because
virtual-fs's memory-upper symlink behavior is incomplete; attempts fail
explicitly. There is no general CPython C-extension/module compatibility and
no silent runtime switch.

`time.sleep`, including `asyncio.sleep`, waits on the host. Sleeps have a
cumulative five-second budget so a loop that only sleeps cannot pin the
invocation; an over-budget sleep aborts before waiting. `datetime`, `date`,
`time`, `random`, `os.getenv`/`os.environ`, and `os.urandom` are supported.

### Known boundaries

- `os.environ` exposes the extension process's environment, as `bash` does.
  Do not treat this tool as a secret boundary.
- `os.urandom` is capped at 1 MiB per call.
- Symlink creation, host-link traversal, network access, subprocesses, and
  agent-tool calls remain unsupported.

The interpreter runs on bounded blocking work, serialized within `python-ext`
because `monty-alloc`'s memory ceiling is process-wide. The serialization
permit belongs to the blocking task, so a cancelled detached run still finishes
before the next execution starts. After normal execution the same permit stays
held while its buffered change set awaits authorization and application, so
two invocations cannot jointly exceed the process memory ceiling. Monty's
CPU/recursion/output limits and the
allocator ceiling bound execution. Cancellation abandons the SDK wait
immediately; the old interpreter may run only until its short execution budget
expires, and no detached execution can authorize or apply changes afterward.
A pure-Python run is stopped by its budget even when it performs no filesystem
calls.

Host application is cooperatively cancellable **between operations**, with no
transaction or rollback pretense. Once cancellation is observed, no further
operation starts. One already-running bounded OS operation may finish; any
completed operations remain, and the extension emits a warning listing the
completed paths and incomplete changes because the cancelled tool result is
not delivered.
