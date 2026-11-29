//! Contract between the scheduler and harness adapters (spec §7).
//!
//! Adapters run one native turn. They stream every native frame through the
//! [`EventSink`]; the engine journals the frames and the resilience layer uses
//! them as heartbeats. Adapters never write the database themselves.

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub const AGENTS: [&str; 5] = ["codex", "claude", "deepseek", "antigravity", "acp"];

/// `{provider, model, mode}` selection (spec §6.4).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Route {
    pub provider: String,
    pub model: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct AdapterCapabilities {
    pub mid_turn_input: bool,
    pub native_images: bool,
    pub native_fork: bool,
    pub native_rollback: bool,
    pub options: Vec<OptionDescriptor>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OptionDescriptor {
    pub key: String,
    pub label: String,
    pub kind: OptionKind,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum OptionKind {
    /// None means the adapter has no current probe for this model.
    Select { values: Option<Vec<String>>, default: Option<String> },
    Bool { default: bool, can_enable: Option<bool> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteOptionError {
    Unknown(String),
    WrongType(String),
    DisallowedValue(String),
}

impl std::fmt::Display for RouteOptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(key) => write!(f, "执行端未声明路由选项 {key}"),
            Self::WrongType(key) => write!(f, "路由选项 {key} 的值类型有误"),
            Self::DisallowedValue(key) => write!(f, "路由选项 {key} 的值不在可选范围内"),
        }
    }
}

impl std::error::Error for RouteOptionError {}

impl AdapterCapabilities {
    /// Unknown keys and incorrect types are conclusive even before a probe.
    /// A well-typed choice has either a known support decision or no data yet.
    fn option_support(&self, key: &str, value: &Value) -> Result<Option<bool>, RouteOptionError> {
        let descriptor = self.options.iter().find(|option| option.key == key)
            .ok_or_else(|| RouteOptionError::Unknown(key.into()))?;
        Ok(match (&descriptor.kind, value) {
            (OptionKind::Bool { .. }, Value::Bool(false)) => Some(true),
            (OptionKind::Bool { can_enable, .. }, Value::Bool(true)) => *can_enable,
            (OptionKind::Select { values, .. }, Value::String(s)) => {
                values.as_ref().map(|values| values.contains(s))
            }
            _ => return Err(RouteOptionError::WrongType(key.into())),
        })
    }

    fn check_option(&self, key: &str, value: &Value) -> Result<(), RouteOptionError> {
        if self.option_support(key, value)? == Some(false) {
            return Err(RouteOptionError::DisallowedValue(key.into()));
        }
        Ok(())
    }

    pub(crate) fn validate_option_types(&self, route: &Route) -> Result<(), RouteOptionError> {
        for (key, value) in &route.options {
            let _ = self.option_support(key, value)?;
        }
        Ok(())
    }

    pub(crate) fn options_resolved(&self, route: &Route) -> bool {
        route.options.iter().all(|(key, value)| self.option_support(key, value) != Ok(None))
    }

    pub fn validate_options(&self, route: &Route) -> Result<(), RouteOptionError> {
        route.options.iter().try_for_each(|(key, value)| self.check_option(key, value))
    }

    pub(crate) fn sanitize_stored_options(&self, route: &mut Route) -> Vec<String> {
        let mut ignored = Vec::new();
        route.options.retain(|key, value| {
            let valid = self.check_option(key, value).is_ok();
            if !valid {
                ignored.push(key.clone());
            }
            valid
        });
        ignored
    }
}

/// Inputs of one native turn (spec §7.1 run options).
#[derive(Clone, Debug)]
pub struct RunRequest {
    pub ticket: i64,
    pub job: i64,
    pub turn: i64,
    pub agent: String,
    pub prompt: String,
    /// Validated immutable PNG/JPEG snapshot bytes for this turn.
    pub images: Vec<crate::images::ImageInput>,
    pub cwd: PathBuf,
    pub route: Route,
    /// readonly | ask | partial | full | auto | legacy
    pub profile: String,
    pub writable: bool,
    /// Native session to resume, if any.
    pub session_id: Option<String>,
    /// Collaboration bus access for this turn (`docs/dev/collab-bus.md`).
    pub bus: Option<BusGrant>,
}

/// Loopback MCP endpoint and a bearer token valid for one job turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusGrant {
    pub url: String,
    pub token: String,
}

/// One item emitted by an adapter during a turn.
#[derive(Clone, Debug)]
pub enum AdapterEvent {
    /// A journaled event: `native`, `delta`, `message.boundary`,
    /// `permission.effective`, `route.selected`, `note.deferred`, ...
    Journal { kind: String, data: Value },
    /// Native session id known early (persist before the turn completes so a
    /// retry can resume it; spec §9.2 D.1).
    Session(String),
    /// A native tool started (`id`); the watchdog switches to tool timeouts.
    ToolStarted(String),
    /// A native tool finished.
    ToolFinished(String),
    /// The harness announced its own retry/backoff; extend the idle timer.
    NativeRetry { after: Option<Duration> },
    /// Waiting on an approval; timers pause until the next frame.
    AwaitingApproval,
}

/// Channel the adapter writes events to. A closed channel means the engine
/// discarded the turn (cancelled or superseded); adapters should stop.
pub type EventSink = mpsc::UnboundedSender<AdapterEvent>;

/// Engine services available to an adapter during a turn.
pub trait TurnHost: Send + Sync {
    /// Ask for approval of an action; resolves false when denied/unattended.
    fn approve(&self, action: Value) -> BoxFuture<'static, bool>;
    /// Unconsumed mailbox notes for this job: `{seq, sender, body}`.
    fn pending_notes(&self) -> Vec<Value>;
    /// Mark notes consumed during this turn (logs `note.accepted`).
    fn accept_notes(&self, seqs: &[i64]);
    /// Publish a validated Claude result before waiting for process cleanup.
    /// A subsequent segment retracts the provisional result.
    fn claude_result(&self, _record: Option<&Value>) -> Result<(), AdapterError> { Ok(()) }
    /// A main-loop result with usage but no final reply to preserve on stop.
    fn claude_intermediate_result(&self, _record: &Value) -> Result<(), AdapterError> {
        self.claude_result(None)
    }
}

/// Successful terminal of a native turn.
#[derive(Clone, Debug)]
pub struct RunOutcome {
    pub text: String,
    pub session_id: Option<String>,
}

/// Failure classes (spec §9.2 C).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    Network,
    RateLimited,
    Overloaded,
    Stalled,
    ProcessCrashed,
    /// Provider/model not reachable or not configured right now.
    RouteUnavailable,
    Auth,
    Billing,
    Permission,
    Protocol,
    InputTooLarge,
    OutputLimit,
    SessionMismatch,
    Cancelled,
    Other,
}

impl ErrorClass {
    pub fn breaks_thread(self) -> bool {
        matches!(self, Self::InputTooLarge | Self::SessionMismatch | Self::Protocol)
    }
}

/// Structured adapter failure. `message` is operator-facing Chinese text and
/// must never contain credentials or raw stderr.
#[derive(Clone, Debug)]
pub struct AdapterError {
    pub class: ErrorClass,
    pub message: String,
    pub http_status: Option<u16>,
    pub retry_after: Option<Duration>,
    /// Session that was active when the failure happened (for resume).
    pub session_id: Option<String>,
    /// Short redacted code for journals, e.g. `exit:1`, `http:503`.
    pub code: Option<String>,
}

impl AdapterError {
    /// A provider subscription window was exhausted, rather than API billing.
    pub fn quota_exhausted(&self) -> bool {
        self.code.as_deref().is_some_and(|c| c.starts_with("quota:"))
    }

    /// The native harness already exhausted its own bounded retries. This
    /// trusted adapter code prevents multiplying the same failed work again.
    pub fn native_retry_exhausted(&self) -> bool {
        self.code.as_deref().is_some_and(|c| c.starts_with("native:retry_exhausted:"))
    }

    pub fn new(class: ErrorClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
            http_status: None,
            retry_after: None,
            session_id: None,
            code: None,
        }
    }
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for AdapterError {}

/// Catalog in the spec §7.2 JSON shape.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Catalog {
    pub value: Value,
}

/// A harness adapter. Implementations must be cancellation-aware: when
/// `cancel` fires they interrupt natively, then kill the process tree.
pub trait Adapter: Send + Sync {
    fn agent(&self) -> &'static str;
    /// Whether this harness exposes a supplied collaboration grant on this route and profile.
    fn mounts_bus(&self, profile: &str, _route: &Route) -> bool {
        crate::protocol::is_full(profile) && matches!(self.agent(), "codex" | "claude" | "deepseek")
    }

    /// Without a route, declare the adapter's option keys and types. Model
    /// restrictions can remain unknown until a route has been probed.
    fn capabilities(&self, _route: Option<&Route>) -> AdapterCapabilities {
        AdapterCapabilities::default()
    }
    /// Describe a model in a published catalog without re-probing each row.
    fn catalog_options(&self, route: &Route, _model: &Value) -> Vec<OptionDescriptor> {
        self.capabilities(Some(route)).options
    }
    fn catalog(&self) -> BoxFuture<'static, anyhow::Result<Catalog>>;
    /// Subprocess-free description of locally configured defaults.
    fn local_catalog(&self) -> Value {
        Value::Null
    }
    fn catalog_revision(&self) -> String {
        self.agent().to_owned()
    }
    /// Public CLI metadata, queried only during full refresh.
    fn cli_info(&self) -> BoxFuture<'static, Value> {
        Box::pin(async { serde_json::json!({"version":null,"compatibility":"unverified"}) })
    }
    /// Refresh capabilities for an already selected execution route. Adapters
    /// may narrow discovery while preserving live source and model validation.
    /// `None` preserves the engine's shared full-catalog fallback. Complete
    /// delegation menus and manual refreshes continue to use `catalog`.
    fn catalog_for_route(&self, _route: Route) -> Option<BoxFuture<'static, anyhow::Result<Catalog>>> {
        None
    }
    fn run(
        &self,
        request: RunRequest,
        host: Arc<dyn TurnHost>,
        events: EventSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<RunOutcome, AdapterError>>;
    /// Refresh the provider prompt cache of `request.session_id` without
    /// changing that session: the request must carry exactly the prefix the
    /// session's next real turn will send. `None` when unsupported.
    fn keepalive(
        &self,
        _request: RunRequest,
        _host: Arc<dyn TurnHost>,
        _events: EventSink,
        _cancel: CancellationToken,
    ) -> Option<BoxFuture<'static, Result<RunOutcome, AdapterError>>> {
        None
    }
}
