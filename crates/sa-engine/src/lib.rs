//! Super Agent scheduler (port of `runtime/engine*.cjs`).
//!
//! Behavior reference: `docs/dev/engine-spec.md`.
//! - `engine`: admission loop, turn execution, commit and failure handling.
//! - `dispatch`: streamed and final `SA_*` commands.
//! - `adapter`: contract between the engine and harness adapters.
//! - `knowledge`: shared per-project knowledge base (`SA_MEMO`).
//! - `resilience`: stall watchdog, error classification, retry policy,
//!   circuit breaker and provider rotation.
//! - `activity`: live per-job activity and status badges for the UI.

pub mod activity;
pub mod advice;
pub mod checkpoints;
pub mod git_checkpoints;
pub mod safe_restore;
pub use git_checkpoints::{CheckpointPreview, RestoreError, RestoreReceipt, RestoreScope, TurnCheckpoint};
pub mod check_suggestions;
mod checks;
pub mod adapter;
pub mod autonomy;
pub mod context;
pub mod context_selection;
pub mod db;
pub mod delivery;
pub mod dispatch;
pub mod engine;
pub mod execution_policy;
pub mod follow_queue;
pub mod guides;
pub mod images;
pub mod integration_queue;
pub mod job;
pub mod knowledge;
pub mod owner;
pub mod pause;
mod power;
pub mod protocol;
mod questions;
pub mod operations;
pub mod orchestration;
pub mod project_git;
pub mod resilience;
pub mod runner;
pub mod services;
pub mod scm;
pub mod workspaces;
mod verification;
pub mod stuck;
pub mod trials;
mod triage;

pub use activity::{ActivityPhase, BadgeTone, JobActivity, RetryInfo};
pub use engine::{CancelJobError, CreateParams, Engine, EngineOptions};
pub use follow_queue::{FollowOutcome, Promotion, NotQueued, ResumeConfirmationRequired};
pub use sa_store::{HoldReason, QueuedFollow};
pub use pause::PauseStatus;
pub use sa_store::knowledge::KnowledgeEntry;
