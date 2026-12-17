//! `m-python`: a standalone, killable Monty Python-subset worker.
//!
//! The worker runs in the intended workdir (its process cwd), reads the host
//! filesystem read-only, and stages every mutation in a caller-supplied state
//! directory. It never writes the host workdir. When the script finishes it
//! publishes the effective final change set as `plan.json`; a core tool spawns
//! the worker, authorizes that plan, applies the approved changes, and kills
//! the worker on abort or timeout.
//!
//! This crate is the interpreter/overlay half only. Authorization, host
//! application, and the agent-facing tool live in the core.
//!
//! Layout of the state directory:
//! - `upper/` — changed files and directories, workdir-relative.
//! - `whiteouts/` — zero-byte tombstones for deleted lower paths.
//! - `plan.json` — the effective change set, published atomically.
//!
//! There is no rename identity and no VFS: a small purpose-built overlay
//! ([`staged`]) plus a POSIX↔host path resolver ([`namespace`]) are the whole
//! filesystem boundary.

#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::panic_in_result_fn,
        clippy::unwrap_used,
        clippy::unreachable
    )
)]

pub mod namespace;
pub mod plan;
pub mod runtime;
pub mod staged;

pub use namespace::Namespace;
pub use plan::build_plan;
pub use runtime::{EXECUTION_MEMORY_BYTES, Execution, execute, execute_named};
pub use staged::StagedWorkspace;
pub use tabit_python_plan::{Action, Change, Kind, PLAN_VERSION, Plan};
