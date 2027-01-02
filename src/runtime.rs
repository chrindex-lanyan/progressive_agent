//! Durable single-agent runtime. Journal facts are not executable permissions.
//! Runtime database calls share one blocking worker. The coordinator holds only
//! process-local admission state and releases it before disk or network I/O.
#[cfg(all(test, target_os = "linux"))]
use crate::journal::SessionControls;
use crate::journal::{ModelSelection, SessionLifecycle, SessionMetadata};
use crate::projection::{is_effective_history, is_history, message_from_reader, verified_asset};
#[cfg(all(test, target_os = "linux"))]
use crate::projection::{project_snapshot, replay_events, system_message};
use crate::prompts::{self, PromptSettings, ResolvedPrompt};
use crate::provider_settings::{CatalogSource, ProviderSettings};
#[cfg(all(test, target_os = "linux"))]
use crate::providers::catalog::ModelDefinition;
use crate::providers::chat::{self, ChatClient, Completion, ProviderConfig};
use crate::providers::registry::{ActiveModel, ProviderRegistry};
mod state;
use state::{
    CallSlot, Coordinator, ManualCompact, Owner, RunnerGuard, Session, Step, TurnOutcome, Waiting,
};
#[cfg(test)]
#[path = "../tests/unit/runtime/support.rs"]
mod test_support;
#[cfg(test)]
use test_support::{
    AppendRejectionGate, ControlCommitGate, InputBatchGate, ModelAdmissionGate, SnapshotGate,
};
#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/unit/runtime/anthropic_vertical.rs"]
mod anthropic_vertical_tests;
mod approval;
pub(crate) mod auto_continue_tools;
mod budget;
mod controls;
pub(crate) mod fork;
mod instructions;
#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/unit/runtime/instructions.rs"]
mod instructions_tests;
mod job_tools;
mod management;
#[cfg(test)]
#[path = "../tests/unit/runtime/management.rs"]
mod management_tests;
mod mcp_tools;
mod models;
mod plan_tools;
mod plugin_tools;
mod questions;
mod recall_tools;
mod recovery;
#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/unit/runtime/responses_vertical.rs"]
mod responses_vertical_tests;
mod retry;
mod runner;
mod search_tools;
mod settings;
pub(crate) mod skills;
#[cfg(test)]
#[path = "../tests/unit/runtime/stop_matrix.rs"]
mod stop_matrix_tests;
mod team;
mod team_messaging;
mod team_runs;
mod team_tools;
mod web_read_tools;
pub use team_runs::ActiveRunRegistry;
mod team_coordinator;
pub use team_coordinator::TeamCoordinator;
mod title_tools;
pub(crate) use title_tools::SetSessionTitle;
pub(crate) mod tool_description;
mod tool_loop;
mod turn;
mod usage;
use crate::storage::{
    AppendOutcome, AssetRef, ControlFlag, EventDraft, JournalEvent, Storage, VersionedControls,
};
use crate::tools::{Risk, ToolError, ToolHost, ToolOutcome};
use crate::wire::{BUSY, CONFLICT, NOT_READY, RpcError, STORAGE_ERROR, notification};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Forward only the gate's static reason and counts, never the full audit.
fn copy_context_block(source: &Value, destination: &mut Value) {
    for field in [
        "context_block_reason",
        "context_input_tokens",
        "context_input_limit_tokens",
    ] {
        if let Some(value) = source.get(field) {
            destination[field] = value.clone();
        }
    }
}

fn compaction_skipped(reason: &str) -> bool {
    matches!(
        reason,
        "l2_disabled"
            | "compaction_disabled"
            | "root_image_context_protected"
            | "provider_continuation_protected"
            | "l2_no_legal_coverage"
            | "l2_protected_tool"
            | "l2_input_limit"
            | "l2_recent_window"
            | "l2_no_new_history"
    )
}

fn default_max_team_members() -> u32 {
    crate::team::DEFAULT_MAX_TEAM_MEMBERS as u32
}

fn default_blackboard_enabled_by_default() -> bool {
    true
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeSettings {
    /// Retired legacy turn limits. Kept only so old TOML/JSON/member limits
    /// still deserialize; runtime admission never reads them.
    #[serde(default, skip_serializing)]
    pub max_steps: u32,
    #[serde(default, skip_serializing)]
    pub max_tool_calls: u32,
    #[serde(default, skip_serializing)]
    pub max_requests: u32,
    #[serde(default, skip_serializing)]
    pub max_turn_seconds: u64,
    /// Optional operator cap on estimated input per request. None follows the
    /// selected model's input-only context window; output is budgeted separately.
    pub context_budget_tokens: Option<usize>,
    pub cumulative: crate::budget::BudgetSettings,
    pub empty_reply_limit: u32,
    pub model_retry_limit: u32,
    /// Retired fields kept only so legacy TOML/JSON overlays still deserialize.
    #[serde(default, skip_serializing)]
    pub tool_failure_help_threshold: u32,
    #[serde(default, skip_serializing)]
    pub clock_notice_enabled: bool,
    #[serde(default, skip_serializing)]
    pub clock_notice_interval_minutes: u64,
    #[serde(default, skip_serializing)]
    pub progress_reminder_enabled: bool,
    #[serde(default, skip_serializing)]
    pub progress_reminder_rounds: u64,
    #[serde(default, skip_serializing)]
    pub progress_reminder_steps: u64,
    #[serde(default, skip_serializing)]
    pub progress_reminder_minutes: u64,
    /// Retired KB wrapup flag; kept only so legacy TOML overlays still deserialize.
    #[serde(default, skip_serializing)]
    pub kb_wrapup_reminder: bool,
    /// Startup TOML baseline only. Older workspace overlays and RPC clients
    /// may still send this field, but it is never published as Harness state.
    #[serde(skip_serializing)]
    pub team_enabled_by_default: bool,
    /// Startup TOML baseline for per-session blackboard default (defaults ON).
    /// Managed globally via `workbench.settings.{get,save}`, never Harness state.
    #[serde(default = "default_blackboard_enabled_by_default", skip_serializing)]
    pub blackboard_enabled_by_default: bool,
    /// Maximum active (non-archived) child members allowed per session team.
    #[serde(default = "default_max_team_members")]
    pub max_team_members: u32,
    pub approval_timeout_seconds: u64,
    /// L1/L2 context compaction. Enabled by default; fitting requests without
    /// compaction pressure keep the frozen v2 snapshot path.
    pub compaction: crate::compaction::CompactionSettings,
    /// Independent read-only skill sources; frozen at the next step.
    pub skills: crate::skills::SkillSettings,
    pub context_policy: crate::context_policy::ContextPolicy,
}
impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            max_steps: 0,
            max_tool_calls: 0,
            max_requests: 0,
            max_turn_seconds: 0,
            context_budget_tokens: None,
            cumulative: crate::budget::BudgetSettings::default(),
            empty_reply_limit: 5,
            model_retry_limit: 5,
            tool_failure_help_threshold: 5,
            clock_notice_enabled: false,
            clock_notice_interval_minutes: crate::context::DEFAULT_REMINDER_MINUTES,
            progress_reminder_enabled: false,
            progress_reminder_rounds: 5,
            progress_reminder_steps: 30,
            progress_reminder_minutes: crate::context::DEFAULT_REMINDER_MINUTES,
            kb_wrapup_reminder: false,
            team_enabled_by_default: false,
            blackboard_enabled_by_default: default_blackboard_enabled_by_default(),
            max_team_members: default_max_team_members(),
            approval_timeout_seconds: 86400,
            compaction: crate::compaction::CompactionSettings::default(),
            skills: crate::skills::SkillSettings::default(),
            context_policy: crate::context_policy::ContextPolicy::default(),
        }
    }
}
impl RuntimeSettings {
    /// Effective input-only limit for the currently selected model window.
    pub fn effective_input_budget(&self, window: u32) -> usize {
        self.context_budget_tokens
            .map_or(window as usize, |cap| cap.min(window as usize))
    }

    pub fn validate(&self) -> Result<(), RpcError> {
        if self
            .context_budget_tokens
            .is_some_and(|budget| !(1..=16777216).contains(&budget))
            || !(1..=100).contains(&self.empty_reply_limit)
            || self.model_retry_limit > 10
            || !(1..=crate::team::MAX_TEAM_MEMBERS as u32).contains(&self.max_team_members)
            || !(1..=2592000).contains(&self.approval_timeout_seconds)
        {
            return Err(RpcError::invalid_params(
                "runtime budgets/timeouts are outside supported bounds",
            ));
        }
        self.compaction
            .validate()
            .map_err(RpcError::invalid_params)?;
        self.skills.validate().map_err(RpcError::invalid_params)?;
        self.context_policy
            .validate()
            .map_err(RpcError::invalid_params)?;
        self.cumulative
            .validate()
            .map_err(RpcError::invalid_params)?;
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopMode {
    Boundary,
    Immediate,
}

/// One immutable runtime+prompt generation. Saves publish a whole new Arc, so
/// begin-step and read-only projections can never observe half of a save.
#[derive(Clone)]
pub(crate) struct LiveConfiguration {
    pub(crate) settings: RuntimeSettings,
    pub(crate) prompts: PromptSettings,
}

/// Keeps drain/readiness barriers from observing zero leaders before the
/// activation sweep has considered pending input/wakes. Drop on panic too.
struct ActivationSweep(Arc<RuntimeService>);
impl Drop for ActivationSweep {
    fn drop(&mut self) {
        self.0.leaders.fetch_sub(1, Ordering::SeqCst);
        self.0.changed.notify_waiters();
    }
}

type RuntimeStoreTask = Box<dyn FnOnce() + Send>;

/// Bound concurrent in-flight member LLM requests so parallel child spawns do
/// not stampede rate-limited enterprise gateways simultaneously.
pub(super) const MAX_CONCURRENT_MEMBER_REQUESTS: usize = 4;

// Only journal-derived output is reusable. SQL rows, coordinator state and
// the contents of referenced assets are observed afresh for every request.
#[derive(Serialize, Deserialize)]
struct WindowSummary {
    usage: Value,
    approvals: Value,
    snapshots: Vec<JournalEvent>,
    finished: Option<Value>,
}

struct CachedWindow {
    session: Uuid,
    revision: u64,
    version: crate::storage::RecoveryVersion,
    configuration: std::sync::Weak<LiveConfiguration>,
    registry: std::sync::Weak<ProviderRegistry>,
    bytes: Box<[u8]>,
}

enum StateRead {
    Cached(Arc<CachedWindow>),
    Fresh(Vec<JournalEvent>, Vec<JournalEvent>),
}

pub struct RuntimeService {
    // Immutable pre-ledger evidence captured before activation, never reset by resume.
    legacy_budget: Mutex<HashMap<Uuid, crate::budget::LegacyUsage>>,
    store: Arc<Mutex<Storage>>,
    store_worker: OnceLock<std::sync::mpsc::Sender<RuntimeStoreTask>>,
    tools: Arc<ToolHost>,
    backend: Arc<dyn crate::workspace_backend::WorkspaceBackend>,
    /// Optional explicit user-level AGENTS.md. Unit tests default to none;
    /// production captures only HOME/.agents/AGENTS.md, never model input.
    instruction_user_file: RwLock<Option<PathBuf>>,
    /// Captured operator HOME root, never a model-supplied directory.
    skill_user_dir: RwLock<Option<PathBuf>>,
    history_access: OnceLock<Arc<crate::history_access::HistoryAccess>>,
    jobs: OnceLock<Arc<crate::jobs::JobService>>,
    plugin_supervisor: OnceLock<Arc<crate::plugin_supervisor::PluginSupervisor>>,
    /// Actual ingress listener, set by the host after binding (including port 0).
    pub(crate) webui_port: AtomicU16,
    plugin_registry: OnceLock<Arc<crate::plugin_registry::PluginRegistry>>,
    mcp_manager: OnceLock<Arc<crate::mcp::McpManager>>,
    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    provider: Option<Arc<ChatClient>>,
    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    provider_config: Option<ProviderConfig>,
    /// Hot-swappable snapshot. A turn step keeps its own resolved
    /// `ActiveModel`, so replacing this never rewrites an executing turn.
    registry: RwLock<Arc<ProviderRegistry>>,
    catalog_source: RwLock<CatalogSource>,
    provider_settings: Option<ProviderSettings>,
    /// Serializes validate/install/persist so the file and the live registry
    /// can never disagree. Filesystem IO happens outside every registry lock.
    catalog_write: tokio::sync::Mutex<()>,
    /// Live, hot-swappable configuration generation. A step freezes one Arc at
    /// admission, so a concurrent save cannot mix old runtime with new prompts.
    configuration: RwLock<Arc<LiveConfiguration>>,
    events: broadcast::Sender<Value>,
    team_member_runs: OnceLock<Arc<ActiveRunRegistry>>,
    team_coordinator: OnceLock<std::sync::Weak<TeamCoordinator>>,
    member_model_permits: Arc<tokio::sync::Semaphore>,
    generation: Uuid,
    coord: Mutex<Coordinator>,
    ready: AtomicBool,
    recovered: AtomicBool,
    closing: AtomicBool,
    shutdown_token: CancellationToken,
    poisoned: AtomicBool,
    storage_poisoned: Arc<AtomicBool>,
    transcript_preview_cache: Arc<Mutex<Option<Arc<DecodedTranscriptPreview>>>>,
    state_window_cache: Mutex<Option<Arc<CachedWindow>>>,
    workspace_gate: Arc<crate::workspace_gate::WorkspaceGate>,
    leaders: AtomicUsize,
    changed: Notify,
    #[cfg(test)]
    control_commit_gate: Mutex<Option<Arc<ControlCommitGate>>>,
    #[cfg(test)]
    append_rejection_gate: Mutex<Option<Arc<AppendRejectionGate>>>,
    #[cfg(test)]
    model_admission_gate: Mutex<Option<Arc<ModelAdmissionGate>>>,
    #[cfg(test)]
    question_answer_gate: Mutex<Option<Arc<ModelAdmissionGate>>>,
    #[cfg(test)]
    input_batch_gate: Mutex<Option<Arc<InputBatchGate>>>,
    #[cfg(test)]
    pending_input_fence_gate: Mutex<Option<Arc<InputBatchGate>>>,
    #[cfg(test)]
    snapshot_gate: Mutex<Option<Arc<SnapshotGate>>>,
    #[cfg(all(test, target_os = "linux"))]
    notify_race_gates: Mutex<HashMap<tests::NotifyRaceSite, Arc<ModelAdmissionGate>>>,
    #[cfg(any(test, debug_assertions))]
    team_notify_failure: AtomicBool,
}
fn default_instruction_user_file() -> Option<PathBuf> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        crate::platform::user_home_dir().map(|home| home.join(".agents").join("AGENTS.md"))
    }
}

enum AppendGuard {
    SnapshotSkillSelection(Option<Uuid>),
}

fn problem(message: &str) -> RpcError {
    RpcError::new(CONFLICT, message)
}
fn invalid_team_history() -> RpcError {
    problem("invalid team message history").with_data(json!({"code":"invalid_team_input_history"}))
}
fn now() -> String {
    Utc::now().to_rfc3339()
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, RpcError> {
    serde_json::to_vec(value).map_err(|_| problem("cannot encode runtime value"))
}
fn parse<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, RpcError> {
    serde_json::from_value(value).map_err(|_| problem("invalid durable runtime record"))
}
fn all_events(store: &Storage, session: Uuid) -> Result<Vec<JournalEvent>, RpcError> {
    // events() is a paged wire read but verifies the whole physical journal on
    // every page. Recovery needs every event, so verify one complete snapshot.
    store.observed_journal(session)
}
struct RecoveredAuthority {
    version: Option<crate::storage::RecoveryVersion>,
    read_only: bool,
    ever_direct: bool,
    count: usize,
}

/// Rebuild the session-level read-only boundary from committed inputs. Only a
/// real User/OperatorVerification batch unlocks tools; pure team batches leave a
/// session read-only until a direct batch has been consumed. Once a consumed
/// batch contains direct user/operator input the session keeps that authority for
/// later pure-team batches; the latch is monotonic and never derived from team
/// notifications. `request.snapshot.input_ids` is the authoritative consumed
/// batch; `user.message.step_id` only identifies when an event was appended,
/// which can be older when a committed input is recovered into a later snapshot.
/// Pre-snapshot direct records use the input row's durable consumption as the
/// legacy fallback. Invalid/ambiguous history fails closed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InputAuthority {
    Direct,
    Team,
    Job,
}

#[derive(Default)]
struct TeamInputAuthority {
    inputs: HashMap<Uuid, InputAuthority>,
    consumed_read_only: Option<bool>,
    /// A main snapshot consumed direct user/operator input. This is the
    /// monotonic `ever_direct` latch; unlike `consumed_read_only` it is never
    /// cleared by a later pure-team batch.
    consumed_direct: bool,
    /// A main snapshot was observed. Legacy fallback must not override the
    /// snapshot boundary once a usable snapshot exists.
    snapshot_seen: bool,
    /// Direct records observed before the first main snapshot. They may
    /// establish legacy authority only when the corresponding input row proves
    /// consumption; an injected-but-unconsumed crash record must not.
    legacy_direct_ids: HashSet<Uuid>,
    /// Input rows whose `consumed_by` is already durable. Snapshot membership
    /// is independent proof; this set is only the legacy fallback.
    consumed_inputs: HashSet<Uuid>,
}

fn consumed_input_ids(store: &Storage, session: Uuid) -> Result<HashSet<Uuid>, RpcError> {
    Ok(store
        .list_inputs(session)?
        .into_iter()
        .filter(|input| input.consumed_by.is_some())
        .map(|input| input.id)
        .collect())
}

impl TeamInputAuthority {
    /// Track direct records that may predate the snapshot mechanism. Legacy
    /// events can carry an `input_id` distinct from their event id, so accept
    /// both identities when matching durable input consumption.
    fn note_legacy_direct(&mut self, event: &JournalEvent) {
        if self.snapshot_seen {
            return;
        }
        self.legacy_direct_ids.insert(event.event_id);
        if let Some(id) = event
            .payload
            .get("input_id")
            .and_then(Value::as_str)
            .and_then(|value| Uuid::parse_str(value).ok())
            .filter(|value| !value.is_nil())
        {
            self.legacy_direct_ids.insert(id);
        }
    }

    fn observe(&mut self, event: &JournalEvent) -> Result<(), RpcError> {
        use crate::journal::InputOrigin;
        if event.kind == "request.snapshot" {
            return self.observe_snapshot(event);
        }
        if event.kind != "user.message" {
            return Ok(());
        }
        let invalid = invalid_team_history;
        let payload = &event.payload;
        let versioned = payload.get("rendering_version").is_some();
        let has_team = payload.get("team_message").is_some();
        let has_completion = payload.get("team_completion").is_some();
        let has_manual_completion = payload.get("team_manual_completion").is_some();
        if !versioned && !has_team && !has_completion && !has_manual_completion {
            // Legacy direct user/operator records carry no rendering marker and
            // no team metadata. Each is an independent direct-user batch. The
            // latch still requires durable consumption of the matching input.
            if let Some(origin) = payload.get("origin") {
                let origin: InputOrigin =
                    serde_json::from_value(origin.clone()).map_err(|_| invalid())?;
                if !origin.is_direct() {
                    return Err(invalid());
                }
            }
            self.inputs.insert(event.event_id, InputAuthority::Direct);
            if let Some(id) = payload
                .get("input_id")
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
                .filter(|value| !value.is_nil())
            {
                self.inputs.insert(id, InputAuthority::Direct);
            }
            self.note_legacy_direct(event);
            return Ok(());
        }
        let rendering_version = payload["rendering_version"].as_u64();
        if !matches!(rendering_version, Some(1 | 2)) {
            return Err(invalid());
        }
        let completion_rendering = matches!(
            payload.get("origin").and_then(Value::as_str),
            Some("team_completion" | "team_manual_completion")
        );
        if !completion_rendering && rendering_version != Some(1) {
            return Err(invalid());
        }
        let _step_id = payload
            .get("step_id")
            .and_then(Value::as_str)
            .and_then(|value| Uuid::parse_str(value).ok())
            .filter(|value| !value.is_nil())
            .ok_or_else(invalid)?;
        let origin = payload
            .get("origin")
            .cloned()
            .ok_or_else(invalid)
            .and_then(|value| {
                serde_json::from_value::<InputOrigin>(value).map_err(|_| invalid())
            })?;
        let authority = match origin {
            InputOrigin::TeamMessage => {
                if has_completion || has_manual_completion {
                    return Err(invalid());
                }
                let metadata = payload.get("team_message").ok_or_else(invalid)?;
                crate::context::validate_team_message_metadata(metadata).map_err(|_| invalid())?;
                InputAuthority::Team
            }
            InputOrigin::TeamCompletion => {
                if has_team || has_manual_completion {
                    return Err(invalid());
                }
                let metadata = payload.get("team_completion").ok_or_else(invalid)?;
                crate::context::validate_team_completion_metadata(metadata)
                    .map_err(|_| invalid())?;
                InputAuthority::Team
            }
            InputOrigin::TeamManualCompletion => {
                if has_team || has_completion {
                    return Err(invalid());
                }
                let metadata = payload.get("team_manual_completion").ok_or_else(invalid)?;
                crate::context::validate_manual_completion_metadata(metadata)
                    .map_err(|_| invalid())?;
                InputAuthority::Team
            }
            InputOrigin::JobCompletion => {
                if has_team || has_completion || has_manual_completion {
                    return Err(invalid());
                }
                // Pure JOB batches neither grant authority nor erase a preceding
                // Team read-only boundary. Other members of this batch decide.
                self.inputs.insert(event.event_id, InputAuthority::Job);
                return Ok(());
            }
            InputOrigin::User | InputOrigin::OperatorVerification => {
                if has_team || has_completion || has_manual_completion {
                    return Err(invalid());
                }
                InputAuthority::Direct
            }
        };
        self.inputs.insert(event.event_id, authority);
        if authority == InputAuthority::Direct {
            self.note_legacy_direct(event);
        }
        Ok(())
    }

    /// The snapshot's `input_ids` is the exact consumed batch. Unknown input
    /// identities make the history inconsistent, so the whole boundary fails
    /// closed instead of falling back to step grouping.
    fn observe_snapshot(&mut self, event: &JournalEvent) -> Result<(), RpcError> {
        let payload = &event.payload;
        if payload["purpose"] != json!("main") {
            return Ok(());
        }
        let Some(ids) = payload.get("input_ids").and_then(Value::as_array) else {
            return Ok(());
        };
        self.snapshot_seen = true;
        if ids.is_empty() {
            return Ok(());
        }
        let mut direct = false;
        let mut team = false;
        for id in ids {
            let Some(id) = id
                .as_str()
                .and_then(|value| Uuid::parse_str(value).ok())
                .filter(|value| !value.is_nil())
            else {
                return Err(invalid_team_history());
            };
            match self.inputs.get(&id) {
                Some(InputAuthority::Direct) => direct = true,
                Some(InputAuthority::Team) => team = true,
                Some(InputAuthority::Job) => {}
                None => return Err(invalid_team_history()),
            }
        }
        if direct {
            self.consumed_direct = true;
            self.consumed_read_only = Some(false);
        } else if team {
            self.consumed_read_only = Some(true);
        }
        Ok(())
    }

    fn read_only(&self) -> bool {
        if self.ever_direct() {
            return false;
        }
        if let Some(read_only) = self.consumed_read_only {
            return read_only;
        }
        if self.snapshot_seen {
            // A usable snapshot exists but no non-empty batch was consumed
            // through it. Never let an unconsumed direct record grant tools.
            return true;
        }
        // No snapshot evidence. An empty history is a new session and remains
        // writable for its first input; any recorded input without a proven
        // direct latch is fail-closed.
        !self.inputs.is_empty()
    }

    /// A consumed direct batch, or a pre-snapshot direct record whose input row
    /// proves consumption. Team-only history never qualifies.
    fn ever_direct(&self) -> bool {
        self.consumed_direct
            || self
                .legacy_direct_ids
                .iter()
                .any(|id| self.consumed_inputs.contains(id))
    }

    fn with_consumed(consumed_inputs: HashSet<Uuid>) -> Self {
        Self {
            consumed_inputs,
            ..Self::default()
        }
    }

    fn read(store: &Storage, session: Uuid) -> Result<(bool, bool, usize), RpcError> {
        let mut authority = Self::with_consumed(consumed_input_ids(store, session)?);
        let mut count = 0;
        store.visit_observed_journal(session, |event| {
            count += 1;
            authority.observe(event)
        })?;
        Ok((authority.read_only(), authority.ever_direct(), count))
    }
}

fn message_from(store: &Storage, event: &JournalEvent) -> Result<Value, RpcError> {
    message_from_reader(&|reference| store.read_asset(reference), event)
}
fn model_message_from(store: &Storage, event: &JournalEvent) -> Result<Value, RpcError> {
    crate::projection::model_message_from_reader(&|reference| store.read_asset(reference), event)
}
fn presentation_message(message: &Value, operator_model_response: bool) -> (Value, bool) {
    let (value, truncated, _) =
        presentation_message_sections(message, operator_model_response, None);
    (value, truncated)
}

/// Completion notices can carry a 256 KiB report, while the transcript display
/// window is much smaller. Keep the displayed notice valid JSON and cap only
/// the display copy; the injected model-visible notice and the durable input
/// remain complete.
fn transcript_user_display(original: &str, origin: Option<&str>) -> Value {
    let fallback = || json!({"role":"user","content":original});
    if !matches!(
        origin,
        Some("team_completion" | "team_manual_completion" | "team_message")
    ) || original.len() <= TRANSCRIPT_DISPLAY_BYTES
    {
        return fallback();
    }
    let Ok(mut notice) = serde_json::from_str::<Value>(original) else {
        return fallback();
    };
    let Some(object) = notice.as_object_mut() else {
        return fallback();
    };
    // Only rewrite structured `member_message_completion` payloads under
    // `team_message`; ordinary user/member JSON text stays untouched.
    if origin == Some("team_message")
        && object.get("kind").and_then(Value::as_str) != Some("member_message_completion")
    {
        return fallback();
    }
    let Some(report) = object
        .get("untrusted_report")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return fallback();
    };
    object.insert("untrusted_report_truncated".into(), json!(true));
    // Display-only discriminator: the full report is available through
    // team.completion.report, not in this transcript row.
    object.insert("untrusted_report_preview".into(), json!(true));
    let mut low = 0usize;
    let mut high = report.len().min(TRANSCRIPT_DISPLAY_REPORT_BYTES);
    while high > 0 && !report.is_char_boundary(high) {
        high -= 1;
    }
    let mut best: Option<String> = None;
    let build_notice = |object: &mut serde_json::Map<String, Value>, end: usize| {
        let mut preview = report[..end].to_owned();
        preview.push_str(TRANSCRIPT_DISPLAY_REPORT_MARKER);
        object.insert("untrusted_report".into(), json!(preview));
        serde_json::to_string(object).ok()
    };
    if let Some(encoded) = build_notice(object, high)
        && encoded.len() <= TRANSCRIPT_DISPLAY_BYTES
    {
        return json!({"role":"user","content":encoded});
    }
    while low <= high {
        let mut mid = low + (high - low) / 2;
        while mid > low && !report.is_char_boundary(mid) {
            mid -= 1;
        }
        if let Some(encoded) = build_notice(object, mid)
            && encoded.len() <= TRANSCRIPT_DISPLAY_BYTES
        {
            best = Some(encoded);
            if mid == high {
                break;
            }
            let mut next = mid + 1;
            while next <= high && !report.is_char_boundary(next) {
                next += 1;
            }
            low = next;
        } else {
            if mid == 0 {
                break;
            }
            high = mid - 1;
        }
    }
    match best.or_else(|| build_notice(object, 0)) {
        Some(content) => json!({"role":"user","content":content}),
        None => fallback(),
    }
}

fn presentation_message_sections(
    message: &Value,
    operator_model_response: bool,
    version: Option<tool_description::Version>,
) -> (Value, bool, bool) {
    let (thinking, mut thinking_truncated) = if operator_model_response {
        crate::providers::anthropic::presentation_thinking(message)
    } else {
        (None, false)
    };
    // Private fields are omitted, not clipped. Avoid cloning them into the preview.
    let mut value = match message.as_object() {
        Some(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| {
                    key.as_str() != crate::providers::continuation::FIELD
                        && key.as_str() != crate::images::MESSAGE_FIELD
                        && (key.as_str() != "reasoning_content" || thinking.is_none())
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
        None => message.clone(),
    };
    if let Some(thinking) = thinking {
        value["reasoning_content"] = thinking.into();
    }
    let mut truncated = false;
    for name in ["content", "reasoning_content"] {
        if let Some(s) = value.get(name).and_then(Value::as_str)
            && s.len() > TRANSCRIPT_DISPLAY_BYTES
        {
            let preview = if name == "reasoning_content" {
                thinking_truncated = true;
                // The transcript's small thinking window follows the tail.
                let mut start = s.len() - TRANSCRIPT_DISPLAY_BYTES;
                while !s.is_char_boundary(start) {
                    start += 1;
                }
                s[start..].to_owned()
            } else {
                let mut end = TRANSCRIPT_DISPLAY_BYTES;
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                s[..end].to_owned()
            };
            value[name] = preview.into();
            truncated = true;
        }
    }
    if let Some(calls) = value.get_mut("tool_calls").and_then(Value::as_array_mut) {
        if calls.len() > 64 {
            calls.truncate(64);
            truncated = true;
        }
        for call in calls {
            if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str) {
                // Compute the title from the persisted full arguments before
                // producing a bounded, business-only argument preview.
                let (business, title) = tool_description::split_call(
                    call["function"]["name"].as_str().unwrap_or_default(),
                    args,
                    version != Some(tool_description::Version::OptionalV2),
                );
                let arguments_truncated = business.len() > TRANSCRIPT_TOOL_ARGS_BYTES;
                // Large writes often put content before path. Index the file without
                // requiring the operator's change list to fetch every argument page.
                let file_path = if arguments_truncated
                    && operator_model_response
                    && matches!(
                        call["function"]["name"].as_str(),
                        Some("file.edit" | "file_edit" | "file.write" | "file_write")
                    ) {
                    #[derive(serde::Deserialize)]
                    struct FileTarget {
                        path: String,
                    }
                    serde_json::from_str::<FileTarget>(&business)
                        .ok()
                        .map(|target| target.path)
                        .filter(|path| path.len() <= 4096)
                } else {
                    None
                };
                let preview = if arguments_truncated {
                    let mut end = TRANSCRIPT_TOOL_ARGS_BYTES;
                    while !business.is_char_boundary(end) {
                        end -= 1;
                    }
                    truncated = true;
                    Some(business[..end].to_owned())
                } else if let std::borrow::Cow::Owned(business) = business {
                    Some(business)
                } else {
                    None
                };
                if let Some(preview) = preview {
                    call["function"]["arguments"] = preview.into();
                }
                if arguments_truncated {
                    call["arguments_truncated"] = json!(true);
                }
                if let Some(path) = file_path {
                    call["display_path"] = path.into();
                }
                if let Some(title) = title {
                    call["display_description"] = json!(title);
                }
            }
        }
    }
    (value, truncated || thinking_truncated, thinking_truncated)
}

impl RuntimeService {
    pub(crate) fn workspace_backend(&self) -> &Arc<dyn crate::workspace_backend::WorkspaceBackend> {
        &self.backend
    }

    pub(crate) fn workspace_gate(&self) -> &Arc<crate::workspace_gate::WorkspaceGate> {
        &self.workspace_gate
    }

    pub(crate) fn configure_plugin_registry(
        &self,
        registry: Arc<crate::plugin_registry::PluginRegistry>,
    ) {
        if self.plugin_registry.set(registry).is_ok() {
            self.refresh_provider_plugins();
        }
    }

    fn enabled_provider_plugins(
        &self,
    ) -> Option<Vec<crate::plugin_registry::PluginProviderDeclaration>> {
        self.plugin_registry
            .get()
            .map(|registry| registry.enabled_provider_plugins())
    }

    pub(crate) fn refresh_provider_plugins(&self) {
        if let Some(plugins) = self.enabled_provider_plugins() {
            self.registry().set_provider_plugins(&plugins);
        }
    }

    pub fn configure_plugin_supervisor(
        &self,
        supervisor: Arc<crate::plugin_supervisor::PluginSupervisor>,
    ) {
        self.configure_plugin_registry(Arc::clone(supervisor.registry()));
        let _ = self.plugin_supervisor.set(supervisor);
    }
    pub(crate) fn tool_supervisor(
        &self,
    ) -> Option<&Arc<crate::plugin_supervisor::PluginSupervisor>> {
        self.plugin_supervisor.get()
    }
    pub fn configure_mcp_manager(&self, manager: Arc<crate::mcp::McpManager>) {
        let _ = self.mcp_manager.set(manager);
    }

    pub fn new(
        store: Arc<Mutex<Storage>>,
        tools: Arc<ToolHost>,
        provider: Option<Arc<ChatClient>>,
        provider_config: Option<ProviderConfig>,
        settings: RuntimeSettings,
        events: broadcast::Sender<Value>,
    ) -> Arc<Self> {
        let registry = Arc::new(ProviderRegistry::from_legacy_with_budget(
            provider_config.clone(),
            provider.clone(),
            settings.context_budget_tokens,
        ));
        let storage_poisoned = Self::storage_guard(&store);
        let workspace_gate = store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .workspace_gate();
        Arc::new(Self {
            store_worker: OnceLock::new(),
            store,
            storage_poisoned,
            transcript_preview_cache: Arc::default(),
            state_window_cache: Mutex::default(),
            workspace_gate,
            backend: Arc::new(crate::workspace_backend::LocalBackend::new(tools.clone())),
            tools,
            instruction_user_file: RwLock::new(default_instruction_user_file()),
            skill_user_dir: RwLock::new(skills::default_user_dir()),
            history_access: OnceLock::new(),
            jobs: OnceLock::new(),
            plugin_supervisor: OnceLock::new(),
            webui_port: AtomicU16::new(0),
            plugin_registry: OnceLock::new(),
            mcp_manager: OnceLock::new(),
            team_member_runs: OnceLock::new(),
            team_coordinator: OnceLock::new(),
            member_model_permits: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_MEMBER_REQUESTS,
            )),
            registry: RwLock::new(registry),
            catalog_source: RwLock::new(CatalogSource::Config),
            provider_settings: None,
            catalog_write: tokio::sync::Mutex::new(()),
            configuration: RwLock::new(Arc::new(LiveConfiguration {
                settings,
                prompts: PromptSettings::default(),
            })),
            #[cfg(test)]
            provider,
            #[cfg(test)]
            provider_config,
            events,
            generation: Uuid::new_v4(),
            coord: Mutex::new(Coordinator::default()),
            legacy_budget: Mutex::new(HashMap::new()),
            ready: AtomicBool::new(false),
            recovered: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            shutdown_token: CancellationToken::new(),
            poisoned: AtomicBool::new(false),
            leaders: AtomicUsize::new(0),
            changed: Notify::new(),
            #[cfg(test)]
            control_commit_gate: Mutex::new(None),
            #[cfg(test)]
            append_rejection_gate: Mutex::new(None),
            #[cfg(test)]
            model_admission_gate: Mutex::new(None),
            #[cfg(test)]
            question_answer_gate: Mutex::new(None),
            #[cfg(test)]
            input_batch_gate: Mutex::new(None),
            #[cfg(test)]
            pending_input_fence_gate: Mutex::new(None),
            #[cfg(test)]
            snapshot_gate: Mutex::new(None),
            #[cfg(all(test, target_os = "linux"))]
            notify_race_gates: Mutex::new(HashMap::new()),
            #[cfg(any(test, debug_assertions))]
            team_notify_failure: AtomicBool::new(false),
        })
    }
    // Capture once at construction, never acquire Store under coord or a ToolHost lock.
    fn storage_guard(store: &Mutex<Storage>) -> Arc<AtomicBool> {
        match store.lock() {
            Ok(store) => store.poison_flag(),
            Err(error) => {
                let flag = error.into_inner().poison_flag();
                flag.store(true, Ordering::Release);
                flag
            }
        }
    }

    fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire) || self.storage_poisoned.load(Ordering::Acquire)
    }

    /// Clones the current immutable catalog snapshot. A concurrent swap keeps
    /// this `Arc` alive for the caller's whole operation, so one request never
    /// observes two different catalogs.
    pub(crate) fn registry(&self) -> Arc<ProviderRegistry> {
        self.registry
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// One immutable configuration generation for a new step or a read-only
    /// projection. Cloning the Arc freezes runtime and prompts together.
    pub(crate) fn live_configuration(&self) -> Arc<LiveConfiguration> {
        self.configuration
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(crate) fn live_settings(&self) -> RuntimeSettings {
        self.live_configuration().settings.clone()
    }

    pub(crate) fn install_history_access(&self, access: Arc<crate::history_access::HistoryAccess>) {
        let _ = self.history_access.set(access);
    }

    pub(crate) fn install_jobs(&self, jobs: Arc<crate::jobs::JobService>) {
        let _ = self.jobs.set(jobs);
    }

    pub(crate) fn jobs(&self) -> Option<Arc<crate::jobs::JobService>> {
        self.jobs.get().cloned()
    }

    pub(super) fn read_only_tool_names(&self) -> Vec<&'static str> {
        vec![
            "file.read",
            "file.list",
            "file.glob",
            "file.search",
            crate::tools::GIT_DIFF_TOOL,
            crate::tools::SYSTEM_TIME_TOOL,
            "help",
            "task.plan.get",
        ]
    }

    pub(super) fn team_read_only_tool_allowed(&self, name: &str) -> bool {
        self.read_only_tool_names().contains(&name) || team_messaging::LEADER_NAMES.contains(&name)
    }

    pub(super) fn session_team_read_only(&self, session: Uuid) -> bool {
        self.lock()
            .sessions
            .get(&session)
            .is_some_and(|state| state.team_read_only)
    }

    /// Wire-name to canonical-name projection derived from the exact tools in
    /// this request. Tool-less and non-main snapshots therefore record an empty
    /// mapping instead of claiming that a global registry was exposed.
    pub(super) fn tool_name_mapping(tools: &[Value]) -> Value {
        let mut mapping = serde_json::Map::new();
        for definition in tools {
            if let Some(wire) = definition["function"]["name"].as_str() {
                mapping.insert(wire.to_owned(), json!(core_tool_name(wire)));
            }
        }
        Value::Object(mapping)
    }

    pub(crate) fn live_prompts(&self) -> PromptSettings {
        self.live_configuration().prompts.clone()
    }

    /// Atomically publish both editable scopes. This is the only install used
    /// by a validated harness save/reset: a reader can see the old generation
    /// or the new one, never old runtime with new prompts.
    pub(crate) fn install_configuration(&self, settings: RuntimeSettings, prompts: PromptSettings) {
        *self
            .configuration
            .write()
            .unwrap_or_else(|error| error.into_inner()) =
            Arc::new(LiveConfiguration { settings, prompts });
        self.changed.notify_waiters();
    }

    /// Test-only scope installs. Production save/reset always uses
    /// install_configuration so both scopes advance in one generation.
    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn install_runtime_settings(&self, settings: RuntimeSettings) {
        let mut live = self
            .configuration
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let mut next = (**live).clone();
        next.settings = settings;
        *live = Arc::new(next);
        drop(live);
        self.changed.notify_waiters();
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn install_prompt_settings(&self, prompts: PromptSettings) {
        let mut live = self
            .configuration
            .write()
            .unwrap_or_else(|error| error.into_inner());
        let mut next = (**live).clone();
        next.prompts = prompts;
        *live = Arc::new(next);
        drop(live);
        self.changed.notify_waiters();
    }

    /// Public read-only snapshots for the harness settings API.
    pub fn runtime_settings(&self) -> RuntimeSettings {
        self.live_settings()
    }

    /// Deterministic integration fixture hook; never exposed through RPC.
    #[doc(hidden)]
    #[allow(dead_code)]
    pub fn disable_skill_user_dir_for_test(&self) {
        *self
            .skill_user_dir
            .write()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    /// Test-only user-root override. The test build defaults the user root to
    /// None so the developer's HOME never leaks into fixtures.
    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn set_skill_user_dir_for_test(&self, path: Option<PathBuf>) {
        *self
            .skill_user_dir
            .write()
            .unwrap_or_else(|error| error.into_inner()) = path;
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn set_instruction_user_file_for_test(&self, path: Option<PathBuf>) {
        *self
            .instruction_user_file
            .write()
            .unwrap_or_else(|error| error.into_inner()) = path;
    }

    pub fn web_read_proxy(&self) -> Option<String> {
        self.registry().network().snapshot().https()
    }

    pub fn set_web_read_proxy(&self, proxy: Option<String>) {
        self.registry().network().set(proxy);
    }

    pub(crate) fn proxy_routes(&self) -> crate::network::ProxyRoutes {
        self.registry().network().snapshot()
    }

    pub(crate) fn set_proxy_routes(&self, routes: crate::network::ProxyRoutes) {
        self.registry().network().publish(routes);
    }

    pub fn prompt_settings(&self) -> PromptSettings {
        self.live_prompts()
    }

    fn catalog_source(&self) -> CatalogSource {
        *self
            .catalog_source
            .read()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Publishes a fully built registry. No filesystem work runs here and no
    /// owner/step state is touched, so an executing turn keeps its frozen
    /// model; only future selection/resolution observes the new catalog.
    fn install_catalog(&self, registry: Arc<ProviderRegistry>, source: CatalogSource) {
        let protection = registry.credential_protection();
        let mut live = self
            .registry
            .write()
            .unwrap_or_else(|error| error.into_inner());
        registry.inherit_services(&live);
        *live = registry;
        self.tools.publish_credential_protection(protection);
        *self
            .catalog_source
            .write()
            .unwrap_or_else(|error| error.into_inner()) = source;
    }

    /// Notify failure from Core/Export only AFTER releasing the Store mutex.
    /// Internal fail-closed notification, never an RPC or a recovery permission.
    pub(crate) fn storage_failed(&self) {
        self.poison();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Coordinator> {
        // Poison never grants permission: all dispatch paths also test poisoned.
        self.coord.lock().unwrap_or_else(|e| {
            self.poisoned.store(true, Ordering::Release);
            self.storage_poisoned.store(true, Ordering::Release);
            e.into_inner()
        })
    }
    fn poison(&self) {
        self.poisoned.store(true, Ordering::Release);
        self.storage_poisoned.store(true, Ordering::Release);
        for s in self.lock().sessions.values() {
            if let Some(o) = &s.owner {
                o.cancel.cancel();
            }
        }
        // Jobs outlive their launching owner and may be silent. Revoke them
        // here too, without waiting for their next storage write to fail.
        if let Some(jobs) = self.jobs() {
            jobs.shutdown();
        }
        self.changed.notify_waiters();
    }
    async fn db<T, F>(&self, f: F) -> Result<T, RpcError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Storage) -> Result<T, RpcError> + Send + 'static,
    {
        if self.is_poisoned() {
            self.poison();
            return Err(RpcError::new(
                STORAGE_ERROR,
                "storage requires restart and recovery",
            ));
        }
        let store = self.store.clone();
        let handle = tokio::runtime::Handle::current();
        let work = move || {
            // Some committed controls wake their runner from this callback.
            let _entered = handle.enter();
            let mut store = store
                .lock()
                .map_err(|_| RpcError::new(STORAGE_ERROR, "storage mutex poisoned"))?;
            if store.is_poisoned() {
                return Err(RpcError::new(
                    STORAGE_ERROR,
                    "storage requires restart and recovery",
                ));
            }
            f(&mut store)
        };
        // Storage already serializes these calls. Keep their large, temporary
        // journal allocations on one thread instead of warming several heaps.
        let worker = self.store_worker.get_or_init(|| {
            let (sender, tasks) = std::sync::mpsc::channel::<RuntimeStoreTask>();
            // A failed spawn drops the receiver and disconnects every reply.
            let _ = std::thread::Builder::new()
                .name("pa-runtime-db".into())
                .spawn(move || {
                    for task in tasks {
                        task();
                    }
                });
            sender
        });
        let (reply, result) = tokio::sync::oneshot::channel();
        let _ = worker.send(Box::new(move || {
            let _ = reply.send(work());
        }));
        let result = result
            .await
            .map_err(|_| RpcError::new(STORAGE_ERROR, "storage worker failed"))
            .and_then(|v| v);
        if result
            .as_ref()
            .err()
            .is_some_and(|e| e.code == STORAGE_ERROR)
            || self.storage_poisoned.load(Ordering::Acquire)
        {
            self.poison();
        }
        result
    }
    async fn persist_controls(
        &self,
        session: Uuid,
        snapshot: VersionedControls,
    ) -> Result<(), RpcError> {
        let revision = snapshot.revision;
        #[cfg(test)]
        {
            let gate = self.control_commit_gate.lock().unwrap().clone();
            if let Some(gate) = gate.filter(|g| g.session == session && g.revision == revision) {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        let applied = self
            .db(move |store| store.commit_controls_if_newer(session, snapshot))
            .await?;
        // Rejection is expected only when a newer coordinator operation won.
        // Standalone compatibility writes must never silently unblock stale state.
        let superseded = self
            .lock()
            .sessions
            .get(&session)
            .is_some_and(|s| s.revision > revision);
        if !applied && !superseded {
            self.poison();
            return Err(problem("control revision conflicts with durable state"));
        }
        Ok(())
    }

    fn emit(&self, method: &str, params: Value) {
        let _ = self.events.send(notification(method, params));
    }
    async fn append_id(
        &self,
        session: Uuid,
        id: Uuid,
        kind: &str,
        payload: Value,
    ) -> Result<JournalEvent, RpcError> {
        self.append_id_guarded(session, id, kind, payload, None)
            .await
    }
    async fn append_main_snapshot(
        &self,
        session: Uuid,
        payload: Value,
        latest_selection_event_id: Option<Uuid>,
    ) -> Result<JournalEvent, RpcError> {
        self.append_id_guarded(
            session,
            Uuid::new_v4(),
            "request.snapshot",
            payload,
            Some(AppendGuard::SnapshotSkillSelection(
                latest_selection_event_id,
            )),
        )
        .await
    }
    async fn append_id_guarded(
        &self,
        session: Uuid,
        id: Uuid,
        kind: &str,
        payload: Value,
        guard: Option<AppendGuard>,
    ) -> Result<JournalEvent, RpcError> {
        let draft = EventDraft {
            event_id: id,
            session_id: session,
            kind: kind.into(),
            created_at: now(),
            payload,
        };
        #[cfg(test)]
        let rejected = {
            let mut gate = self.append_rejection_gate.lock().unwrap();
            let rejected = gate
                .as_ref()
                .is_some_and(|gate| gate.session == session && gate.kind == kind);
            if rejected {
                // One-shot: a retry after the fault exercises the real path.
                *gate = None;
            }
            rejected
        };
        let outcome = self
            .db(move |s| {
                #[cfg(test)]
                if rejected {
                    // Exactly the storage contract for a pre-write rejection:
                    // journal, index, receipt stores and `committed` are unchanged.
                    return Ok(AppendOutcome::RejectedBeforeWrite(RpcError::new(
                        CONFLICT,
                        "injected append rejection before write",
                    )));
                }
                let outcome = match &guard {
                    Some(AppendGuard::SnapshotSkillSelection(expected)) => s
                        .append_checking_latest(draft, skills::EVENT_KIND, |latest| {
                            skills::verify_latest_selection(latest, *expected)
                        }),
                    None => s.append(draft),
                };
                Ok(outcome)
            })
            .await?;
        match outcome {
            AppendOutcome::Committed(event) => {
                self.emit("session.event", json!({"session_id":session,"event":event}));
                Ok(event)
            }
            AppendOutcome::RejectedBeforeWrite(e) => Err(e),
            AppendOutcome::Indeterminate { error, .. } => {
                self.poison();
                Err(error)
            }
        }
    }
    async fn append(
        &self,
        session: Uuid,
        kind: &str,
        payload: Value,
    ) -> Result<JournalEvent, RpcError> {
        self.append_id(session, Uuid::new_v4(), kind, payload).await
    }
    async fn asset(&self, bytes: Vec<u8>) -> Result<AssetRef, RpcError> {
        self.db(move |s| s.put_asset(&bytes)).await
    }
    async fn history(&self, session: Uuid) -> Result<Vec<JournalEvent>, RpcError> {
        self.db(move |s| all_events(s, session)).await
    }
    async fn hydrate(&self, session: Uuid) -> Result<(), RpcError> {
        self.hydrate_observed(session, None).await
    }

    async fn hydrate_observed(
        &self,
        session: Uuid,
        observed: Option<RecoveredAuthority>,
    ) -> Result<(), RpcError> {
        let _workspace = self.workspace_gate.observe()?;
        let (already_hydrated, revision, cached_history_len) = {
            let c = self.lock();
            let state = c.sessions.get(&session);
            (
                state.is_some_and(|s| s.hydrated),
                state.map_or(0, |s| s.revision),
                state.and_then(|s| s.history_len),
            )
        };
        let recovering = observed.is_some();
        let read_authority = move |store: &Storage| {
            if let Some(observed) = observed
                && recovery::same_journal(store, session, &observed.version)?
            {
                return Ok((observed.read_only, observed.ever_direct, observed.count));
            }
            TeamInputAuthority::read(store, session)
        };
        if already_hydrated {
            // Warm hydrate is O(1) when the append-only event count is
            // unchanged. A changed count is revalidated from authoritative
            // user.message facts; invalid history makes the Session
            // unexecutable until a fresh process/recovery can prove history.
            if !recovering
                && cached_history_len == Some(self.db(move |s| s.event_count(session)).await?)
            {
                return Ok(());
            }
            #[cfg(test)]
            if let Some(state) = self.lock().sessions.get_mut(&session) {
                state.history_scans = state.history_scans.saturating_add(1);
            }
            let boundary = self.db(move |s| read_authority(s)).await;
            let (read_only, ever_direct, history_len) = match boundary {
                Ok(boundary) => boundary,
                Err(error) => {
                    if let Some(state) = self.lock().sessions.get_mut(&session) {
                        state.hydrated = false;
                        state.team_read_only = true;
                        state.ever_direct = false;
                        state.history_len = None;
                        state.session_grants.clear();
                        state.revoke_member_approvals(&self.changed);
                    }
                    return Err(error);
                }
            };
            // A live owner already owns this boundary; never let an external
            // hydrate race it. An idle Session follows authoritative history.
            if let Some(state) = self.lock().sessions.get_mut(&session) {
                if state.owner.is_none() {
                    state.team_read_only = read_only;
                    state.ever_direct = ever_direct;
                    state.history_len = Some(history_len);
                } else {
                    // The live owner owns this boundary. Keep the cache dirty
                    // so the next idle hydrate re-evaluates the same history.
                    state.history_len = None;
                }
            }
            return Ok(());
        }
        let (controls, metadata, team_read_only, ever_direct, history_len, info) = self
            .db(move |s| {
                let (read_only, ever_direct, history_len) = read_authority(s)?;
                Ok((
                    s.controls_versioned(session)?,
                    s.session_metadata(session)?,
                    read_only,
                    ever_direct,
                    history_len,
                    s.get_session(session)?,
                ))
            })
            .await?;
        let mut c = self.lock();
        let s = c.sessions.entry(session).or_default();
        if s.revision == revision && !s.hydrated {
            s.revision = controls.revision;
            s.controls = controls.controls;
            s.metadata = Some(metadata);
            s.team_read_only = team_read_only;
            s.ever_direct = ever_direct;
            s.noninteractive = !info.interactive;
            s.history_len = Some(history_len);
            s.hydrated = true;
            if s.controls.user_stopped {
                s.stop = Some(StopMode::Immediate);
            }
        }
        Ok(())
    }
    /// Direct delivery can additionally present durable authorization to wake
    /// a user-stopped leader. Ordinary team input never enters that path.
    pub async fn notify_team_message(self: &Arc<Self>, session: Uuid) -> Result<(), RpcError> {
        self.notify_team_input(session).await?;
        self.wake_stopped_team_leader(session).await
    }

    /// Durable non-direct input arrival. Hydration precedes all wake work;
    /// duplicate notify never enqueues a second input or concurrent Owner.
    pub async fn notify_team_input(self: &Arc<Self>, session: Uuid) -> Result<(), RpcError> {
        #[cfg(any(test, debug_assertions))]
        if self.team_notify_failure.swap(false, Ordering::SeqCst) {
            return Err(problem("injected team message notify failure"));
        }
        self.hydrate(session).await?;
        self.changed.notify_waiters();
        self.kick(session);
        Ok(())
    }

    /// A durable JOB notice requests a run without clearing any safety gate or
    /// granting goal/human authority. A busy Owner consumes it at a safe boundary.
    pub(crate) async fn notify_job_input(self: &Arc<Self>, session: Uuid) -> Result<(), RpcError> {
        self.hydrate(session).await?;
        let pending = self
            .db(move |store| store.has_pending_job_notice(session))
            .await?;
        self.changed.notify_waiters();
        if pending {
            self.kick(session);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fail_next_team_message_notify(&self) {
        self.team_notify_failure.store(true, Ordering::SeqCst);
    }

    /// In-process integration-test fault injection. Integration tests link the
    /// library without `cfg(test)`, so this hidden method exists only in builds
    /// with debug assertions; it is not an RPC or release production control.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn fail_next_team_input_notify_for_test(&self) {
        self.team_notify_failure.store(true, Ordering::SeqCst);
    }

    pub fn configuration_status(&self) -> Value {
        let metadata = SessionMetadata {
            session_id: Uuid::nil(),
            lifecycle: SessionLifecycle::Active,
            selection: self.default_selection(),
            thinking_level: None,
            system_prompt: None,
            prompt_mode: crate::prompts::PromptMode::Override,
            permission_mode: crate::permission::PermissionMode::default(),
            revision: 0,
        };
        let live = self.live_configuration();
        self.configuration_for_metadata_with(&metadata, &live)
    }
    /// A lightweight workspace-wide observation, independent of the session list or its cursor.
    pub(crate) fn running_session_ids(&self) -> Vec<Uuid> {
        let mut sessions: Vec<_> = self
            .lock()
            .sessions
            .iter()
            .filter_map(|(&id, session)| {
                let owner = session.owner.as_ref()?;
                (session.is_active()
                    && !session.controls.user_stopped
                    && !owner.paused
                    && !owner.cancel.is_cancelled())
                .then_some(id)
            })
            .collect();
        sessions.sort_unstable();
        sessions
    }

    /// Sessions currently paused on a live human approval gate.
    pub(crate) fn pending_approval_session_ids(&self) -> Vec<Uuid> {
        let mut sessions: Vec<_> = self
            .lock()
            .sessions
            .iter()
            .filter_map(|(&id, session)| {
                // Stopping the leader leaves independently running members active.
                (session.is_active() && session.pending_approval_id().is_some()).then_some(id)
            })
            .collect();
        sessions.sort_unstable();
        sessions
    }

    #[cfg(debug_assertions)]
    pub fn fail_next_member_finalizer_for_test(&self, member_id: Uuid) {
        team_coordinator::FAIL_NEXT_FINALIZER
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(member_id);
    }

    pub async fn state(&self, session: Uuid) -> Result<Value, RpcError> {
        self.state_for_client(session, false, false).await
    }

    // Broadcast state never includes the operator's approval command view.
    pub async fn state_window(&self, session: Uuid) -> Result<Value, RpcError> {
        self.state_for_client(session, true, false).await
    }

    pub(crate) async fn state_for_client(
        &self,
        session: Uuid,
        window: bool,
        _operator: bool,
    ) -> Result<Value, RpcError> {
        const LIMIT: u32 = 50;
        let (active, waiting_for_team) = {
            let c = self.lock();
            let live = c.sessions.get(&session);
            (
                live.and_then(|s| s.owner.as_ref().map(|owner| owner.run)),
                live.is_some_and(|s| s.waiting_for_team()),
            )
        };
        let live = self.live_configuration();
        let registry = self.registry();
        let cache_window = window && self.recovered.load(Ordering::SeqCst);
        let cached = if cache_window {
            self.state_window_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .filter(|entry| {
                    entry.session == session
                        && entry.configuration.as_ptr() == Arc::as_ptr(&live)
                        && entry.registry.as_ptr() == Arc::as_ptr(&registry)
                })
                .cloned()
        } else {
            None
        };
        let (
            info,
            controls,
            inputs,
            runs,
            metadata,
            pending_question,
            window,
            version,
            observed,
            waiting_members,
        ) = self
            .db(move |s| {
                let info = s.get_session(session)?;
                let controls = s.controls(session)?;
                let metadata = s.session_metadata(session)?;
                let (inputs, runs, pending_question, window) = if window {
                    let (inputs, pending) = s.state_input_window(session, LIMIT)?;
                    let (runs, rounds, steps) = s.state_run_window(session, LIMIT, active)?;
                    let window = json!({"rounds":rounds,"steps":steps,"pending_inputs":pending,
                        "omitted_inputs":pending - inputs.len() as u64,
                        "omitted_runs":rounds - runs.len() as u64});
                    (inputs, runs, s.pending_question(session)?, Some(window))
                } else {
                    (
                        s.list_inputs(session)?,
                        s.list_runs(session)?,
                        s.pending_question(session)?,
                        None,
                    )
                };
                let version = if cache_window {
                    s.state_window_version(session)?
                } else {
                    None
                };
                let observed = if let Some(hit) = cached
                    && hit.revision == metadata.revision
                    && version.as_ref().is_some_and(|(v, _)| v == &hit.version)
                {
                    StateRead::Cached(hit)
                } else {
                    let (history, snapshots) = Self::state_history(s, session, window.is_some())?;
                    StateRead::Fresh(history, snapshots)
                };
                // Recheck the same busy predicate as the scheduler. A member
                // may have settled while its peers still have work.
                let waiting_members =
                    if waiting_for_team && !inputs.iter().any(|i| i.consumed_by.is_none()) {
                        let busy = s.busy_member_ids(session)?;
                        s.members(session)?
                            .into_iter()
                            .filter(|m| busy.contains(&m.id))
                            .map(|m| m.name)
                            .collect::<Vec<_>>()
                    } else {
                        Vec::new()
                    };
                Ok((
                    info,
                    controls,
                    inputs,
                    runs,
                    metadata,
                    pending_question,
                    window,
                    version,
                    observed,
                    waiting_members,
                ))
            })
            .await?;
        let configuration = self.configuration_from_registry(&metadata, &live, &registry);
        let WindowSummary {
            mut usage,
            approvals: approval_state,
            snapshots,
            finished,
        } = match observed {
            StateRead::Cached(hit) => serde_json::from_slice(&hit.bytes)
                .map_err(|_| problem("unable to decode cached window summary"))?,
            StateRead::Fresh(history, snapshots) => {
                let mut approvals = approval_projection(&history);
                approvals["evaluations"] = approval::approval_evaluations(&history).into();
                let mut usage = usage::project_with_checkpoint(
                    &history,
                    &configuration,
                    &live.settings,
                    |frozen| {
                        metadata.selection.as_ref().is_some_and(|selection| {
                            registry
                                .catalog()
                                .resolve_with_thinking(
                                    selection,
                                    metadata.thinking_level.as_deref(),
                                )
                                .is_ok_and(|model| {
                                    crate::projection::checkpoint_config_matches(
                                        frozen,
                                        &json!(model.config),
                                    )
                                })
                        })
                    },
                );
                usage["cumulative"] =
                    self.budget_projection(session, &history, &live.settings.cumulative)?;
                let finished = history
                    .iter()
                    .rev()
                    .find(|e| {
                        e.kind == "run.finished" && e.payload["context_block_reason"].is_string()
                    })
                    .map(|event| event.payload.clone());
                let summary = WindowSummary {
                    usage,
                    approvals,
                    snapshots,
                    finished,
                };
                if let Some((version, limit)) = version
                    && let Ok(bytes) = serde_json::to_vec(&summary)
                    && bytes.len() <= limit
                {
                    *self
                        .state_window_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(CachedWindow {
                        session,
                        revision: metadata.revision,
                        version,
                        configuration: Arc::downgrade(&live),
                        registry: Arc::downgrade(&registry),
                        bytes: bytes.into_boxed_slice(),
                    }));
                }
                summary
            }
        };
        let project_instructions = instructions::projection(self, &snapshots).await?;
        let skills = skills::projection(self, &snapshots).await?;
        let c = self.lock();
        let live = c.sessions.get(&session);
        usage["compaction"]["manual_pending"] =
            json!(live.is_some_and(|s| s.manual_compact == ManualCompact::Queued));
        usage["compaction"]["manual_running"] =
            json!(live.is_some_and(|s| s.manual_compact.running()));
        let mut result = json!({"session":info,"controls":controls,"inputs":inputs,"runs":runs,"metadata":metadata,
            "management_pending":live.is_some_and(|s|s.management.is_some()),
            "stop_mode":live.and_then(|s| s.stop),"stop_after_step_id":live.and_then(|s| s.stop_after),
            "active_run_id":live.and_then(|s| s.owner.as_ref().map(|o| o.run)),
            "pending_approval_id":live.and_then(|s|s.pending_approval_id()),
            "pending_approval_count":live.map_or(0, |s|s.pending_approvals().count()),
            "pending_question_id":pending_question.as_ref().map(|question|question.id),
            "pending_question":pending_question,
            "needs_input":pending_question.is_some(),
            "effective_controls":live.map(|s|s.controls.clone()),"control_persistence_pending":live.is_some_and(|s|s.control_pending),
            "auto_continue":live.map(|s|s.auto_continue.clone()).unwrap_or_default(),
            "configuration":configuration,"approval_state":approval_state,"project_instructions":project_instructions,"skills":skills,"usage":usage});
        // Reconnects can have a chat window newer than the failed turn.
        if let Some(finished) = finished
            && let Some(run) = result["runs"].as_array_mut().and_then(|runs| {
                runs.iter_mut()
                    .rev()
                    .find(|r| r["id"] == finished["run_id"])
            })
        {
            copy_context_block(&finished, run);
        }
        if let Some(window) = window {
            result["window"] = window;
        }
        if !waiting_members.is_empty() && live.is_some_and(|s| s.waiting_for_team()) {
            result["auto_continue_waiting_members"] = json!(waiting_members);
        }
        Ok(result)
    }

    /// Keep only the verified facts consumed by state projections, and frozen
    /// artifacts for the latest main snapshot (plus the latest instruction-load error).
    fn state_history(
        store: &mut Storage,
        session: Uuid,
        window: bool,
    ) -> Result<(Vec<JournalEvent>, Vec<JournalEvent>), RpcError> {
        fn fields(payload: &Value, keys: &[&str]) -> Value {
            Value::Object(
                keys.iter()
                    .filter_map(|key| {
                        payload
                            .get(*key)
                            .map(|value| ((*key).to_owned(), value.clone()))
                    })
                    .collect(),
            )
        }
        fn fact(event: &JournalEvent, payload: Value) -> JournalEvent {
            JournalEvent {
                schema_version: event.schema_version,
                session_id: event.session_id,
                seq: event.seq.clone(),
                event_id: event.event_id,
                kind: event.kind.clone(),
                created_at: event.created_at.clone(),
                payload,
                checksum: None, // projection only; the source was verified
            }
        }
        let mut history = Vec::new();
        let mut last_goal = None;
        let mut last_main = None;
        let mut last_instruction_error = None;
        let mut last_selection = None;
        let mut snapshot_selection = None;
        let mut last_run = None;
        let mut first_run = None;
        let mut seq = 0_u64;
        store.visit_state_history(session, window, |event, original_count| {
            seq += 1; // the verified sequence is contiguous and one-based
            let p = &event.payload;
            let payload = match event.kind.as_str() {
                "request.snapshot" | crate::projection::CHECKPOINT_KIND => {
                    if event.kind == "request.snapshot" && p["purpose"] == "main" {
                        last_main = Some((seq, fact(event, fields(p, &[
                                "purpose",
                                "projection_version",
                                "prompt_source",
                                "system_asset",
                                "project_instructions_version",
                                "project_instructions_asset",
                                "project_instructions_sha256",
                                "project_instructions",
                                "skills_version",
                                "skills_asset",
                                "skills_sha256",
                                "skills",
                            ]))));
                        if let Some(selection) = last_selection.take() {
                            snapshot_selection = Some(selection);
                        }
                    }
                    let mut view = fields(
                        p,
                        &[
                            "purpose",
                            "projection_version",
                            "context_plan_format_version",
                            "context_estimator",
                            "context_estimate_before_tokens",
                            "context_estimate_tokens",
                            "manual_compact",
                            "manual_l1_reuse",
                            "l1_preview_delta",
                            "context_summary_excerpted",
                            "context_summary_segmented",
                            "step_id",
                            "selection",
                            crate::projection::CHECKPOINT_FIELD,
                        ],
                    );
                    view["request_body_asset"] = fields(&p["request_body_asset"], &["bytes"]);
                    view["provider_config"] = if event.kind == crate::projection::CHECKPOINT_KIND {
                        p["provider_config"].clone()
                    } else {
                        fields(&p["provider_config"], &["profile", "model", "max_output_tokens"])
                    };
                    if p["projection_version"] == 4
                        && let Some(count) = original_count.or_else(|| p["context_event_ids"].as_array().map(Vec::len))
                    {
                        view["context_event_count"] = json!(count);
                    }
                    let plan = &p["context_plan_summary"];
                    let l2 = &plan["l2"];
                    view["context_plan_summary"] = json!({
                        "l1":fields(&plan["l1"], &["transforms", "replaced_bytes"]),
                        "l2":fields(l2, &["insertion_index", "keep_recent_messages", "l1_keep_recent_messages", "summary_asset"]),
                    });
                    view["context_plan_summary"]["l2"]["covered"] =
                        fields(&l2["covered"], &["count"]);
                    view
                }
                "model.failed" if !p["usage"].is_object() => return,
                "model.response" | "model.failed" => fields(
                    p,
                    &[
                        "run_id",
                        "step_id",
                        "purpose",
                        "snapshot_event_id",
                        "usage",
                        "forked",
                        "inspection_candidate",
                    ],
                ),
                "context.summary" => fields(
                    p,
                    &[
                        "status",
                        "mode",
                        "covered_count",
                        "summary_asset",
                        "usage",
                        "main_snapshot_event_id",
                        "reused",
                    ],
                ),
                "model.request.started" if crate::budget::retry_identity(p).is_some() => {
                    fields(p, &["attempt_id", "run_id", "attempt"])
                }
                "budget.opened" | "budget.admitted" | "budget.settled" => p.clone(),
                "run.started" => {
                    first_run.get_or_insert_with(|| (seq, fact(event, Value::Null)));
                    return;
                }
                "run.finished" | "run.interrupted" => {
                    last_run = Some((seq, fact(event, p.clone())));
                    if event.kind == "run.interrupted" {
                        Value::Null
                    } else {
                        return;
                    }
                }
                "goal.changed" | "goal.round" => {
                    last_goal = Some((seq, fact(event, fields(p, &["goal"]))));
                    return;
                }
                "skill.selection" => {
                    last_selection = Some((seq, fact(event, p.clone())));
                    return;
                }
                "audit.note" if p["action"] == "model_tool_batch_rejected" => fields(
                    p,
                    &[
                        "action",
                        "run_id",
                        "step_id",
                        "snapshot_event_id",
                        "usage",
                        "reason",
                        "tool_call_count",
                    ],
                ),
                "audit.note" if matches!(p["action"].as_str(), Some("manual_compact_failed" | "automatic_compact_failed" | "automatic_compact_skipped" | "context_blocked")) => {
                    fields(p, &["action", "reason", "summary_failure", "run_id", "mode", "step_id"])
                }
                "audit.note" if p["action"] == "project_instructions_unavailable" => {
                    last_instruction_error = Some((
                        seq,
                        fact(event, fields(p, &["action", "project_instructions"])),
                    ));
                    return;
                }
                "audit.note"
                    if matches!(
                        p["action"].as_str(),
                        Some(
                            "approval_started"
                                | "approval_evaluation"
                                | "manual_escalation_cleared"
                        )
                    ) =>
                {
                    fields(
                        p,
                        &[
                            "action",
                            "format_streak_reset",
                            "phase",
                            "source",
                            "format_failure",
                            "decision",
                            "category",
                            "fallback_reason",
                            "risk_reasons",
                            "call_id",
                            "tool",
                            "risk",
                            "run_id",
                            "step_id",
                            "tool_source",
                            "grant_scope",
                        ],
                    )
                }
                "tool.result" if p["format_error"] == true => fields(p, &["format_error"]),
                "tool.result" if p["format_streak_reset"] == true => {
                    fields(p, &["format_streak_reset"])
                }
                "tool.intent" => {
                    json!({"call_id":p["call_id"],"run_id":p["run_id"],"step_id":p["step_id"],"plan":fields(&p["plan"], &["name", "risk", "tool_source"])})
                }
                "approval.requested" => fields(p, &["member_id"]),
                "approval.decided" => fields(p, &["approved", "member_id", "reason"]),
                _ => return,
            };
            history.push((seq, fact(event, payload)));
        })?;
        // The last run is needed by cumulative usage, while every interruption
        // also participates in the approval state machine. Do not duplicate it.
        if let Some((seq, event)) = last_run {
            match history.binary_search_by_key(&seq, |(seq, _)| *seq) {
                Ok(index) => history[index].1 = event,
                Err(index) => history.insert(index, (seq, event)),
            }
        }
        for (seq, event) in first_run.into_iter().chain(last_goal) {
            let index = history.partition_point(|(known, _)| *known < seq);
            history.insert(index, (seq, event));
        }
        let mut snapshots: Vec<_> = last_main
            .into_iter()
            .chain(snapshot_selection)
            .chain(last_instruction_error)
            .collect();
        snapshots.sort_unstable_by_key(|(seq, _)| *seq);
        Ok((
            history.into_iter().map(|(_, event)| event).collect(),
            snapshots.into_iter().map(|(_, event)| event).collect(),
        ))
    }
    pub async fn request_compact(self: &Arc<Self>, session: Uuid) -> Result<Value, RpcError> {
        let queued = self.queue_compact(session).await?;
        let started = self.start_manual_compaction(session);
        let running = started
            || self
                .lock()
                .sessions
                .get(&session)
                .is_some_and(|state| state.manual_compact.running());
        Ok(
            json!({"command":"/compact","control_only":true,"queued":!running,
            "pending":true,"running":running,"already_queued":queued["already_queued"]}),
        )
    }

    async fn queue_compact(&self, session: Uuid) -> Result<Value, RpcError> {
        let _workspace = self.workspace_gate.execute()?;
        if !self.available() {
            return Err(RpcError::new(NOT_READY, "runtime is not available"));
        }
        self.hydrate(session).await?;
        // A local context stop is precisely what the summary can resolve.
        // Keep it paused; neither a session spending cap nor a review stop
        // authorizes this operation.
        let retry = self.context_retry_revision(session, None).await?;
        let already_queued = {
            let mut c = self.lock();
            let state = c
                .sessions
                .get_mut(&session)
                .ok_or_else(|| problem("missing session"))?;
            if !state.is_active() {
                return Err(problem("session is not active"));
            }
            if state.controls.needs_review
                || (state.controls.budget_exhausted
                    && !state.manual_compact.standalone()
                    && retry != Some(state.revision))
            {
                return Err(problem("请先处理待核验操作或已耗尽的预算，再压缩上下文"));
            }
            if state.management.is_some() || state.control_pending || state.stop_drains != 0 {
                return Err(RpcError::new(BUSY, "会话正在切换状态，请稍后重试"));
            }
            let already = state.manual_compact != ManualCompact::Idle;
            if !already {
                state.manual_compact = ManualCompact::Queued;
            }
            already
        };
        if !already_queued
            && let Err(error) = self
                .append(
                    session,
                    "audit.note",
                    json!({"action": "manual_compact_requested"}),
                )
                .await
        {
            if let Some(state) = self.lock().sessions.get_mut(&session) {
                state.manual_compact = ManualCompact::Idle;
            }
            return Err(error);
        }
        Ok(json!({"queued": true, "pending": true, "already_queued": already_queued}))
    }

    /// True when this process owns the provider-settings overlay and can
    /// persist direct managed credentials. Core advertises the matching
    /// capability only under this condition.
    pub fn supports_managed_credentials(&self) -> bool {
        self.provider_settings.is_some()
    }

    /// Read-only merged executor list. Explicit user entries and runtime
    /// discovered entries are both reported with their source; nothing is
    /// persisted or mutated here.
    pub fn discover_executors(&self) -> Value {
        crate::tools::executor_discovery_response(
            &self.backend.executor_info(),
            self.backend.location().is_local(),
        )
    }

    pub fn is_active(&self) -> bool {
        self.workspace_gate.is_active()
            && self.ready.load(Ordering::SeqCst)
            && self.recovered.load(Ordering::SeqCst)
            && !self.closing.load(Ordering::SeqCst)
            && !self.is_poisoned()
    }

    pub(crate) fn publish_workspace_controls(
        &self,
        controls: Vec<(Uuid, VersionedControls)>,
    ) -> Result<(), RpcError> {
        let mut coordinator = self
            .coord
            .lock()
            .map_err(|_| problem("runtime coordinator unavailable"))?;
        if coordinator
            .sessions
            .values()
            .any(|s| s.owner.is_some() || s.management.is_some() || s.control_pending)
        {
            return Err(problem(
                "workspace transition encountered live session state",
            ));
        }
        for (session, snapshot) in controls {
            if let Some(state) = coordinator.sessions.get_mut(&session) {
                if snapshot.revision < state.revision {
                    return Err(problem(
                        "workspace controls are older than the runtime cache",
                    ));
                }
                state.controls = snapshot.controls;
                state.revision = snapshot.revision;
                state.continue_requested = false;
                state.manual_compact = ManualCompact::Idle;
                state.stop_after = None;
            }
        }
        self.changed.notify_waiters();
        Ok(())
    }

    pub(crate) fn workspace_management_ready(&self) -> bool {
        self.recovered.load(Ordering::SeqCst)
            && !self.closing.load(Ordering::SeqCst)
            && !self.is_poisoned()
    }

    pub fn activate(self: &Arc<Self>) {
        let live = self.live_configuration();
        if !self.recovered.load(Ordering::SeqCst)
            || self.is_poisoned()
            || self.closing.load(Ordering::SeqCst)
            || live.settings.validate().is_err()
            || live.prompts.validate().is_err()
        {
            return;
        }
        if self.ready.swap(true, Ordering::SeqCst) {
            return;
        }
        // Never kick an empty session. Only pending user input or a durable
        // pending wake may create an Owner after the first ready boundary.
        // Count the activation sweep as leadership so drain/readiness barriers
        // cannot observe zero leaders before pending work is considered.
        self.leaders.fetch_add(1, Ordering::SeqCst);
        let service = self.clone();
        tokio::spawn(async move {
            let _sweep = ActivationSweep(service.clone());
            service.activate_ready().await;
        });
    }
    async fn activate_ready(self: &Arc<Self>) {
        let sessions: Vec<_> = self.lock().sessions.keys().copied().collect();
        for session in sessions {
            if !self.available() {
                return;
            }
            if self
                .db(move |s| s.has_pending_inputs(session))
                .await
                .unwrap_or(false)
            {
                self.kick(session);
            }
        }
    }
    pub fn shutdown(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.shutdown_token.cancel();
        self.ready.store(false, Ordering::SeqCst);
        for s in self.lock().sessions.values() {
            if let Some(o) = &s.owner {
                o.cancel.cancel();
            }
        }
        self.changed.notify_waiters();
    }
    pub async fn drain(&self, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, async {
            loop {
                let notified = self.changed.notified();
                tokio::pin!(notified);
                // Register before checking leaders/owners so a final
                // notify_waiters cannot be lost before notified.await.
                notified.as_mut().enable();
                if self.leaders.load(Ordering::SeqCst) == 0
                    && self.lock().sessions.values().all(|s| s.owner.is_none())
                {
                    break;
                }
                #[cfg(all(test, target_os = "linux"))]
                tests::pause_notify_race(self, tests::NotifyRaceSite::Drain).await;
                notified.await;
            }
        })
        .await;
    }
    pub async fn transcript(
        &self,
        session: Uuid,
        after: u64,
        limit: usize,
    ) -> Result<Value, RpcError> {
        self.transcript_after(session, after, limit, false).await
    }

    pub(crate) async fn transcript_preview(
        &self,
        session: Uuid,
        event_id: Uuid,
        section: TranscriptPreviewSection,
        cursor: TranscriptPreviewCursor,
        operator: bool,
    ) -> Result<Value, RpcError> {
        if matches!(section, TranscriptPreviewSection::Thinking) && !operator {
            return Err(preview_not_found());
        }
        let lease = self.workspace_gate.observe()?;
        let (event, version, assets, labels) = self
            .db(move |store| {
                let (event, version) = store.transcript_event(session, event_id)?;
                let event = event
                    .filter(|event| crate::projection::is_history(event))
                    .ok_or_else(preview_not_found)?;
                let labels = if matches!(section, TranscriptPreviewSection::ToolArguments(_))
                    && let Some(id) = event.payload["snapshot_event_id"]
                        .as_str()
                        .and_then(|s| Uuid::parse_str(s).ok())
                    && let Some(snapshot) = store.event_status(session, id)?
                {
                    tool_description::Version::from_marker(&snapshot.payload)?
                } else {
                    None
                };
                Ok((event, version, store.workspace_assets(), labels))
            })
            .await?;
        let cache = self.transcript_preview_cache.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _lease = lease;
            let cached = cache.lock().ok().and_then(|slot| {
                slot.as_ref()
                    .filter(|preview| {
                        preview.section == section && Arc::ptr_eq(&preview.event, &event)
                    })
                    .cloned()
            });
            let preview = if let Some(preview) = cached {
                // No old truth: stream the full digests again, without decoding
                // JSON or allocating another whole asset on each window.
                for asset in &preview.assets {
                    assets.verify(asset)?;
                }
                preview
            } else {
                let checked = std::cell::RefCell::new(Vec::new());
                let read = |reference: &AssetRef| {
                    let bytes = assets.read(reference)?;
                    let mut checked = checked.borrow_mut();
                    if checked.len() <= 64 && !checked.contains(reference) {
                        checked.push(reference.clone());
                    }
                    Ok(bytes)
                };
                let text = decode_transcript_preview(&read, &event, section, labels)?;
                let preview = Arc::new(DecodedTranscriptPreview {
                    event,
                    section,
                    text,
                    assets: checked.into_inner(),
                });
                version.verify()?;
                if preview.assets.len() <= 64
                    && preview.text.len() <= 16 * 1024 * 1024
                    && let Ok(mut cache) = cache.lock()
                {
                    *cache = Some(preview.clone());
                }
                preview
            };
            version.verify()?;
            transcript_preview_window(
                std::iter::once(preview.text.as_str()),
                cursor,
                matches!(section, TranscriptPreviewSection::Thinking),
            )
        })
        .await
        .map_err(|_| RpcError::new(STORAGE_ERROR, "transcript preview worker failed"))?;
        if result
            .as_ref()
            .err()
            .is_some_and(|error| error.code == STORAGE_ERROR)
            || self.is_poisoned()
        {
            self.poison();
            return result.and(Err(RpcError::new(
                STORAGE_ERROR,
                "storage requires restart and recovery",
            )));
        }
        result
    }

    pub(crate) async fn transcript_after(
        &self,
        session: Uuid,
        after: u64,
        limit: usize,
        operator: bool,
    ) -> Result<Value, RpcError> {
        self.transcript_page(session, TranscriptCursor::After(after), limit, operator)
            .await
    }

    pub(crate) async fn transcript_older(
        &self,
        session: Uuid,
        before: Option<u64>,
        limit: usize,
        operator: bool,
    ) -> Result<Value, RpcError> {
        self.transcript_page(session, TranscriptCursor::Earlier(before), limit, operator)
            .await
    }

    async fn transcript_page(
        &self,
        session: Uuid,
        cursor: TranscriptCursor,
        limit: usize,
        operator: bool,
    ) -> Result<Value, RpcError> {
        if !(1..=128).contains(&limit) {
            return Err(RpcError::invalid_params("transcript limit must be 1..128"));
        }
        let windows_paths = cfg!(windows) && self.backend.local_tool_host().is_some();
        self.db(move |store| match cursor {
            TranscriptCursor::After(after) if store.verified_transcript_end(session, after)? => {
                Ok(json!({"session_id":session,"messages":[],"next_seq":after.to_string(),"has_more":false,
                    "late_messages":[],"late_messages_truncated":false}))
            }
            _ => store.with_transcript_page(session, cursor, limit, operator, |page, read| {
            let size = page.len() as u64;
            let journal = page.rows;
            // Verified journals have contiguous, one-based sequence numbers.
            let (mut scanned, backwards) = match cursor {
                TranscriptCursor::After(after) => (after.min(size), false),
                TranscriptCursor::Earlier(before) => (before.unwrap_or(size + 1).clamp(1, size + 1), true),
            };
            let window = page.window;
            let events: Vec<_> = window.iter().collect();
            // Index only possible binding targets. A response can name thousands
            // of context events; walking the journal for each ID was quadratic.
            let mut references = HashMap::new();
            let mut tools = crate::storage::TranscriptTools::new(window);
            let mut turns = page.earlier_turns.to_vec();
            for (index, event) in journal.iter().enumerate() {
                match event.kind.as_str() {
                    "request.snapshot" | "reminder.injected" | "progress.reminder" | crate::context::CLOCK_NOTICE_EVENT => {
                        references.insert(event.event_id, event);
                    }
                    // Only direct user messages consume a round number.
                    "user.message" if crate::projection::is_direct_turn(event) => {
                        turns.push(((page.offset + index) as u64 + 1, event.event_id));
                    }
                    "tool.intent" | "tool.started" | "tool.result" => tools.visit(event),
                    _ => {}
                }
            }
            let turn_indexes: HashMap<_,_> = turns.iter().enumerate()
                .map(|(index, (_, id))| (*id, index as u64 + 1)).collect();
            let lookup = |id| references.get(&id).copied();
            let bound = crate::projection::observation_bound_history(journal.iter(), &events, lookup);
            let with_turns = |mut page: Value, first: u64, last: u64| {
                const LIMIT: usize = 10;
                let marker = |(seq, id): &(u64, Uuid)| {
                    json!({"event_id":id,"seq":seq.to_string(),"turn_index":turn_indexes[id]})
                };
                let recent = if last == size && !turns.is_empty() {
                    let start = turns.len().saturating_sub(LIMIT);
                    page["recent_turns"] = Value::Array(turns[start..].iter().map(marker).collect());
                    start
                } else {
                    turns.len()
                };
                // Loaded rows already carry their own ordinals. Only send
                // adjacent positions that aren't included in the tail index.
                let left = turns.partition_point(|(seq, _)| *seq < first).min(recent);
                let right = turns.partition_point(|(seq, _)| *seq <= last).min(recent);
                let neighbors: Vec<_> = turns[left.saturating_sub(LIMIT - 1)..left].iter()
                    .chain(&turns[right..(right + LIMIT - 1).min(recent)])
                    .map(marker).collect();
                if !neighbors.is_empty() {
                    page["turn_neighbors"] = Value::Array(neighbors);
                }
                page
            };
            let render = |event: &JournalEvent| -> Result<Value, RpcError> {
                    let (mut original_message, original_user) = crate::projection::message_and_original_from_reader(
                        read, event,
                    )?;
                    if private_anthropic_thinking(event, &original_message)
                        && let Some(message) = original_message.as_object_mut()
                    {
                        message.remove("reasoning_content");
                    }
                    let snapshot = if event.kind == "model.response" {
                        event.payload["snapshot_event_id"].as_str()
                            .and_then(|id| Uuid::parse_str(id).ok()).and_then(lookup)
                            .filter(|s| s.kind == "request.snapshot" && s.payload["purpose"] == "main")
                    } else { None };
                    let labels = if let Some(snapshot) = snapshot {
                        tool_description::Version::from_marker(&snapshot.payload)?
                    } else { None };
                    let (mut message, truncated, thinking_truncated) = presentation_message_sections(
                        &original_message, operator && event.kind == "model.response", labels,
                    );
                    if let Some(version) = labels {
                        tool_description::restrict_display(&mut message, version);
                    }
                    let mut item = json!({"event_id":event.event_id,"seq":event.seq,"type":event.kind,"created_at":event.created_at,"message":message,"truncated":truncated,"message_asset":event.payload.get("message_asset")});
                    if operator && windows_paths && item["message"]["tool_calls"].is_array() {
                        item["windows_paths"] = json!(true);
                    }
                    if let Some(turn) = turn_indexes.get(&event.event_id) {
                        item["turn_index"] = json!(turn);
                    }
                    if event.kind == "user.message" {
                        for (source, target) in [("input_id", "input_id"), ("operation_id", "input_operation_id")] {
                            if let Some(id) = event.payload[source].as_str().and_then(|id| Uuid::parse_str(id).ok()) {
                                item[target] = json!(id);
                            }
                        }
                    }
                    let modern_user = event.kind == "user.message"
                        && event.payload["rendering_version"]
                            .as_u64()
                            .is_some_and(|version| version >= 1);
                    if !modern_user && matches!(event.kind.as_str(), "user.message" | "model.response" | "tool.result")
                        && original_message["content"].as_str().is_some_and(|text| text.len() > TRANSCRIPT_DISPLAY_BYTES)
                    {
                        item["body_truncated"] = json!(true);
                    }
                    if operator && event.kind == "model.response" && thinking_truncated {
                        item["thinking_truncated"] = json!(true);
                    }
                    if event.kind == "model.response" && event.payload["purpose"] == "main" {
                        for key in ["run_id", "step_id"] {
                            if let Some(id) = event.payload[key].as_str().and_then(|id| Uuid::parse_str(id).ok()).filter(|id| !id.is_nil()) {
                                item[key] = json!(id);
                            }
                        }
                        if let Some(ms) = snapshot.and_then(|s| usage::timestamp_ms(&s.created_at))
                            .and_then(|start| usage::elapsed_ms(start, &event.created_at)) {
                            item["request_duration_ms"] = json!(ms);
                        }
                    }
                    if event.kind == "tool.result" {
                        item["tool_effect"] = event.payload["effect"].clone();
                        if matches!(event.payload["status"].as_str(), Some("failed" | "error")) {
                            item["tool_failed"] = json!(true);
                        }
                        if truncated {
                            summarize_clipped_tool(&original_message, &mut item, operator);
                        }
                        if let Some(id) = event.payload["call_id"].as_str().and_then(|id| Uuid::parse_str(id).ok()) {
                            item["call_id"] = json!(id);
                            let execution_ms = event.payload["timing"]["execution_ms"].as_u64();
                            if let Some(ms) = execution_ms.or_else(|| {
                                usage::elapsed_ms(usage::timestamp_ms(tools.started_at(id)?)?, &event.created_at)
                            }) {
                                item["duration_ms"] = json!(ms);
                            }
                        }
                    }
                    if let Some(tool) = tools.origin(event.event_id) {
                        item["artifact_display"] = crate::storage::transcript_artifacts(tool, event, &original_message);
                    }
                    if modern_user {
                        let p = &event.payload;
                        let original = original_user.ok_or_else(|| problem("missing verified original user input"))?;
                        let display_source = transcript_user_display(
                            &original,
                            p.get("origin").and_then(Value::as_str),
                        );
                        let (display, display_truncated) = presentation_message(&display_source, false);
                        item["display_content"] = display["content"].clone();
                        item["display_truncated"] = json!(display_truncated);
                        item["injection"] = json!({"origin":p["origin"],"created_at":p["created_at"],"injected_at":p["injected_at"],"timezone":p["timezone"]});
                        if let Some(images) = p.get("images") { item["images"] = images.clone(); }
                        if let Some(documents) = p.get("documents") { item["documents"] = documents.clone(); }
                    }
                    Ok(item)
            };
            let mut messages = Vec::new();
            let mut bytes = 0usize;
            let mut append = |event: &JournalEvent| -> Result<bool, RpcError> {
                if is_effective_history(event, &bound) {
                    let mut item = render(event)?;
                    let mut encoded = encode(&item)?.len() + 1;
                    if encoded > TRANSCRIPT_PAGE_BYTES {
                        item = bounded_transcript_row(&item, TRANSCRIPT_PAGE_BYTES, operator)?;
                        encoded = encode(&item)?.len() + 1;
                    }
                    if bytes.saturating_add(encoded) > TRANSCRIPT_PAGE_BYTES { return Ok(false); }
                    bytes += encoded;
                    messages.push(item);
                }
                Ok(true)
            };
            if backwards {
                let last = scanned - 1;
                for event in events.iter().rev() {
                    if !append(event)? { break; }
                    scanned -= 1;
                }
                messages.reverse();
                let page = json!({"session_id":session,"messages":messages,"next_seq":size.to_string(),
                    "prev_seq":scanned.to_string(),"has_older":scanned>1});
                return Ok(with_turns(page, scanned, last));
            }
            let mut scanned_count = 0;
            for event in &events {
                if !append(event)? { break; }
                scanned += 1;
                scanned_count += 1;
            }
            let TranscriptCursor::After(after) = cursor else { unreachable!() };
            let (late, mut late_truncated) = crate::projection::observation_late_history(
                journal.iter(), &events[..scanned_count],
                lookup, after, scanned,
            );
            let mut late_messages = Vec::new();
            let mut late_bytes = 0usize;
            for event in late {
                let mut item = render(event)?;
                let budget = (256 * 1024).min(crate::wire::MAX_FRAME_BYTES - bytes - 4096);
                let mut encoded = encode(&item)?.len() + 1;
                if encoded > budget && budget >= 4096 {
                    item = bounded_transcript_row(&item, budget, operator)?;
                    encoded = encode(&item)?.len() + 1;
                }
                if late_bytes.saturating_add(encoded) > budget {
                    late_truncated = true;
                    break;
                }
                late_bytes += encoded;
                late_messages.push(item);
            }
            let page = json!({"session_id":session,"messages":messages,"next_seq":after.max(scanned).to_string(),"has_more":scanned<size,
                "late_messages":late_messages,"late_messages_truncated":late_truncated});
            Ok(with_turns(page, after.saturating_add(1), scanned))
            }),
        }).await
    }
}

// Keep the outcome visible even when the JSON preview ends inside stdout.
// Read only the small receipt fields, not the command output or file preview.
fn summarize_clipped_tool(message: &Value, item: &mut Value, operator: bool) {
    #[derive(serde::Deserialize)]
    struct Receipt<'a> {
        status: &'a str,
        effect: Option<&'a str>,
        #[serde(borrow)]
        result: Option<Summary<'a>>,
    }
    #[derive(serde::Deserialize)]
    struct Summary<'a> {
        sha256: Option<&'a str>,
        created: Option<bool>,
        business_success: Option<bool>,
        code: Option<&'a str>,
        reaped: Option<bool>,
        #[serde(borrow)]
        scripts: Option<Vec<Script<'a>>>,
        not_started: Option<Vec<serde::de::IgnoredAny>>,
        job: Option<serde::de::IgnoredAny>,
        job_id: Option<serde::de::IgnoredAny>,
    }
    #[derive(serde::Deserialize)]
    struct Script<'a> {
        code: Option<&'a str>,
        timed_out: Option<bool>,
        cancelled: Option<bool>,
        reaped: Option<bool>,
        exit_code: Option<i32>,
    }
    let Some(receipt) = message["content"]
        .as_str()
        .and_then(|text| serde_json::from_str::<Receipt<'_>>(text).ok())
    else {
        return;
    };
    if matches!(receipt.status, "failed" | "error")
        || receipt
            .result
            .as_ref()
            .is_some_and(|r| r.business_success == Some(false))
    {
        item["tool_failed"] = json!(true);
    }
    if let Some(result) = &receipt.result
        && (result.job.is_some() || result.job_id.is_some())
        && let Some(job) = job_tools::clipped_receipt(message)
    {
        item["job_receipt"] = job;
    }
    // Preserve only outcome evidence. In particular, a successful earlier
    // script cannot prove that a later interrupted process was reaped.
    if let Some(result) = &receipt.result
        && let Some(scripts) = &result.scripts
    {
        let interruption = |code| match code {
            Some("timeout") => Some("timeout"),
            Some("cancelled") => Some("cancelled"),
            _ => None,
        };
        let last = scripts.last().map(|s| {
            json!({
                "code":interruption(s.code), "timed_out":s.timed_out, "cancelled":s.cancelled,
                "reaped":s.reaped, "exit_code":s.exit_code,
            })
        });
        item["command_receipt"] = json!({
            "code":interruption(result.code), "business_success":result.business_success,
            "reaped":result.reaped, "scripts":last.as_slice(),
            "has_not_started":result.not_started.as_ref().is_some_and(|rows|!rows.is_empty()),
        });
    }
    if operator
        && receipt.status == "completed"
        && receipt.effect == Some("confirmed")
        && let Some(result) = receipt.result
        && let Some(hash) = result.sha256.filter(|hash| hash.len() == 64)
    {
        item["file_receipt"] = json!({"status":"completed","effect":"confirmed",
            "result":{"sha256":hash,"created":result.created}});
    }
}

const TRANSCRIPT_PAGE_BYTES: usize = {
    let wire_budget = crate::wire::MAX_FRAME_BYTES - 4096;
    if wire_budget < 512 * 1024 {
        wire_budget
    } else {
        512 * 1024
    }
};

/// The row is still delivered at its exact cursor. Drop bulky presentation
/// fields, retain stable identifiers, and never imply omitted text is complete.
fn bounded_transcript_row(item: &Value, budget: usize, operator: bool) -> Result<Value, RpcError> {
    let mut row = json!({"event_id":item["event_id"], "seq":item["seq"], "type":item["type"],
        "created_at":item["created_at"], "truncated":true, "row_truncated":true,
        "message": {"role":item["message"]["role"].as_str().filter(|role| role.len() <= 32), "content":null}});
    for key in [
        "run_id",
        "step_id",
        "call_id",
        "input_id",
        "input_operation_id",
        "request_duration_ms",
        "duration_ms",
        "turn_index",
        "windows_paths",
        "tool_effect",
        "tool_failed",
        "file_receipt",
        "command_receipt",
        "job_receipt",
    ] {
        if let Some(value) = item.get(key) {
            row[key] = value.clone();
        }
    }
    if let Some(injection) = item.get("injection") {
        row["injection"] = injection.clone();
    }
    let source = &item["message"];
    if let Some(id) = source["tool_call_id"].as_str() {
        if id.len() <= 4096 {
            row["message"]["tool_call_id"] = json!(id);
        } else {
            row["tool_call_id_truncated"] = json!(true);
        }
    }
    if item.get("display_content").is_some() {
        row["display_content"] = json!("");
        row["display_truncated"] = json!(
            item["display_truncated"] == true
                || item["display_content"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
        );
    } else if matches!(
        item["type"].as_str(),
        Some("user.message" | "model.response" | "tool.result")
    ) && (item["body_truncated"] == true
        || source["content"]
            .as_str()
            .is_some_and(|text| !text.is_empty()))
    {
        row["body_truncated"] = json!(true);
    }
    if operator
        && (item["thinking_truncated"] == true
            || source["reasoning_content"]
                .as_str()
                .is_some_and(|text| !text.is_empty()))
    {
        row["thinking_truncated"] = json!(true);
    }
    if let Some(calls) = source["tool_calls"].as_array() {
        row["message"]["tool_calls"] = json!([]);
        for call in calls {
            let mut compact = json!({"id":call["id"], "type":"function", "function": {
                "name": call["function"]["name"], "arguments":""},
                "arguments_truncated":call["arguments_truncated"] == true ||
                    call["function"]["arguments"].as_str().is_some_and(|args| !args.is_empty())});
            if operator && let Some(path) = call.get("display_path") {
                compact["display_path"] = path.clone();
            }
            let entries = row["message"]["tool_calls"].as_array_mut().unwrap();
            entries.push(compact);
            if encode(&row)?.len() + 128 >= budget {
                row["message"]["tool_calls"].as_array_mut().unwrap().pop();
                row["tool_calls_truncated"] = json!(true);
                break;
            }
        }
    }
    if encode(&row)?.len() + 1 > budget {
        row["message"]
            .as_object_mut()
            .unwrap()
            .remove("tool_call_id");
        row["tool_call_id_truncated"] = json!(true);
    }
    if encode(&row)?.len() + 1 > budget {
        return Err(problem(
            "cannot fit transcript identity in observation window",
        ));
    }
    Ok(row)
}

pub(crate) const TRANSCRIPT_DISPLAY_BYTES: usize = 96_000;
const TRANSCRIPT_DISPLAY_REPORT_BYTES: usize = 32 * 1024;
const TRANSCRIPT_DISPLAY_REPORT_MARKER: &str = "\n\n[Harness: report preview truncated for the transcript; open the team member run details to read the full report]";
pub(crate) const TRANSCRIPT_PREVIEW_BYTES: usize = 64 * 1024;
pub(crate) const TRANSCRIPT_TOOL_ARGS_BYTES: usize = 32 * 1024;
// JSON can expand a single byte to six (e.g. NUL). Leave space for
// result metadata and the outer RPC envelope even in that worst case.
const _: () = assert!(6 * TRANSCRIPT_PREVIEW_BYTES + 4096 <= crate::wire::MAX_FRAME_BYTES);

#[derive(Clone, Copy)]
pub(crate) enum TranscriptPreviewCursor {
    Default,
    Before(usize),
    From(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TranscriptPreviewSection {
    Body,
    Thinking,
    ToolArguments(usize),
}

fn preview_not_found() -> RpcError {
    RpcError::new(
        crate::wire::NOT_FOUND,
        "transcript preview section not found",
    )
}

struct DecodedTranscriptPreview {
    event: Arc<JournalEvent>,
    section: TranscriptPreviewSection,
    text: String,
    assets: Vec<AssetRef>,
}

fn private_anthropic_thinking(event: &JournalEvent, message: &Value) -> bool {
    event.kind == "model.response"
        && (event.payload["metadata"]["profile"] == "anthropic_messages"
            || crate::providers::anthropic::continuation::has_carrier(message))
}

fn decode_transcript_preview(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    event: &JournalEvent,
    section: TranscriptPreviewSection,
    labels: Option<tool_description::Version>,
) -> Result<String, RpcError> {
    let (mut message, original) = crate::projection::message_and_original_from_reader(read, event)?;
    let text = match (section, event.kind.as_str()) {
        (TranscriptPreviewSection::Body, "user.message") if original.is_some() => {
            return Ok(original.unwrap());
        }
        (TranscriptPreviewSection::Body, "user.message" | "model.response" | "tool.result") => {
            message
                .as_object_mut()
                .and_then(|message| message.remove("content"))
        }
        (TranscriptPreviewSection::Thinking, "model.response") => {
            if private_anthropic_thinking(event, &message) {
                let parts = crate::providers::anthropic::preview_thinking_parts(&message);
                if parts.clone().next().is_none() {
                    return Err(preview_not_found());
                }
                let mut text = String::with_capacity(parts.clone().map(str::len).sum());
                for part in parts {
                    text.push_str(part);
                }
                return Ok(text);
            }
            message
                .as_object_mut()
                .and_then(|message| message.remove("reasoning_content"))
        }
        (TranscriptPreviewSection::ToolArguments(index), "model.response") => {
            let raw = message["tool_calls"]
                .get(index)
                .and_then(|call| call.pointer("/function/arguments"))
                .and_then(Value::as_str)
                .ok_or_else(preview_not_found)?;
            let name = message["tool_calls"][index]["function"]["name"]
                .as_str()
                .unwrap_or_default();
            return Ok(tool_description::split_call(
                name,
                raw,
                labels != Some(tool_description::Version::OptionalV2),
            )
            .0
            .into_owned());
        }
        _ => return Err(preview_not_found()),
    };
    match text {
        Some(Value::String(text)) => Ok(text),
        _ => Err(preview_not_found()),
    }
}

fn transcript_preview_window<'a>(
    parts: impl Iterator<Item = &'a str> + Clone,
    cursor: TranscriptPreviewCursor,
    tail: bool,
) -> Result<Value, RpcError> {
    let total_bytes: usize = parts.clone().map(str::len).sum();
    let (anchor, backwards) = match cursor {
        TranscriptPreviewCursor::Default if tail => (total_bytes, true),
        TranscriptPreviewCursor::Default => (0, false),
        TranscriptPreviewCursor::Before(byte) => (byte, true),
        TranscriptPreviewCursor::From(byte) => (byte, false),
    };
    if anchor > total_bytes {
        return Err(RpcError::invalid_params(
            "preview cursor is outside the text",
        ));
    }
    let (start, end) = if backwards {
        (anchor.saturating_sub(TRANSCRIPT_PREVIEW_BYTES), anchor)
    } else {
        (
            anchor,
            anchor
                .saturating_add(TRANSCRIPT_PREVIEW_BYTES)
                .min(total_bytes),
        )
    };
    let mut start_byte = start;
    let mut end_byte = end;
    let mut content = String::with_capacity(end - start);
    let mut offset = 0;
    for part in parts {
        let next = offset + part.len();
        if (offset..next).contains(&anchor) && !part.is_char_boundary(anchor - offset) {
            return Err(RpcError::invalid_params(
                "preview cursor is not a UTF-8 character boundary",
            ));
        }
        if offset < end && next > start {
            let mut lo = start.saturating_sub(offset);
            let mut hi = (end - offset).min(part.len());
            while !part.is_char_boundary(lo) {
                lo += 1;
                start_byte += 1;
            }
            while !part.is_char_boundary(hi) {
                hi -= 1;
                end_byte -= 1;
            }
            content.push_str(&part[lo..hi]);
        }
        if next > end {
            break;
        }
        offset = next;
    }
    Ok(
        json!({"content": content, "start_byte": start_byte, "end_byte": end_byte, "total_bytes": total_bytes}),
    )
}

#[test]
fn transcript_preview_budgets_utf8_and_wire_escapes() {
    use TranscriptPreviewCursor::{Before, Default, From};
    let text = format!("{}🦀tail", "界".repeat(200_000));
    let parts = ["begin", "\n\n", &text];
    let full = parts.concat();
    let preview =
        |cursor, tail| transcript_preview_window(parts.into_iter(), cursor, tail).unwrap();
    for tail in [false, true] {
        let mut result = preview(Default, tail);
        let mut assembled = String::new();
        for _ in 0..=(full.len() / (TRANSCRIPT_PREVIEW_BYTES - 3)) + 1 {
            let content = result["content"].as_str().unwrap();
            let start = result["start_byte"].as_u64().unwrap() as usize;
            let end = result["end_byte"].as_u64().unwrap() as usize;
            assert_eq!(result["total_bytes"], full.len());
            assert_eq!(content, &full[start..end]);
            assert!(content.len() <= TRANSCRIPT_PREVIEW_BYTES);
            assert!(!content.is_empty());
            if tail {
                assembled.insert_str(0, content);
                if start == 0 {
                    break;
                }
                result = preview(Before(start), tail);
            } else {
                assembled.push_str(content);
                if end == full.len() {
                    break;
                }
                result = preview(From(end), tail);
            }
        }
        assert_eq!(assembled, full);
    }
    assert_eq!(
        preview(From(6), true)["content"]
            .as_str()
            .unwrap()
            .chars()
            .next(),
        Some('\n')
    );
    assert_eq!(preview(Before(6), false)["content"], "begin\n");
    let escaped = transcript_preview_window(
        std::iter::once("\0".repeat(TRANSCRIPT_PREVIEW_BYTES + 1).as_str()),
        Default,
        false,
    )
    .unwrap();
    assert_eq!(escaped["end_byte"], TRANSCRIPT_PREVIEW_BYTES);
    assert!(serde_json::to_vec(&escaped).unwrap().len() <= crate::wire::MAX_FRAME_BYTES - 4096);
}

use crate::storage::TranscriptCursor;

fn synthetic(code: &str, effect: &str) -> ToolOutcome {
    let mut result = json!({"code":code,"not_executed":effect=="none"});
    if code == "approval_denied" {
        result["message"] = json!(approval::APPROVAL_DENIED_MESSAGE);
    }
    ToolOutcome {
        status: if effect == "unknown" {
            "unknown"
        } else {
            "interrupted"
        }
        .into(),
        result,
        effect: effect.into(),
        artifacts: Vec::new(),
    }
}
const MAX_TOOL_CALLS_PER_MESSAGE: usize = 128;

fn call_slots(message: &Value) -> Result<Vec<CallSlot>, RpcError> {
    let mut slots = Vec::new();
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        if calls.len() > MAX_TOOL_CALLS_PER_MESSAGE {
            return Err(
                problem("too many tool calls in one assistant message").with_data(json!({
                    "reason": "tool_call_batch_limit",
                    "kind": "protocol",
                    "code": "tool_call_batch_limit",
                    "limit": MAX_TOOL_CALLS_PER_MESSAGE,
                })),
            );
        }
        for (index, call) in calls.iter().enumerate() {
            slots.push(CallSlot {
                index,
                provider_tool_id: call["id"]
                    .as_str()
                    .ok_or_else(|| problem("invalid complete tool id"))?
                    .into(),
                call_id: Uuid::new_v4(),
                primary_result_event_id: Uuid::new_v4(),
                name: core_tool_name(
                    call["function"]["name"]
                        .as_str()
                        .ok_or_else(|| problem("invalid complete tool name"))?,
                )
                .into(),
                provider_tool_name: call["function"]["name"].as_str().unwrap().into(),
                raw_arguments: call["function"]["arguments"]
                    .as_str()
                    .ok_or_else(|| problem("invalid complete arguments"))?
                    .into(),
            });
        }
    }
    Ok(slots)
}

#[cfg(all(test, target_os = "linux"))]
const SYSTEM: &str = prompts::DEFAULT_SYSTEM_PROMPT;
#[derive(Default)]
struct ApprovalStreak {
    formats: u32,
    manual: bool,
}

impl ApprovalStreak {
    fn observe(&mut self, event: &JournalEvent) {
        let p = &event.payload;
        // Only newly recorded resets may break a pre-escalation streak. Older
        // audits retain their historical interpretation and never undo a
        // previously established requirement for human approval.
        if !self.manual
            && ((event.kind == "tool.result" && p["format_streak_reset"] == true)
                || (event.kind == "audit.note"
                    && p["action"] == "approval_evaluation"
                    && p["format_streak_reset"] == true
                    && p["phase"] == "automatic_decided"
                    && p["format_failure"] == false
                    && matches!(p["decision"].as_str(), Some("allow" | "deny"))
                    && p["category"] != "format_error"))
        {
            self.formats = 0;
        }
        if (event.kind == "tool.result" && p["format_error"] == true)
            || (event.kind == "audit.note"
                && p["action"] == "approval_evaluation"
                && p["format_failure"] == true)
        {
            self.formats = self.formats.saturating_add(1);
            self.manual |= self.formats >= approval::FORMAT_FAILURE_ESCALATION_THRESHOLD;
        }
        if event.kind == "audit.note" && p["action"] == "manual_escalation_cleared" {
            self.formats = 0;
            self.manual = false;
        }
    }
}

/// Read-only observations; never reconstruct grants, owners or permits.
struct ApprovalProjection {
    state: Value,
    streak: ApprovalStreak,
}

impl ApprovalProjection {
    fn new() -> Self {
        Self {
            state: json!({"phase":"idle","last_decision":null,"reason":null,"category":null,
                "fallback_reason":null,"risk_reasons":[],"recovery_reason":null}),
            streak: ApprovalStreak::default(),
        }
    }

    fn observe(&mut self, event: &JournalEvent) {
        let Self { state, streak } = self;
        let p = &event.payload;
        streak.observe(event);
        if event.kind == "audit.note" && p["action"] == "approval_started" {
            state["phase"] = json!("automatic");
            state["source"] = json!("ai");
            state["fallback_reason"] = Value::Null;
            state["risk_reasons"] = p["risk_reasons"].clone();
        }
        if event.kind == "audit.note" && p["action"] == "approval_evaluation" {
            for key in [
                "phase",
                "source",
                "category",
                "fallback_reason",
                "risk_reasons",
            ] {
                state[key] = p[key].clone();
            }
            state["last_decision"] = p["decision"].clone();
        }
        if event.kind == "run.interrupted"
            && matches!(state["phase"].as_str(), Some("automatic" | "human"))
        {
            state["phase"] = json!("interrupted");
            state["fallback_reason"] = json!("owner_generation_ended");
            state["recovery_reason"] = json!("process_restart_no_permission_restored");
        }
        if event.kind == "approval.requested" && p["member_id"].is_null() {
            state["phase"] = json!("human");
            state["source"] = json!("human");
        }
        if event.kind == "approval.decided" && p["member_id"].is_null() {
            if p["approved"] == false
                && matches!(
                    p["reason"].as_str(),
                    Some("owner_generation_ended" | "expired_or_cancelled")
                )
            {
                state["phase"] = json!("interrupted");
                state["source"] = json!("system");
                state["fallback_reason"] = p["reason"].clone();
            } else {
                state["phase"] = json!("human_decided");
                state["source"] = json!("human");
            }
            state["last_decision"] = json!(if p["approved"] == true {
                "allow"
            } else {
                "deny"
            });
        }
        if event.kind == "audit.note" && p["action"] == "manual_escalation_cleared" {
            state["recovery_reason"] = json!("explicit_human_approval");
        }
    }

    fn finish(mut self) -> Value {
        self.state["format_failures"] = json!(self.streak.formats);
        self.state["force_manual"] = json!(self.streak.manual);
        self.state
    }
}

fn approval_projection(history: &[JournalEvent]) -> Value {
    let mut projection = ApprovalProjection::new();
    for event in history {
        projection.observe(event);
    }
    projection.finish()
}

fn durable_slots(store: &Storage, response: &JournalEvent) -> Result<Vec<CallSlot>, RpcError> {
    let slots: Vec<CallSlot> = if let Some(reference) = response.payload.get("call_slots_asset") {
        let reference: AssetRef = parse(reference.clone())?;
        serde_json::from_slice(&store.read_asset(&reference)?)
            .map_err(|_| problem("invalid call manifest asset"))?
    } else {
        parse(
            response
                .payload
                .get("call_slots")
                .cloned()
                .unwrap_or(json!([])),
        )?
    };
    let message = message_from(store, response)?;
    let calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if slots.len() != calls.len() {
        return Err(problem("complete response and call manifest disagree"));
    }
    for (index, (slot, call)) in slots.iter().zip(calls.iter()).enumerate() {
        if slot.index != index
            || slot.provider_tool_id != call["id"].as_str().unwrap_or("")
            || slot.provider_tool_name != call["function"]["name"].as_str().unwrap_or("")
            || slot.name != core_tool_name(&slot.provider_tool_name)
            || slot.raw_arguments != call["function"]["arguments"].as_str().unwrap_or("")
        {
            return Err(problem("complete response and call manifest disagree"));
        }
    }
    Ok(slots)
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod batch_limit_tests {
    use super::*;

    fn call(index: usize) -> Value {
        json!({
            "id": format!("call_{index}"),
            "type": "function",
            "function": {"name": "file.read", "arguments": "{}"},
        })
    }

    #[test]
    fn assistant_message_tool_batch_is_bounded() {
        let at_limit = json!({
            "tool_calls": (0..MAX_TOOL_CALLS_PER_MESSAGE).map(call).collect::<Vec<_>>(),
        });
        assert_eq!(
            call_slots(&at_limit).unwrap().len(),
            MAX_TOOL_CALLS_PER_MESSAGE
        );

        let over_limit = json!({
            "tool_calls": (0..=MAX_TOOL_CALLS_PER_MESSAGE).map(call).collect::<Vec<_>>(),
        });
        let error = call_slots(&over_limit)
            .err()
            .expect("over-limit batch must be rejected");
        assert_eq!(
            error.message,
            "too many tool calls in one assistant message"
        );
        let data = error.data.unwrap();
        assert_eq!(data["reason"], "tool_call_batch_limit");
        assert_eq!(data["kind"], "protocol");
        assert_eq!(data["code"], "tool_call_batch_limit");
        assert_eq!(data["limit"], MAX_TOOL_CALLS_PER_MESSAGE);
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/unit/runtime/mod.rs"]
mod tests;

#[cfg(all(test, any(target_os = "linux", windows)))]
#[path = "../tests/unit/runtime/transcript_pages.rs"]
mod transcript_pages;

#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/unit/runtime/settings.rs"]
mod settings_tests;

// OpenAI-compatible wire names exclude dots. This fixed, injective projection
// belongs to runtime; tools retain their canonical internal names. Historical
// messages and actual wire schemas are persisted unchanged for replay.
pub(crate) fn wire_tool_name(name: &str) -> &str {
    match name {
        "file.read" => "file_read",
        "file.write" => "file_write",
        "file.list" => "file_list",
        "file.glob" => "file_glob",
        "file.search" => "file_search",
        "file.edit" => "file_edit",
        "command.execute" => "command_execute",
        "job.start" => "job_start",
        "job.read" => "job_read",
        "task.plan.get" => "task_plan_get",
        "task.plan.set" => "task_plan_set",
        auto_continue_tools::TOOL_NAME => auto_continue_tools::WIRE_NAME,
        "context.search" => "context_search",
        "context.event.get" => "context_event_get",
        "team.spawn" => "team_spawn",
        "team.archive" => "team_archive",
        "team.stop" => "team_stop",
        "team.message" => "team_message",
        "team.wait" => "team_wait",
        "skill.read" => "skill_read",
        "web.search" => "web_search",
        "web.extract" => "web_extract",
        "web.read" => "web_read",
        "user.question" => "user_question",
        other => other,
    }
}
pub(crate) fn core_tool_name(name: &str) -> &str {
    match name {
        "file_read" => "file.read",
        "file_write" => "file.write",
        "file_list" => "file.list",
        "file_glob" => "file.glob",
        "file_search" => "file.search",
        "file_edit" => "file.edit",
        "command_execute" => "command.execute",
        "job_start" => "job.start",
        "job_read" => "job.read",
        "task_plan_get" => "task.plan.get",
        "task_plan_set" => "task.plan.set",
        auto_continue_tools::WIRE_NAME => auto_continue_tools::TOOL_NAME,
        "context_search" => "context.search",
        "context_event_get" => "context.event.get",
        "team_spawn" => "team.spawn",
        "team_archive" => "team.archive",
        "team_stop" => "team.stop",
        "team_message" => "team.message",
        "team_wait" => "team.wait",
        "skill_read" => "skill.read",
        "web_search" => "web.search",
        "web_extract" => "web.extract",
        "web_read" => "web.read",
        "user_question" => "user.question",
        other => other,
    }
}
fn wire_definitions(definitions: Vec<Value>) -> Vec<Value> {
    wire_definitions_with_version(definitions, tool_description::Version::RequiredV1)
}

pub(crate) fn wire_definitions_with_version(
    definitions: Vec<Value>,
    version: tool_description::Version,
) -> Vec<Value> {
    let mut definitions = legacy_wire_definitions(definitions);
    for definition in &mut definitions {
        if definition["function"]["name"] != crate::tools::SYSTEM_TIME_TOOL {
            tool_description::apply_schema(definition, version);
        }
    }
    definitions
}

fn legacy_wire_definitions(mut definitions: Vec<Value>) -> Vec<Value> {
    for definition in &mut definitions {
        if let Some(name) = definition["function"]["name"].as_str() {
            let name = wire_tool_name(name).to_owned();
            definition["function"]["name"] = json!(name);
        }
        // help's name enum is part of the public schema, not arbitrary user data.
        if definition["function"]["name"] == "help"
            && let Some(names) = definition
                .pointer_mut("/function/parameters/properties/names/items/enum")
                .and_then(Value::as_array_mut)
        {
            for name in names {
                if let Some(text) = name.as_str() {
                    *name = json!(wire_tool_name(text));
                }
            }
        }
    }
    definitions
}

/// Derive help from the final visible registry. Dynamic Responses leaves
/// transient messaging tools out of the pinned enum, but not the live index.
fn sync_visible_help(registry: &mut [Value], dynamic: bool) {
    let names = registry
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .filter(|name| !dynamic || !team_messaging::LEADER_NAMES.contains(name))
        .map(Value::from)
        .collect::<Vec<_>>();
    if let Some(help) = registry
        .iter_mut()
        .find(|t| t["function"]["name"] == "help")
    {
        let field = &mut help["function"]["parameters"]["properties"]["names"];
        field["maxItems"] = json!(names.len());
        field["items"]["enum"] = Value::Array(names);
    }
}

/// Preserve explicit ordering for read-only and legacy help.
fn restrict_help_names(registry: &mut [Value], names: &[&str]) {
    for definition in registry {
        if definition["function"]["name"] != "help" {
            continue;
        }
        if let Some(list) = definition
            .pointer_mut("/function/parameters/properties/names/items/enum")
            .and_then(Value::as_array_mut)
        {
            *list = names.iter().map(|name| json!(name)).collect();
            if let Some(max_items) =
                definition.pointer_mut("/function/parameters/properties/names/maxItems")
            {
                *max_items = json!(names.len());
            }
        }
    }
}

fn extend_help_names(registry: &mut [Value], names: &[&str]) {
    for definition in registry {
        if definition["function"]["name"] != "help" {
            continue;
        }
        if let Some(list) = definition
            .pointer_mut("/function/parameters/properties/names/items/enum")
            .and_then(Value::as_array_mut)
        {
            for name in names {
                if !list.iter().any(|existing| existing == name) {
                    list.push(json!(name));
                }
            }
            let count = list.len();
            if let Some(max_items) =
                definition.pointer_mut("/function/parameters/properties/names/maxItems")
            {
                *max_items = json!(count);
            }
        }
    }
}

fn decode_wire_arguments(name: &str, mut arguments: Value) -> Result<Value, ToolError> {
    if name == "help"
        && let Some(names) = arguments.get_mut("names").and_then(Value::as_array_mut)
    {
        for name in names {
            if let Some(text) = name.as_str() {
                if !matches!(
                    text,
                    "file_read"
                        | "file_write"
                        | "file_list"
                        | "file_glob"
                        | "file_search"
                        | "file_edit"
                        | crate::tools::GIT_DIFF_TOOL
                        | "command_execute"
                        | "job_start"
                        | "job_read"
                        | crate::tools::SYSTEM_TIME_TOOL
                        | "task_plan_get"
                        | "task_plan_set"
                        | "team_spawn"
                        | "team_archive"
                        | "team_stop"
                        | "team_message"
                        | "team_wait"
                        | "user_question"
                        | "help"
                ) {
                    return Err(ToolError::new("unknown_tool", true));
                }
                *name = json!(core_tool_name(text));
            }
        }
    }
    Ok(arguments)
}

#[cfg(test)]
impl RuntimeService {
    pub(crate) async fn replay(&self, session: Uuid) -> Result<Value, RpcError> {
        let lease = self.workspace_gate.observe()?;
        self.db(move |store| {
            let _lease = lease;
            let history = store
                .verified_journal(session)
                .map_err(|_| problem("journal read failed"))?;
            crate::projection::replay_events(session, &history, &|reference| {
                store.read_asset(reference)
            })
        })
        .await
    }
}

#[cfg(test)]
mod display_framing_tests {
    use super::*;

    #[test]
    fn transcript_user_display_only_rewrites_member_completion_and_bounds_escaped_size() {
        // Ordinary JSON team_message with an `untrusted_report` key must NOT be rewritten.
        let regular = json!({
            "kind": "custom_payload",
            "untrusted_report": "x".repeat(TRANSCRIPT_DISPLAY_BYTES + 4096),
        })
        .to_string();
        let regular_out = transcript_user_display(&regular, Some("team_message"));
        assert_eq!(regular_out["content"].as_str(), Some(regular.as_str()));

        // Heavily escaped member_message_completion report stays strictly <= TRANSCRIPT_DISPLAY_BYTES.
        let escaped_report = "\x1b".repeat(TRANSCRIPT_DISPLAY_BYTES);
        let notice = json!({
            "kind": "member_message_completion",
            "run_id": Uuid::new_v4(),
            "member_id": Uuid::new_v4(),
            "status": "completed",
            "untrusted_report": escaped_report,
        })
        .to_string();
        let bounded = transcript_user_display(&notice, Some("team_message"));
        let content = bounded["content"].as_str().unwrap();
        assert!(
            content.len() <= TRANSCRIPT_DISPLAY_BYTES,
            "encoded display length {} exceeded {}",
            content.len(),
            TRANSCRIPT_DISPLAY_BYTES
        );
        let parsed: Value = serde_json::from_str(content).unwrap();
        assert_eq!(parsed["untrusted_report_preview"], json!(true));
        assert_eq!(parsed["untrusted_report_truncated"], json!(true));
    }
}
