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
//! The tabit frontend protocol: the one vocabulary every frontend and
//! transport shares (FRONTEND.md is the contract).
//!
//! Commands are fire-and-forget with total semantics — outcomes arrive
//! as events, never as responses. Events are stamped with the stream
//! that produced them and serialize flat next to their stamp, so one
//! line on the wire is one [`EventFrame`]. The crate owns its shapes:
//! nothing here depends on the engine, so engine refactors cannot
//! churn the wire silently (the reason this vocabulary left
//! tabit-session).
//!
//! Consumers: tabit-session (the backend mints and emits), the
//! backend's JSON stdio edge (serialization), and frontends (transport
//! clients over the frozen wire) — all against these types, no
//! codegen, no persistence internals.

mod events;
mod model;
pub mod points;
mod protocol;
pub mod templates;
mod usage;

pub use events::tags;
pub use events::{
    AvailableExtension, AvailableExtensionTool, AvailableSession, AvailableSkill, DiscardedMessage,
    ExtensionConflict, ExtensionConflictKind, ExtensionsCatalog, NoticeId, NoticeLevel,
    RunFailedKind, SessionEvent, StartupNotice, ToolResultStatus,
};
pub use model::{
    AvailableModel, AvailableProvider, CatalogChannelStatus, CatalogState, Cost, ModelFacts,
    ModelSelection, ProviderAuth, ProviderStatus,
};
pub use protocol::command_tags;
pub use protocol::{
    ApiKey, EventFrame, MessageOrigin, PROTOCOL_VERSION, ServerControlFrame, ServerFrame,
    SessionCommand, StreamId, to_wire_line,
};
pub use usage::Usage;
