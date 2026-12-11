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
//! Tabit sessions: persistent, resumable conversations over the tabit-engine
//! outer loop.
//!
//! A session is one JSONL file (header + append-only entries) under a
//! caller-chosen directory — project-local by default, because a path
//! relative to the project survives renames and moves. The session layer
//! is the *policy owner* around the tabit-engine engine: it selects the model
//! for each outer loop (from `tabit-config`), adopts the parsed log as
//! its resident state at open, commits each tool-use roundtrip atomically
//! as the item stream closes it (plus steers, model switches, and
//! discard markers through the same one commit door), and folds the
//! engine's item stream into the serializable [`SessionEvent`] list a
//! frontend consumes.
//!
//! Native targets only: sessions are filesystem-backed (and UUIDv7 ids
//! need OS entropy), so this crate deliberately does not build for
//! `wasm32-unknown-unknown`. The browser-compatible surface remains the
//! rig crates.
//!
//! Terminology (see AGENTS.md): one [`Session::prompt`] is one **outer
//! loop**; a **turn** is one model call within it; the **tool-use
//! roundtrip** is the boundary between a turn's tool calls and the next
//! model call. Steering and the extension framework are future
//! insertions at that boundary; tool-call policy mounts through the
//! hooks seam ([`SessionBuilder::hooks`]), assembled by the binary —
//! this crate carries no policy of its own. (The default gate is the
//! `tabit-gate` crate's in-process hook, assembled by the `tabit-core`
//! binary since 2026-09; the earlier `gate` extension was deleted.)
//!
//! # Example
//!
//! ```no_run
//! # async fn example() -> Result<(), tabit_session::SessionError> {
//! use std::sync::Arc;
//! use tabit_config::{AuthConfig, TabitConfig};
//! use tabit_session::{ModelSelection, SessionBuilder, SessionStore};
//!
//! let config = Arc::new(TabitConfig::load_default()?);
//! let auth = Arc::new(AuthConfig::load_default()?);
//! let store = SessionStore::project_default();
//! let selection = ModelSelection::new("lmstudio", "openai/gpt-oss-20b");
//!
//! let mut session = SessionBuilder::new(store, config, auth, Some(selection))?
//!     .create("C:/work/project")?;
//! let run = session.prompt("explain this repository").await;
//! println!("{}", run.output);
//!
//! // Resuming is the same builder with `.resume(&path, cwd)` instead
//! // of `.create(cwd)` — the log is the state, the caller's cwd the
//! // world (the header records none). A fresh session leaves no file
//! // behind until its first user message.
//! # Ok(())
//! # }
//! ```
//!
//! [`Session::prompt`]: crate::Session::prompt

mod attachments;
mod compaction;
pub mod edge;
mod endpoint;
mod error;
mod interaction;
mod model;
mod modification;
mod notice;
mod parser;
mod prompt;
mod registry;
pub(crate) mod replay;
pub mod services;
mod session;
pub mod skills;
mod stats;
mod store;
pub mod subagent;
pub mod subagent_pool;
mod subprocess;

// The durable-conversation layer, extracted to tabit-log (2026-08):
// re-exposed as modules so internal `crate::` paths and the public
// surface stay stable through the extraction.
pub use tabit_log::context_manager;
pub use tabit_log::entry;
pub use tabit_log::ids;
pub use tabit_log::lock;
pub use tabit_log::tree;
pub use tabit_log::writer;

pub use context_manager::{CheckoutError, ContextManager};
pub use endpoint::{
    FrontendStream, OpenSessionSource, SessionCommandLink, SessionHost, SessionHostData,
    SessionHostMount, SessionHostWiring, SessionInfo, SessionSource, mount_frontend,
};
pub use entry::{
    EntryKind, SESSION_FORMAT_MAJOR, SESSION_FORMAT_MINOR, SessionEntry, SessionHeader,
};
pub use error::SessionError;
pub use interaction::InteractionHub;
pub use model::validate_selection;
pub use notice::NoticeSink;
pub use parser::Parsed;
pub use prompt::{build_system_prompt, build_system_prompt_with_base};
pub use registry::{CatalogStatus, CurrentWorld, ModelRegistry, WorldCell, current_world};
pub use session::{
    AbortHandle, DEFAULT_MAX_TURNS, MailboxHandle, ModelFactory, RewindSummary, RunOutcome,
    RunSummary, Session, SessionBuilder, TOOL_CONCURRENCY,
};
pub use stats::{ModelStats, ModelUsage, SessionStats, UsageLedger};
pub use store::{SessionStore, SessionSummary};
pub use tabit_protocol::{
    EventFrame, ModelSelection, PROTOCOL_VERSION, ServerControlFrame, ServerFrame, SessionCommand,
    SessionEvent, StreamId,
};
pub use tabit_wire::node::{Channel, Node};
pub use tree::{SessionTree, TreeFault};
pub use writer::{SessionWriter, SharedBuffer, WriteBuffer};

#[cfg(test)]
mod tests;
