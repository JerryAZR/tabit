# m-python

A standalone, killable [Monty](https://crates.io/crates/monty) Python-subset
worker. It runs a script in the current workdir, reads the host filesystem
read-only, and stages every mutation in a caller-supplied state directory. It
**never writes the host workdir**. When the script finishes it publishes the
effective final change set as `plan.json`; a core tool spawns the worker,
authorizes that plan, applies the approved changes, and kills the worker on
abort or timeout.

This crate is the interpreter/overlay half only. Authorization, host
application, and the agent-facing tool live in the core.

## Usage

```sh
cd /path/to/project
m-python --state /tmp/run-1234 script.py
m-python --state /tmp/run-1234 -c 'print("hi")'
```

- The process cwd is the workdir (the lower root).
- stdout/stderr are the script's normal streams; no control data goes to stdout.
- The caller owns the state directory and deletes it afterward. The worker
  refuses a non-empty state directory.

### Exit codes

| Code | Meaning |
|------|---------|
| 0    | Script completed. `plan.json` published. |
| 1    | Uncaught Python exception. `plan.json` still published. |
| 2    | Setup or interpreter-resource failure. No usable plan. |
| 65   | Allocator hard memory ceiling (`monty-alloc`). No plan. |

Wall-clock time is bounded by the host killing the worker, not by an
in-interpreter budget.

## State directory

```text
<state>/
  upper/         changed files and directories, workdir-relative
  whiteouts/     zero-byte tombstones for deleted lower paths
  plan.json      effective change set, published atomically
```

`plan.json`:

```json
{
  "version": 1,
  "changes": [
    { "path": "src/new.py", "action": "write" },
    { "path": "empty", "action": "mkdir" },
    { "path": "old.txt", "action": "delete", "kind": "file" }
  ]
}
```

- `path` is workdir-relative, UTF-8, `/`-separated, normalized.
- `write` content is read from `upper/<path>`; parent directories are implied.
- `mkdir` is for new directories not implied by a child write.
- `delete` removes the path; `kind` is `file` or `directory`.
- A rename is one `delete` plus one `write`/`mkdir`. There is **no rename
  identity and no journal**.
- Application order is baked in: deletes deepest-first, directories
  shallowest-first, then writes.

## Path namespace

Monty always hands the host an absolute POSIX path. A small resolver maps it to
a host path and decides writability:

- **Linux:** identity. `/home/me/project` is the host path.
- **Windows:** `/C:/...` (or the `/C/...` alias) maps to `C:\`;
  `/UNC/server/share/...` maps to `\\server\share\`. A bare `/foo` with no drive
  or UNC root is rejected rather than guessed onto the current drive.

Paths under the workdir use the staging overlay; everything else is a read-only
host read. Writes outside the workdir return `PermissionError`.

## Overlay semantics

- Reads: upper entry first, then the host lower (unless a tombstone hides it).
- Writes/appends/truncates: land in `upper/`; append copies the lower file up
  first (copy-on-write).
- Deletes: remove the upper entry and record a tombstone when a lower entry is
  visible. A tombstone at a path or any ancestor hides the lower subtree, so a
  directory recreated after deletion does not merge its old children back in.
- Rename: materialize the source into the upper, rename within the upper,
  tombstone the source.
- Symlinks: reads follow them; symlink creation is not offered by Monty.
- Quotas: per-file, total staged bytes, and file count are bounded.

## Compatibility

Monty is a **Python subset**, not CPython. Unsupported scripts fail clearly;
there is no runtime fallback. The interpreter advertises the published crate's
Python 3.14 subset.

**Works** (pinned by `tests/practical.rs`): `json`, `re`, `os`, `os.path`,
`collections`, `itertools`, `math`, `datetime`, `csv`, `statistics`, `random`,
`pathlib`, `sys`, `functools`; comprehensions, f-strings, classes, `zip` /
`enumerate`, `glob`/`rglob`, local module imports.

**Known limitations** (also pinned, so an upstream change is noticed):

- `sorted(Path.glob(...))` fails — `PosixPath` has no ordering. Sort with a
  key: `sorted(..., key=lambda p: p.name)`.
- Iterating a freshly opened file (`for line in f`, `list(f)`) raises
  `NotImplementedError` in the sync context. Use `f.seek(0)` first, or
  `Path.read_text().splitlines()`.
- `sys.argv` holds only the script basename (`job.py` for file mode,
  `main.py` for `-c`); Monty 1.7.0 has no host-supplied script arguments.
  Local module imports still work.
- Missing modules include `textwrap`, `string`, `shutil`.
- Exclusive-create (`x`) open mode and some update (`+`) modes are not offered.
- `os.environ` is a fresh snapshot dict per access: writes do not persist, and
  `os.getenv` reads the host environment. There are no subprocesses, so env
  mutation has no downstream effect.
- No networking, subprocesses, host functions, or symlink creation.

## Dependencies

Monty (`monty`, `monty-types`, `monty-alloc`), `getrandom`, `serde`/`serde_json`,
`thiserror`, `walkdir`, `dunce`. There is **no VFS crate**: the overlay is a
purpose-built `StagedWorkspace` over `std::fs`.
