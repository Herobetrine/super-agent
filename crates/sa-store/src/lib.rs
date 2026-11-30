//! Super Agent ticket journal (SQLite) access.

mod activity;
pub use activity::mcp_call_key;
pub mod catalog_cache;
mod feed;
mod follow_queue;
pub use follow_queue::{HoldReason, QueuedFollow};
pub mod efficiency;
pub mod delivery;
mod harness_activity;
pub mod journal;
pub mod knowledge;
pub mod ledger;
pub mod model;
pub mod prices;
mod native_activity;
pub mod notify;
mod progress;
pub mod projects;
pub mod providers;
pub mod quota;
pub mod schema;
pub mod search;
pub mod store;
pub mod t3_import;
pub mod title;
pub mod triage;
pub mod usage;
pub mod evaluation;

pub use model::*;
pub use schema::{STUDIO_PLAN, TICKET_META};
pub use search::{SearchHit, SearchStatus};
pub use store::{DB_FILE, Store, default_data_dir};
pub use title::TitleSource;
pub use triage::{StatusCode, StatusInputs, resolve_status};
pub use usage::{JobUsage, TicketUsage, TokenCounts, UsageScope};
