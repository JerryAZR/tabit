#![doc = include_str!("../README.md")]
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

mod changes;
mod runtime;
mod tool;
mod workspace;

pub(crate) use changes::{ApplyReport, EffectiveChange};
pub(crate) use runtime::{EXECUTION_MEMORY_BYTES, execute};
pub use tool::run_python;
pub(crate) use workspace::Workspace;
