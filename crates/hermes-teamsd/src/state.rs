use crate::auth::AuthMode;
use hermes_teams_core::{EngineDirective, TeamEngine, TeamStore, TeamsConfig};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{broadcast, watch};

/// Live event broadcast to connected `WebUI` SSE clients whenever team state mutates.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveEvent {
    pub workspace: String,
    pub team_id: Option<String>,
    pub kind: String,
    pub ts: u64,
}

/// One live background activity entry (tool invocation, lifecycle transition, error, or mailbox).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityEvent {
    pub id: u64,
    pub ts: u64,
    pub team_id: String,
    pub member: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    /// `"tool_start" | "tool_end" | "spawned" | "completed" | "failed" | "cancelled" | "blocked" | "message" | "lifecycle"`
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Live runtime telemetry snapshot for one background team member.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberRuntimeState {
    pub team_id: String,
    pub member: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    /// `"running" | "idle" | "succeeded" | "failed" | "cancelled" | "interrupted"`
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_tool_detail: Option<String>,
    pub tool_count: u64,
    pub started_at: u64,
    pub updated_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Default)]
struct ActivityStore {
    seq: u64,
    /// `team_id -> ring buffer of ActivityEvent (newest at back)`
    events: HashMap<String, VecDeque<ActivityEvent>>,
    /// `(team_id, member_name) -> live runtime state`
    runtime: HashMap<(String, String), MemberRuntimeState>,
}

/// Queued directive waiting to be consumed by the Hermes Python plugin bridge
/// (used when mutations originate from the `WebUI`: Approve & Run, Feedback, Discard, Halt).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedDirective {
    pub id: u64,
    pub workspace: String,
    pub directive: EngineDirective,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_host: Option<String>,
    /// Leases are in-memory only, so a restart erases them. This durable marker keeps the
    /// proof that the effect *was* delivered at least once; without it an ACK that crosses a
    /// restart finds no lease, answers `acked:0` and strands the item forever (t43/ACK-RESTART).
    #[serde(default)]
    pub delivered: bool,
    #[serde(skip)]
    pub leased_until_ms: Option<u64>,
}

/// Multi-process isolation filter: determines whether a directive/team owned by `target_host`
/// should be delivered to or recovered by a consumer running as `consumer_host`.
#[must_use]
pub fn host_matches(target_host: Option<&str>, consumer_host: Option<&str>) -> bool {
    let consumer = consumer_host.map(str::trim).filter(|s| !s.is_empty());
    let Some(c) = consumer else {
        return true;
    };
    let target = target_host.map(str::trim).filter(|s| !s.is_empty());
    match target {
        Some(t) => c == t,
        None => c == "webui",
    }
}

fn directive_team_id(dir: &EngineDirective) -> &str {
    match dir {
        EngineDirective::SpawnMember { team_id, .. }
        | EngineDirective::WakeMember { team_id, .. }
        | EngineDirective::CancelMember { team_id, .. }
        | EngineDirective::WakeCaptain { team_id, .. } => team_id.as_str(),
    }
}

/// Task an effect can still act on, if it carries one (t43/HANDOFF-ORDER-RACE).
fn directive_task_id(dir: &EngineDirective) -> Option<&str> {
    match dir {
        EngineDirective::SpawnMember { task_id, .. }
        | EngineDirective::WakeMember { task_id, .. } => task_id.as_deref(),
        EngineDirective::CancelMember { .. } | EngineDirective::WakeCaptain { .. } => None,
    }
}

/// Durable directive queue state (persisted so `directive_id` and pending effects survive restart).
#[derive(Debug, Default)]
struct DirectiveQueue {
    seq: u64,
    items: VecDeque<QueuedDirective>,
    /// Recently applied `directive_id`s (durable dedup window).
    acked: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedQueue {
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    directives: Vec<QueuedDirective>,
    #[serde(default)]
    acked: Vec<String>,
}

const MAX_ACKED_IDS: usize = 512;

#[derive(Debug)]
struct InnerState {
    started_at: Instant,
    /// Unique per process boot (t28/RECOVERY): the bridge compares it to detect a daemon
    /// restart and re-send its live-child inventory even when its own process never restarted.
    instance_id: String,
    auth_mode: AuthMode,
    default_workspace: PathBuf,
    config: TeamsConfig,
    /// Per-workspace mutex serializing disk mutations cleanly without global contention.
    workspace_locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    /// Interprocess single-writer ownership per canonical state-store root, held for the
    /// whole process lifetime (t21/B2). Keyed by canonical root so two path aliases of the
    /// same store cannot take two different locks.
    store_locks: Mutex<HashMap<PathBuf, Arc<hermes_teams_core::StoreLock>>>,
    /// Pending directives triggered by `WebUI` clicks, leased/drained by the Hermes plugin bridge.
    directive_queue: Mutex<DirectiveQueue>,
    /// Watch notifier bumped whenever directives are enqueued, waking SSE consumers immediately.
    directive_tx: watch::Sender<u64>,
    /// Broadcast channel for real-time `WebUI` SSE subscribers.
    events_tx: broadcast::Sender<LiveEvent>,
    /// Track known workspaces so `/api/v1/state` without explicit workspace still finds active teams.
    known_workspaces: Mutex<Vec<PathBuf>>,
    /// In-memory ring buffer of live background agent activity + per-member runtime status.
    activity: Mutex<ActivityStore>,
    /// Explicit durable queue file. `None` means "no durable queue" (unit tests) and disables
    /// every persistence effect instead of silently succeeding (t40/LEASE-PERSIST-FAILURE).
    queue_path: Option<PathBuf>,
    /// Hermes home that owns this daemon (profile-scoped role templates live under it).
    hermes_home: PathBuf,

    /// When enabled, new teams default to `approval: "automatic"` and `toolPolicy: "full"`.
    full_access: AtomicBool,
    /// Why the durable queue could not be loaded, if it could not (`t44/RECOVER-FALSE-SUCCESS`).
    /// A daemon that cannot read its queue must not pretend it is empty: `/poll`, `/ack`,
    /// `/recover` and every mutation that enqueues fail until the file is readable again.
    queue_load_error: Option<String>,
}

/// Whether this daemon knows the live subagent handles of the bridge (t24/B2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryInventory {
    /// Startup: the bridge has not reported its handles yet. Only executions without a
    /// persisted subagent id are safely recoverable — a persisted SID may still be alive, so
    /// reassigning it would revoke a running child before the inventory is reliable.
    Unknown,
    /// A bridge reported real `active_subagent_ids`: stranded recovery is authoritative.
    Known,
}

/// Thread-safe shared daemon state.
#[derive(Debug, Clone)]
pub struct AppState(Arc<InnerState>);

impl AppState {
    pub fn new(auth_mode: AuthMode, default_workspace: PathBuf, config: TeamsConfig) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        let (directive_tx, _) = watch::channel(0u64);
        let hermes_home = Self::resolve_hermes_home();
        let mut known = vec![default_workspace.clone()];
        for ws in Self::load_seed_workspaces() {
            if ws.is_dir() && !known.iter().any(|p| p == &ws) {
                known.push(ws);
            }
        }
        let (loaded_queue, queue_load_error) = match Self::load_persisted_queue() {
            Ok(queue) => (queue, None),
            Err(err) => {
                tracing::error!(%err, "directive queue unreadable; failing queued effects until fixed");
                (DirectiveQueue::default(), Some(err.to_string()))
            }
        };
        Self(Arc::new(InnerState {
            started_at: Instant::now(),
            instance_id: hermes_teams_core::types::gen_uuid_v4(),
            auth_mode,
            default_workspace,
            config,
            workspace_locks: Mutex::new(HashMap::new()),
            store_locks: Mutex::new(HashMap::new()),
            directive_queue: Mutex::new(loaded_queue),
            directive_tx,
            events_tx,
            known_workspaces: Mutex::new(known),
            activity: Mutex::new(ActivityStore::default()),
            queue_path: Self::directive_queue_path(),
            hermes_home,

            full_access: AtomicBool::new(Self::load_full_access()),
            queue_load_error,
        }))
    }

    fn resolve_hermes_home() -> PathBuf {
        std::env::var("HERMES_HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|h| PathBuf::from(h).join(".hermes"))
            })
            .unwrap_or_else(|| PathBuf::from(".hermes"))
    }

    /// Hermes home owning this daemon (used for profile-scoped role templates).
    #[must_use]
    pub fn hermes_home(&self) -> &Path {
        &self.0.hermes_home
    }

    /// Resolve an owner-declared or built-in tool policy id, fail-closed.
    pub fn resolve_policy_id(
        &self,
        id: &str,
    ) -> hermes_teams_core::Result<hermes_teams_core::types::MemberToolFilter> {
        self.0.config.resolve_policy_id(id)
    }

    /// Test constructor with an explicit durable queue file, so persistence failures can be
    /// injected without touching the host's real queue (t40/LEASE-PERSIST-FAILURE).
    #[cfg(test)]
    pub fn new_with_queue_path(
        auth_mode: AuthMode,
        default_workspace: PathBuf,
        config: TeamsConfig,
        queue_path: Option<PathBuf>,
    ) -> Self {
        Self::new_with_paths(
            auth_mode,
            default_workspace,
            config,
            queue_path,
            Self::resolve_hermes_home(),
        )
    }

    /// Test constructor with an explicit hermes home (profile-scoped role store isolation).
    #[cfg(test)]
    pub fn new_with_home(
        auth_mode: AuthMode,
        default_workspace: PathBuf,
        config: TeamsConfig,
        hermes_home: PathBuf,
    ) -> Self {
        Self::new_with_paths(auth_mode, default_workspace, config, None, hermes_home)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn new_with_paths(
        auth_mode: AuthMode,
        default_workspace: PathBuf,
        config: TeamsConfig,
        queue_path: Option<PathBuf>,
        hermes_home: PathBuf,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        let (directive_tx, _) = watch::channel(0u64);
        let (loaded_queue, queue_load_error) = match Self::load_queue_at(queue_path.as_deref()) {
            Ok(queue) => (queue, None),
            Err(err) => (DirectiveQueue::default(), Some(err.to_string())),
        };
        Self(Arc::new(InnerState {
            started_at: Instant::now(),
            instance_id: hermes_teams_core::types::gen_uuid_v4(),
            auth_mode,
            default_workspace: default_workspace.clone(),
            config,
            workspace_locks: Mutex::new(HashMap::new()),
            store_locks: Mutex::new(HashMap::new()),
            directive_queue: Mutex::new(loaded_queue),
            directive_tx,
            events_tx,
            known_workspaces: Mutex::new(vec![default_workspace]),
            activity: Mutex::new(ActivityStore::default()),
            queue_path,
            hermes_home,
            full_access: AtomicBool::new(false),
            queue_load_error,
        }))
    }

    fn settings_path() -> Option<PathBuf> {
        let home = std::env::var("HERMES_HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|h| PathBuf::from(h).join(".hermes"))
            })?;
        Some(home.join("agent-teams-settings.json"))
    }

    /// Durable directive queue file (per Hermes home, so one daemon per host owns it).
    fn directive_queue_path() -> Option<PathBuf> {
        // Unit tests must never read or write the host's real queue (CONTRATO §7).
        if cfg!(test) {
            return None;
        }
        Self::settings_path().map(|p| p.with_file_name("agent-teams-directives.json"))
    }

    fn load_persisted_queue() -> std::io::Result<DirectiveQueue> {
        Self::load_queue_at(Self::directive_queue_path().as_deref())
    }

    /// Read the durable queue, distinguishing "first run" from "cannot read".
    ///
    /// Only `NotFound` means empty. A permission error, a truncated file or invalid JSON used
    /// to be treated as an empty queue, which silently dropped every pending effect and let
    /// `/recover` answer `ok:true` (t44/RECOVER-FALSE-SUCCESS).
    fn load_queue_at(path: Option<&Path>) -> std::io::Result<DirectiveQueue> {
        let Some(path) = path else {
            return Ok(DirectiveQueue::default());
        };
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DirectiveQueue::default())
            }
            Err(err) => return Err(err),
        };
        let saved = serde_json::from_slice::<PersistedQueue>(&raw).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("directive queue {} is not readable: {err}", path.display()),
            )
        })?;
        let items = VecDeque::from(saved.directives);
        let seq = saved
            .seq
            .max(items.back().map_or(0, |item: &QueuedDirective| item.id));
        Ok(DirectiveQueue {
            seq,
            items,
            acked: saved.acked,
        })
    }

    /// Fail every queued effect while the durable queue is unreadable.
    fn ensure_queue_readable(&self) -> std::io::Result<()> {
        match &self.0.queue_load_error {
            Some(err) => Err(std::io::Error::other(format!(
                "directive queue unavailable: {err}"
            ))),
            None => Ok(()),
        }
    }

    /// Reason the durable queue could not be loaded, if any (surfaced by `/health` and `/poll`).
    pub fn queue_error(&self) -> Option<&str> {
        self.0.queue_load_error.as_deref()
    }

    /// Persist the queue atomically (temp file -> fsync -> rename -> fsync dir).
    ///
    /// Durability matters here: a directive id that survives restart is what makes
    /// redelivery idempotent (CONTRATO §1.4 / §5). Every failure is returned to the caller:
    /// a queue that was not fsynced must never be reported as accepted (t40/LEASE-PERSIST-FAILURE).
    fn persist_queue(path: Option<&Path>, queue: &DirectiveQueue) -> std::io::Result<()> {
        let Some(path) = path else {
            return Ok(());
        };
        let body = PersistedQueue {
            seq: queue.seq,
            directives: queue.items.iter().cloned().collect(),
            acked: queue.acked.clone(),
        };
        let bytes = serde_json::to_vec(&body).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp)?;
            if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
                drop(file);
                let _ = std::fs::remove_file(&tmp);
                return Err(err);
            }
        }
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        if let Some(dir) = path.parent() {
            // A queue that is renamed but not fsynced in its directory may vanish on crash;
            // report the failure instead of pretending the effect is durable.
            let handle = std::fs::File::open(dir)?;
            handle.sync_all()?;
        }
        Ok(())
    }

    fn persist_here(&self, queue: &DirectiveQueue) -> std::io::Result<()> {
        Self::persist_queue(self.0.queue_path.as_deref(), queue)
    }

    fn load_full_access() -> bool {
        if let Ok(v) = std::env::var("HERMES_TEAMS_FULL_ACCESS") {
            if matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes") {
                return true;
            }
        }
        if let Some(p) = Self::settings_path() {
            if let Ok(raw) = std::fs::read_to_string(&p) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(b) = v.get("fullAccess").and_then(serde_json::Value::as_bool) {
                        return b;
                    }
                }
            }
        }
        false
    }

    /// Name of the per-workspace state directory (e.g. `.agent-teams`).
    #[must_use]
    pub fn state_dir_name(&self) -> String {
        self.0.config.state_dir.clone()
    }

    pub fn is_full_access(&self) -> bool {
        self.0.full_access.load(Ordering::Relaxed)
    }

    pub fn set_full_access(&self, enabled: bool) {
        self.0.full_access.store(enabled, Ordering::Relaxed);
        if let Some(p) = Self::settings_path() {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp = p.with_extension("json.tmp");
            let body = serde_json::json!({ "fullAccess": enabled });
            if let Ok(bytes) = serde_json::to_vec_pretty(&body) {
                if std::fs::write(&tmp, bytes).is_ok() {
                    let _ = std::fs::rename(&tmp, &p);
                }
            }
        }
    }

    fn workspaces_registry_path() -> Option<PathBuf> {
        let home = std::env::var("HERMES_HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(|h| PathBuf::from(h).join(".hermes"))
            })?;
        Some(home.join("agent-teams-workspaces.json"))
    }

    fn load_seed_workspaces() -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(reg_path) = Self::workspaces_registry_path() {
            if let Ok(raw) = std::fs::read_to_string(&reg_path) {
                if let Ok(list) = serde_json::from_str::<Vec<String>>(&raw) {
                    for s in list {
                        let p = PathBuf::from(s.trim());
                        if !s.trim().is_empty() && p.is_dir() && !out.iter().any(|x| x == &p) {
                            out.push(p);
                        }
                    }
                }
            }
            // Also seed Hermes's configured terminal.cwd from config.yaml if present.
            if let Some(hermes_home) = reg_path.parent() {
                let cfg_path = hermes_home.join("config.yaml");
                if let Ok(raw) = std::fs::read_to_string(&cfg_path) {
                    for line in raw.lines() {
                        let trimmed = line.trim();
                        if let Some(rest) = trimmed.strip_prefix("cwd:") {
                            let val = rest.trim().trim_matches('"').trim_matches('\'');
                            if !val.is_empty() {
                                let p = PathBuf::from(val);
                                if p.is_dir() && !out.iter().any(|x| x == &p) {
                                    out.push(p);
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn persist_workspaces(list: &[PathBuf]) {
        let Some(reg_path) = Self::workspaces_registry_path() else {
            return;
        };
        let strings: Vec<String> = list
            .iter()
            .filter(|p| p.is_dir())
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        if let Ok(bytes) = serde_json::to_vec_pretty(&strings) {
            if let Some(parent) = reg_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp = reg_path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &reg_path);
            }
        }
    }

    pub fn uptime_secs(&self) -> u64 {
        self.0.started_at.elapsed().as_secs()
    }

    /// Stable id of this daemon process (changes on every restart).
    pub fn instance_id(&self) -> &str {
        &self.0.instance_id
    }

    pub fn auth_mode(&self) -> AuthMode {
        self.0.auth_mode
    }

    pub fn available_policy_ids(&self) -> Vec<String> {
        self.0.config.available_policy_ids()
    }

    pub fn policies_summary(&self) -> serde_json::Value {
        serde_json::to_value(&self.0.config.tool_policies).unwrap_or_else(|_| serde_json::json!({}))
    }

    pub fn resolve_workspace(&self, raw: Option<&str>) -> PathBuf {
        let path = raw
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| self.0.default_workspace.clone(), PathBuf::from);
        self.remember_workspace(&path);
        path
    }

    /// Resolve workspace for a specific `team_id`: honors explicit `raw` workspace if provided,
    /// otherwise locates the known workspace on disk that actually owns `.agent-teams/<team_id>`.
    pub fn resolve_workspace_for_team(&self, raw: Option<&str>, team_id: &str) -> PathBuf {
        if let Some(ws) = raw.map(str::trim).filter(|s| !s.is_empty()) {
            return self.resolve_workspace(Some(ws));
        }
        for candidate in self.known_workspaces() {
            let store = TeamStore::for_workspace(&candidate, Some(&self.0.config.state_dir));
            if store.team_file(team_id).is_file() || store.has_archived_team(team_id) {
                return candidate;
            }
        }
        self.0.default_workspace.clone()
    }

    pub fn remember_workspace(&self, ws: &Path) {
        if let Ok(mut list) = self.0.known_workspaces.lock() {
            if !list.iter().any(|p| p == ws) {
                list.push(ws.to_path_buf());
                if list.len() > 64 {
                    list.remove(0);
                }
                Self::persist_workspaces(&list);
            }
        }
    }

    pub fn known_workspaces(&self) -> Vec<PathBuf> {
        self.0
            .known_workspaces
            .lock()
            .map_or_else(|_| vec![self.0.default_workspace.clone()], |g| g.clone())
    }

    /// Acquire the per-workspace lock and execute a synchronous core operation atomically.
    pub fn with_engine<F, R>(&self, workspace: &Path, f: F) -> R
    where
        F: FnOnce(&TeamEngine) -> R,
    {
        self.with_engine_guarded(workspace, f)
    }

    /// Interprocess single-writer ownership of one canonical state-store root.
    ///
    /// The lock is cached and retained for the life of the process, so every later mutation
    /// of that store is fenced by the same `flock(2)` (t21/B2). A second daemon — even with a
    /// different default workspace — gets an error instead of writing the shared store.
    pub fn claim_store(
        &self,
        workspace: &Path,
    ) -> hermes_teams_core::Result<Arc<hermes_teams_core::StoreLock>> {
        let dir_name = self.state_dir_name();
        let raw_root = workspace.join(&dir_name);
        std::fs::create_dir_all(&raw_root)?;
        // Canonicalize so `<ws>/.agent-teams` and a symlinked alias map to one lock file.
        let root = std::fs::canonicalize(&raw_root)?;
        let mut map = self
            .0
            .store_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(lock) = map.get(&root) {
            return Ok(lock.clone());
        }
        let lock = Arc::new(hermes_teams_core::lock_store_root(&root)?);
        map.insert(root, lock.clone());
        Ok(lock)
    }

    /// Run a mutating core operation only while this process owns the store root.
    ///
    /// Reads may use [`Self::with_engine`]; every write goes through here so a daemon that
    /// does not own the store cannot recover or mutate it (t21/B2).
    pub fn with_write_engine<F, T>(&self, workspace: &Path, f: F) -> hermes_teams_core::Result<T>
    where
        F: FnOnce(&TeamEngine) -> hermes_teams_core::Result<T>,
    {
        let _ownership = self.claim_store(workspace)?;
        self.with_engine_guarded(workspace, f)
    }

    fn with_engine_guarded<F, R>(&self, workspace: &Path, f: F) -> R
    where
        F: FnOnce(&TeamEngine) -> R,
    {
        self.remember_workspace(workspace);
        let lock = {
            let mut map = self
                .0
                .workspace_locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.entry(workspace.to_path_buf())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let store = TeamStore::for_workspace(workspace, Some(&self.0.config.state_dir));
        let engine = TeamEngine::new(store, self.0.config.clone());
        f(&engine)
    }

    /// Drop effects from a team's durable outbox once the queue confirmed them (`t44`).
    ///
    pub fn ack_team_effects(
        &self,
        workspace: &Path,
        team_id: &str,
        ids: &[String],
    ) -> hermes_teams_core::Result<()> {
        if !ids.is_empty() {
            self.with_write_engine(workspace, |engine| engine.ack_effect_outbox(team_id, ids))?;
        }
        Ok(())
    }

    pub fn publish_event(&self, workspace: &Path, team_id: Option<String>, kind: &str) {
        let _ = self.0.events_tx.send(LiveEvent {
            workspace: workspace.to_string_lossy().to_string(),
            team_id,
            kind: kind.to_string(),
            ts: hermes_teams_core::types::now_ms(),
        });
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<LiveEvent> {
        self.0.events_tx.subscribe()
    }

    /// Queue directives and persist them *before* they become visible.
    ///
    /// Returns `Err` when the durable write fails and leaves memory untouched: a consumer that
    /// could not persist an effect must not let `/poll` lease it nor answer success to the
    /// caller (t40/LEASE-PERSIST-FAILURE).
    pub fn enqueue_directives(
        &self,
        workspace: &Path,
        directives: Vec<EngineDirective>,
    ) -> std::io::Result<usize> {
        self.enqueue_directives_with_host(workspace, directives, None)
    }

    pub fn enqueue_directives_with_host(
        &self,
        workspace: &Path,
        directives: Vec<EngineDirective>,
        explicit_host: Option<&str>,
    ) -> std::io::Result<usize> {
        if directives.is_empty() {
            return Ok(0);
        }
        self.ensure_queue_readable()?;
        let state_dir_opt =
            (!self.0.config.state_dir.is_empty()).then_some(self.0.config.state_dir.as_str());
        let store = TeamStore::for_workspace(workspace, state_dir_opt);
        let mut host_cache: HashMap<String, Option<String>> = HashMap::new();
        let explicit_norm = explicit_host
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let mut guard = self
            .0
            .directive_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ws_str = workspace.to_string_lossy().to_string();
        let mut next = DirectiveQueue {
            seq: guard.seq,
            items: guard.items.clone(),
            acked: guard.acked.clone(),
        };
        let mut changed = false;
        let mut added = 0usize;
        for mut dir in directives {
            // Every effect carries a stable id before it is queued or persisted.
            if dir.directive_id().is_empty() {
                dir.ensure_directive_id(hermes_teams_core::types::new_directive_id());
            }
            let did = dir.directive_id().to_string();
            // Durable dedup: never re-queue an effect that is pending or already applied.
            if !did.is_empty()
                && (next.acked.iter().any(|a| a == &did)
                    || next.items.iter().any(|i| i.directive.directive_id() == did))
            {
                continue;
            }
            let tid = directive_team_id(&dir).to_string();
            #[cfg(test)]
            maybe_sabotage_group_file(&store.team_file(&tid))?;
            let target_host: Option<String> = if let Some(explicit_dest) = explicit_norm.as_ref() {
                Some(explicit_dest.clone())
            } else if let Some(cached) = host_cache.get(&tid) {
                cached.clone()
            } else {
                let resolved = match store.load_team(&tid) {
                    Ok(group) => group.captain_host,
                    Err(hermes_teams_core::TeamsError::TeamNotFound(_)) => {
                        let history = store.list_archived_teams().map_err(|err| {
                            std::io::Error::other(format!(
                                "failed to read history for {tid}: {err}"
                            ))
                        })?;
                        history
                            .into_iter()
                            .find(|group| group.id == tid)
                            .and_then(|group| group.captain_host)
                    }
                    Err(err) => {
                        return Err(std::io::Error::other(format!(
                            "failed to load group {tid}: {err}"
                        )));
                    }
                };
                host_cache.insert(tid.clone(), resolved.clone());
                resolved
            };
            next.seq += 1;
            let id = next.seq;
            next.items.push_back(QueuedDirective {
                id,
                workspace: ws_str.clone(),
                directive: dir,
                target_host,
                delivered: false,
                leased_until_ms: None,
            });
            changed = true;
            added += 1;
        }
        if !changed {
            return Ok(0);
        }
        // Never evict unacknowledged work; page delivery instead. Persist first, publish after.
        self.persist_here(&next)?;
        let seq = next.seq;
        *guard = next;
        drop(guard);
        let _ = self.0.directive_tx.send(seq);
        Ok(added)
    }

    pub fn subscribe_directives(&self) -> watch::Receiver<u64> {
        self.0.directive_tx.subscribe()
    }

    /// Lease unleased (or expired-lease) directives for SSE delivery without deleting them until acknowledged.
    pub fn lease_directives(
        &self,
        workspace_filter: Option<&str>,
        host_filter: Option<&str>,
        lease_ms: u64,
    ) -> Vec<QueuedDirective> {
        let Ok(mut guard) = self.0.directive_queue.lock() else {
            return Vec::new();
        };
        let now = hermes_teams_core::types::now_ms();
        let filter = workspace_filter.map(str::trim).filter(|s| !s.is_empty());
        let mut leased = Vec::new();
        let mut first_delivery = false;
        for item in &mut guard.items {
            let matches_ws = filter.is_none_or(|ws| item.workspace == ws);
            let matches_host = host_matches(item.target_host.as_deref(), host_filter);
            let lease_expired = item.leased_until_ms.is_none_or(|until| until <= now);
            if matches_ws && matches_host && lease_expired {
                item.leased_until_ms = Some(now.saturating_add(lease_ms));
                if !item.delivered {
                    item.delivered = true;
                    first_delivery = true;
                }
                leased.push(item.clone());
                if leased.len() == 256 {
                    break;
                }
            }
        }
        if first_delivery {
            // Best effort: the effect is already handed to the consumer, so a failed marker
            // write may cost one redelivery after a restart but never a silent loss. The ACK
            // path keeps the strict persist-before-success rule.
            let _ = self.persist_here(&guard);
        }
        leased
    }

    /// Release a lease immediately when an SSE stream fails to send an event.
    pub fn release_directive_lease(&self, id: u64) {
        if let Ok(mut guard) = self.0.directive_queue.lock() {
            for item in &mut guard.items {
                if item.id == id {
                    item.leased_until_ms = None;
                    break;
                }
            }
        }
        let next = self.0.directive_tx.borrow().wrapping_add(1);
        let _ = self.0.directive_tx.send(next);
    }

    /// Whether a *live* order for `task_id` is queued and not yet acknowledged.
    ///
    /// A handoff persisted while such an order is in flight would let the current owner execute
    /// the retained turn (spawn/assign) after B starts: two workers on one task. The order stops
    /// being live as soon as the engine reconciles it (bind/proof), which is also when the queued
    /// copy becomes a stale duplicate the bridge only ACKs. A poisoned lock fails closed: without
    /// the queue we cannot prove the order is gone (t43/HANDOFF-ORDER-RACE).
    pub fn pending_order_blocks_handoff(
        &self,
        team: &hermes_teams_core::types::TeamState,
        team_id: &str,
        task_id: &str,
    ) -> bool {
        let Ok(guard) = self.0.directive_queue.lock() else {
            return true;
        };
        let live: HashSet<&str> = team
            .bind_orders
            .values()
            .filter(|order| team.bind_order_is_pending(order))
            .map(|order| order.directive_id.as_str())
            .collect();
        guard.items.iter().any(|item| {
            directive_team_id(&item.directive) == team_id
                && directive_task_id(&item.directive) == Some(task_id)
                && live.contains(item.directive.directive_id())
        })
    }

    /// Permanently remove acknowledged directives from the queue.
    ///
    /// Only items that were actually leased to a consumer can be acknowledged: an ACK for an
    /// id that was never delivered must not delete an undelivered effect (t18/LEASE). Items
    /// left untouched keep their lease and are re-delivered when it expires.
    pub fn ack_directives(&self, ids: &[u64]) -> std::io::Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        self.ensure_queue_readable()?;
        let mut guard = self
            .0
            .directive_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = DirectiveQueue {
            seq: guard.seq,
            items: guard.items.clone(),
            acked: guard.acked.clone(),
        };
        let before = next.items.len();
        let mut applied: Vec<String> = Vec::new();
        for item in &next.items {
            // A delivered item stays acknowledgeable across a daemon restart even though the
            // lease itself is memory-only (t43/ACK-RESTART); an effect that was never handed
            // to any consumer still cannot be drained.
            if ids.contains(&item.id)
                && (item.delivered || item.leased_until_ms.is_some())
                && !item.directive.directive_id().is_empty()
            {
                applied.push(item.directive.directive_id().to_string());
            }
        }
        next.items.retain(|item| {
            !(ids.contains(&item.id) && (item.delivered || item.leased_until_ms.is_some()))
        });
        let acked = before.saturating_sub(next.items.len());
        if acked == 0 {
            return Ok(0);
        }
        next.acked.extend(applied);
        let excess = next.acked.len().saturating_sub(MAX_ACKED_IDS);
        if excess > 0 {
            next.acked.drain(0..excess);
        }
        // The ACK is only true once the removal is durable. On failure the items keep their
        // lease in memory and the caller must retry instead of claiming delivery (t40).
        self.persist_here(&next)?;
        *guard = next;
        Ok(acked)
    }

    /// Whether this daemon knows the live subagent handles of the bridge (t24/B2).
    /// Scan active teams across known workspaces (or one filtered workspace), recover stranded
    /// tasks without duplicating already-queued or live subagents, and enqueue directives.
    #[cfg(test)]
    pub fn recover_workspaces(
        &self,
        ws_filter: Option<&Path>,
        live_subagents: &HashSet<String>,
        clear_errors_for_team: Option<&str>,
        host_filter: Option<&str>,
    ) -> usize {
        self.recover_workspaces_with(
            ws_filter,
            live_subagents,
            clear_errors_for_team,
            host_filter,
            RecoveryInventory::Known,
        )
        .expect("test recovery")
    }

    /// Recovery with an explicit inventory state (t24/B2).
    ///
    /// `Unknown` is the startup path: the bridge has not reported its live handles yet, so an
    /// active task whose assignee still carries a persisted `subagent_id` is **not** reassigned.
    /// Only executions with no SID at all are recovered; the authoritative cold recovery runs
    /// when the bridge posts `/api/v1/recover` with its real handle list.
    pub fn recover_workspaces_with(
        &self,
        ws_filter: Option<&Path>,
        live_subagents: &HashSet<String>,
        clear_errors_for_team: Option<&str>,
        host_filter: Option<&str>,
        inventory: RecoveryInventory,
    ) -> Result<usize, String> {
        self.recover_scan(
            ws_filter,
            live_subagents,
            clear_errors_for_team,
            host_filter,
            inventory,
        )
        .map(|(recovered, _)| recovered)
    }

    pub fn recover_with_retry(
        &self,
        ws_filter: Option<&Path>,
        live_subagents: &HashSet<String>,
        clear_errors_for_team: Option<&str>,
        host_filter: Option<&str>,
    ) -> Result<(usize, u64), String> {
        self.recover_scan(
            ws_filter,
            live_subagents,
            clear_errors_for_team,
            host_filter,
            RecoveryInventory::Known,
        )
    }

    fn recover_scan(
        &self,
        ws_filter: Option<&Path>,
        live_subagents: &HashSet<String>,
        clear_errors_for_team: Option<&str>,
        host_filter: Option<&str>,
        inventory: RecoveryInventory,
    ) -> Result<(usize, u64), String> {
        self.ensure_queue_readable()
            .map_err(|err| err.to_string())?;
        let mut retry_after_ms = 0;
        let mut failure: Option<String> = None;
        let workspaces: Vec<PathBuf> = if let Some(ws) = ws_filter {
            vec![ws.to_path_buf()]
        } else {
            self.known_workspaces()
        };

        // Merge members with a recent live "running" heartbeat in ActivityStore so automatic
        // boot/reconnect recovery never revokes an active subagent even if a fresh bridge reports
        // an empty local handle list.
        let now_ms = hermes_teams_core::types::now_ms();
        let mut effective_live_subagents = live_subagents.clone();
        let mut heartbeat_grace = HashMap::new();
        if clear_errors_for_team.is_none() {
            if let Ok(act) = self.0.activity.lock() {
                for entry in act.runtime.values() {
                    if entry.state == "running" && now_ms.saturating_sub(entry.updated_at) < 180_000
                    {
                        if let Some(ref sid) = entry.subagent_id {
                            if !sid.is_empty() {
                                effective_live_subagents.insert(sid.clone());
                                heartbeat_grace.insert(
                                    sid.clone(),
                                    180_000 - now_ms.saturating_sub(entry.updated_at),
                                );
                            }
                        }
                    }
                }
            }
        }

        let auto_grace_ms: u64 = 90_000;
        let startup_unknown = inventory == RecoveryInventory::Unknown;
        let mut recovered_count = 0usize;
        for ws in workspaces {
            if !ws.is_dir() {
                if ws_filter.is_some()
                    || self
                        .0
                        .store_locks
                        .lock()
                        .expect("store lock poisoned")
                        .contains_key(&ws.join(self.state_dir_name()))
                {
                    failure
                        .get_or_insert_with(|| format!("workspace unavailable: {}", ws.display()));
                }
                continue;
            }
            // Ownership is decided once, before any read: a store owned by another daemon is
            // legitimately skipped, but *every* failure of our own store is reported below
            // (t50/RECOVER-FALSE-SUCCESS: an IO error used to look like "no work to do").
            if let Err(err) = self.claim_store(&ws) {
                if !matches!(err, hermes_teams_core::TeamsError::InvalidInput(_)) {
                    failure.get_or_insert(err.to_string());
                }
                continue;
            }
            let scan = self.with_write_engine(&ws, |engine| {
                // Archive-index maintenance is a write: the panel's GET must never backfill
                // metadata (t24/B2). A no-op read once the index exists.
                if engine.store().read_archive_index().is_none() {
                    engine.store().rebuild_archive_index()?;
                }
                let teams = engine.store().list_active_teams().map_err(|err| {
                    hermes_teams_core::TeamsError::InvalidInput(format!(
                        "scan of '{}' failed: {err}",
                        ws.display()
                    ))
                })?;
                for mut team in teams {
                    if !host_matches(team.captain_host.as_deref(), host_filter) {
                        continue;
                    }
                    let mut state_dirty = false;
                    // Effects persisted with a mutation but never confirmed queued are
                    // re-emitted with their original ids — including while the team is halted,
                    // because a paused team still has live children (t44/REVOCATION-OUTBOX).
                    let mut effects: Vec<EngineDirective> = team.effect_outbox.clone();
                    if !team.is_staged() && !team.is_halted() && clear_errors_for_team.is_none() {
                        for cancel in team.handoff_cancellations() {
                            if !effects
                                .iter()
                                .any(|d| d.directive_id() == cancel.directive_id())
                            {
                                effects.push(cancel);
                            }
                        }
                    }
                    // A task already reserved by the durable outbox must not receive a second
                    // order in this same pass: the outbox entry *is* its delivery. Reading the
                    // queue after the replay (instead of before, as t48 did) keeps that
                    // exclusion true for the effects just re-emitted.
                    let mut skip_tasks: HashSet<String> = team.outbox_reserved_tasks();
                    if let Ok(guard) = self.0.directive_queue.lock() {
                        for item in &guard.items {
                            if Path::new(&item.workspace) != ws
                                || directive_team_id(&item.directive) != team.id
                            {
                                continue;
                            }
                            if let Some(tid) = directive_task_id(&item.directive) {
                                skip_tasks.insert(tid.to_string());
                            }
                        }
                    }
                    if clear_errors_for_team == Some(team.id.as_str()) {
                        for m in &mut team.members {
                            if m.spawn_error.take().is_some() {
                                state_dirty = true;
                            }
                        }
                    }
                    let escalated =
                        clear_errors_for_team.is_none() && team.escalated.unwrap_or(false);
                    if startup_unknown {
                        // No reliable inventory yet: an active task with a persisted SID may
                        // still be running on the bridge, so it is skipped instead of
                        // reassigned (t24/B2). SID-less executions are still recovered.
                        let sid_members: HashSet<&str> = team
                            .members
                            .iter()
                            .filter(|m| !m.id.trim().is_empty())
                            .map(|m| m.name.as_str())
                            .collect();
                        for t in &team.tasks {
                            if t.status.is_active()
                                && t.assignee
                                    .as_deref()
                                    .is_some_and(|a| sid_members.contains(a))
                            {
                                skip_tasks.insert(t.id.clone());
                            }
                        }
                    }
                    if clear_errors_for_team.is_none() {
                        for t in &team.tasks {
                            if t.status.is_active() {
                                let last_touch = t.active_since.unwrap_or(0).max(t.updated_at);
                                let age = now_ms.saturating_sub(last_touch);
                                if !t.reassigning.unwrap_or(false)
                                    && t.assignee.as_deref() != Some("captain")
                                {
                                    let sid = t
                                        .assignee
                                        .as_deref()
                                        .and_then(|name| team.find_member(name))
                                        .map(|m| m.id.as_str())
                                        .unwrap_or_default();
                                    let bound = team.bind_evidence.iter().any(|proof| {
                                        proof.subagent_id == sid
                                            && proof.task_id.as_deref() == Some(t.id.as_str())
                                            && proof.attempt_id == t.attempt_id
                                            && proof.run_id == t.run_id
                                            && t.assignee.as_deref() == Some(proof.member.as_str())
                                            && team.find_member(&proof.member).is_some_and(|m| {
                                                m.bind_generation == proof.generation
                                            })
                                    });
                                    if !bound || !live_subagents.contains(sid) {
                                        let remaining =
                                            auto_grace_ms.saturating_sub(age).max(if bound {
                                                heartbeat_grace
                                                    .get(sid)
                                                    .copied()
                                                    .unwrap_or_default()
                                            } else {
                                                0
                                            });
                                        if remaining > 0 {
                                            let delay = remaining.clamp(1000, 90_000);
                                            if retry_after_ms == 0 || delay < retry_after_ms {
                                                retry_after_ms = delay;
                                            }
                                        }
                                    }
                                }
                                if age < auto_grace_ms {
                                    skip_tasks.insert(t.id.clone());
                                }
                            }
                        }
                    }
                    let dirs = if team.is_staged() || team.is_halted() || escalated {
                        Vec::new()
                    } else {
                        hermes_teams_core::scheduler::recover_stranded_tasks_filtered(
                            &mut team,
                            &effective_live_subagents,
                            &skip_tasks,
                        )
                    };
                    for directive in &dirs {
                        if !effects
                            .iter()
                            .any(|d| d.directive_id() == directive.directive_id())
                        {
                            effects.push(directive.clone());
                        }
                    }
                    // Persist the mutation *with* its effects, before the queue is touched. A
                    // relaunch that only reached the queue used to be lost on a failed enqueue
                    // (t49: "outbox durable también para relanzamientos").
                    for directive in &effects {
                        state_dirty |= team.record_effect(directive);
                    }
                    state_dirty |= !dirs.is_empty();
                    if state_dirty {
                        engine.store().save_team(&team).map_err(|err| {
                            hermes_teams_core::TeamsError::InvalidInput(format!(
                                "team '{}': recovery state not saved: {err}",
                                team.id
                            ))
                        })?;
                    }
                    let queued_ids: Vec<String> = team
                        .effect_outbox
                        .iter()
                        .map(|d| d.directive_id().to_string())
                        .filter(|id| !id.is_empty())
                        .collect();
                    if queued_ids.is_empty() {
                        if !dirs.is_empty() {
                            recovered_count += dirs.len();
                        }
                        continue;
                    }
                    match self.enqueue_directives(&ws, team.effect_outbox.clone()) {
                        Ok(_) => {
                            // The queue now owns the effect durably; drop it from the outbox.
                            if let Err(err) = engine.ack_effect_outbox(&team.id, &queued_ids) {
                                return Err(hermes_teams_core::TeamsError::InvalidInput(format!(
                                    "team '{}': effect outbox not acknowledged: {err}",
                                    team.id
                                )));
                            }
                            if !dirs.is_empty() {
                                recovered_count += dirs.len();
                            }
                        }
                        Err(err) => {
                            // The outbox stays on disk: the next pass (bridge retry, restart or
                            // manual `/recover`) re-emits the same ids.
                            return Err(hermes_teams_core::TeamsError::InvalidInput(format!(
                                "team '{}': recovery effects not queued: {err}",
                                team.id
                            )));
                        }
                    }
                }
                Ok::<(), hermes_teams_core::TeamsError>(())
            });
            if let Err(err) = scan {
                failure.get_or_insert(err.to_string());
            }
        }
        match failure {
            Some(err) => Err(err),
            None => Ok((recovered_count, retry_after_ms)),
        }
    }

    pub fn mark_team_halted_activity(&self, team_id: &str) {
        let ts = hermes_teams_core::types::now_ms();
        let mut guard = self
            .0
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for ((tid, _), entry) in &mut guard.runtime {
            if tid == team_id {
                entry.state = "cancelled".to_string();
                entry.current_tool = None;
                entry.current_tool_detail = None;
                entry.updated_at = ts;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_activity(
        &self,
        team_id: &str,
        member: &str,
        subagent_id: Option<String>,
        kind: &str,
        tool: Option<String>,
        summary: String,
        detail: Option<String>,
        status: Option<String>,
        duration_ms: Option<u64>,
        runtime_state: Option<String>,
        error: Option<String>,
    ) -> ActivityEvent {
        let ts = hermes_teams_core::types::now_ms();
        let mut guard = self
            .0
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.seq += 1;
        let id = guard.seq;
        let is_err_status = status.as_deref() == Some("error");
        let ev = ActivityEvent {
            id,
            ts,
            team_id: team_id.to_string(),
            member: member.to_string(),
            subagent_id: subagent_id.clone(),
            kind: kind.to_string(),
            tool: tool.clone(),
            summary: summary.clone(),
            detail: detail.clone(),
            status,
            duration_ms,
        };
        let buf = guard.events.entry(team_id.to_string()).or_default();
        buf.push_back(ev.clone());
        while buf.len() > 240 {
            buf.pop_front();
        }

        // Update live per-member runtime snapshot when a specific member is referenced.
        if !member.is_empty() && member != "system" {
            let key = (team_id.to_string(), member.to_string());
            let entry = guard
                .runtime
                .entry(key)
                .or_insert_with(|| MemberRuntimeState {
                    team_id: team_id.to_string(),
                    member: member.to_string(),
                    subagent_id: subagent_id.clone(),
                    state: "idle".to_string(),
                    current_tool: None,
                    current_tool_detail: None,
                    tool_count: 0,
                    started_at: ts,
                    updated_at: ts,
                    last_summary: None,
                    error: None,
                });
            if let Some(sid) = subagent_id.filter(|s| !s.is_empty()) {
                entry.subagent_id = Some(sid);
            }
            entry.updated_at = ts;

            match kind {
                "spawned" => {
                    entry.state = "running".to_string();
                    entry.started_at = ts;
                    entry.current_tool = None;
                    entry.current_tool_detail = None;
                    entry.error = None;
                    entry.last_summary = Some(summary);
                }
                "tool_start" => {
                    entry.state = "running".to_string();
                    entry.current_tool = tool;
                    entry.current_tool_detail = detail.or(Some(summary));
                }
                "tool_end" => {
                    entry.tool_count += 1;
                    entry.current_tool = None;
                    entry.current_tool_detail = None;
                    entry.last_summary = Some(summary);
                    if is_err_status {
                        entry.error = error.or(detail);
                    } else {
                        entry.error = None;
                    }
                }
                "blocked" => {
                    entry.current_tool = None;
                    entry.current_tool_detail = None;
                    entry.last_summary = Some(summary);
                }
                "completed" | "succeeded" => {
                    entry.state = "succeeded".to_string();
                    entry.current_tool = None;
                    entry.current_tool_detail = None;
                    entry.last_summary = Some(summary);
                    entry.error = None;
                }
                "failed" => {
                    entry.state = "failed".to_string();
                    entry.current_tool = None;
                    entry.current_tool_detail = None;
                    entry.error = error.or(Some(summary.clone()));
                    entry.last_summary = Some(summary);
                }
                "cancelled" | "interrupted" => {
                    entry.state = kind.to_string();
                    entry.current_tool = None;
                    entry.current_tool_detail = None;
                    entry.last_summary = Some(summary);
                }
                _ => {
                    if let Some(ref st) = runtime_state {
                        entry.state.clone_from(st);
                    }
                    if let Some(err) = error {
                        entry.error = Some(err);
                    }
                    entry.last_summary = Some(summary);
                }
            }
            if let Some(st) = runtime_state {
                entry.state = st;
            }
        }
        ev
    }

    pub fn get_team_activity(
        &self,
        team_id: &str,
    ) -> (Vec<MemberRuntimeState>, Vec<ActivityEvent>) {
        let guard = self
            .0
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let events: Vec<ActivityEvent> = guard
            .events
            .get(team_id)
            .map(|q| q.iter().rev().cloned().collect())
            .unwrap_or_default();
        let members: Vec<MemberRuntimeState> = guard
            .runtime
            .values()
            .filter(|r| r.team_id == team_id)
            .cloned()
            .collect();
        (members, events)
    }

    pub fn clear_team_activity(&self, team_id: &str) {
        let mut guard = self
            .0
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.events.remove(team_id);
        guard.runtime.retain(|(tid, _), _| tid != team_id);
    }
}
#[cfg(test)]
thread_local! {
    static SABOTAGE_NEXT_RESOLVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn arm_sabotage_next_resolve() {
    SABOTAGE_NEXT_RESOLVE.with(|flag| flag.set(true));
}

#[cfg(test)]
fn maybe_sabotage_group_file(path: &std::path::Path) -> std::io::Result<()> {
    let armed = SABOTAGE_NEXT_RESOLVE.with(|flag| flag.replace(false));
    if armed {
        let backup = path.with_extension("bak");
        std::fs::rename(path, &backup)?;
        std::fs::create_dir(path)?;
    }
    Ok(())
}
