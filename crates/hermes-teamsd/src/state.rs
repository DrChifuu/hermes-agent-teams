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

/// Outcome of checking the per-attempt auto-recovery guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoRecoveryDecision {
    /// First stalled exit for this `(team, member, task, attempt)` -> emit recovery.
    FireRecovery,
    /// Duplicate terminal telemetry for the same `subagent_id` -> ignore.
    DuplicateTelemetry,
    /// A second, different `subagent_id` also exited without closing the task -> escalate.
    Exhausted,
}

#[derive(Debug)]
struct InnerState {
    started_at: Instant,
    auth_mode: AuthMode,
    default_workspace: PathBuf,
    config: TeamsConfig,
    /// Per-workspace mutex serializing disk mutations cleanly without global contention.
    workspace_locks: Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
    /// Pending directives triggered by `WebUI` clicks, drained by the Hermes plugin bridge.
    directive_queue: Mutex<(u64, VecDeque<QueuedDirective>)>,
    /// Watch notifier bumped whenever directives are enqueued, waking SSE consumers immediately.
    directive_tx: watch::Sender<u64>,
    /// Broadcast channel for real-time `WebUI` SSE subscribers.
    events_tx: broadcast::Sender<LiveEvent>,
    /// Track known workspaces so `/api/v1/state` without explicit workspace still finds active teams.
    known_workspaces: Mutex<Vec<PathBuf>>,
    /// In-memory ring buffer of live background agent activity + per-member runtime status.
    activity: Mutex<ActivityStore>,
    /// Per-attempt auto-recovery guard keyed by `(team_id, member_name, task_id, attempt_id) -> first_subagent_id`.
    auto_recovered_tasks: Mutex<HashMap<(String, String, String, String), String>>,
    /// When enabled, new teams default to `approval: "automatic"` and `toolPolicy: "full"`.
    full_access: AtomicBool,
}

/// Thread-safe shared daemon state.
#[derive(Debug, Clone)]
pub struct AppState(Arc<InnerState>);

impl AppState {
    pub fn new(auth_mode: AuthMode, default_workspace: PathBuf, config: TeamsConfig) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        let (directive_tx, _) = watch::channel(0u64);
        let mut known = vec![default_workspace.clone()];
        for ws in Self::load_seed_workspaces() {
            if ws.is_dir() && !known.iter().any(|p| p == &ws) {
                known.push(ws);
            }
        }
        Self(Arc::new(InnerState {
            started_at: Instant::now(),
            auth_mode,
            default_workspace,
            config,
            workspace_locks: Mutex::new(HashMap::new()),
            directive_queue: Mutex::new((0, VecDeque::new())),
            directive_tx,
            events_tx,
            known_workspaces: Mutex::new(known),
            activity: Mutex::new(ActivityStore::default()),
            auto_recovered_tasks: Mutex::new(HashMap::new()),
            full_access: AtomicBool::new(Self::load_full_access()),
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

    pub fn enqueue_directives(&self, workspace: &Path, directives: Vec<EngineDirective>) {
        self.enqueue_directives_with_host(workspace, directives, None);
    }

    pub fn enqueue_directives_with_host(
        &self,
        workspace: &Path,
        directives: Vec<EngineDirective>,
        explicit_host: Option<&str>,
    ) {
        if directives.is_empty() {
            return;
        }
        let state_dir_opt = (!self.0.config.state_dir.is_empty())
            .then_some(self.0.config.state_dir.as_str());
        let store = TeamStore::for_workspace(workspace, state_dir_opt);
        let mut host_cache: HashMap<String, Option<String>> = HashMap::new();
        let explicit_norm = explicit_host
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let new_seq = if let Ok(mut guard) = self.0.directive_queue.lock() {
            let ws_str = workspace.to_string_lossy().to_string();
            for dir in directives {
                let tid = directive_team_id(&dir);
                let target_host = explicit_norm.clone().or_else(|| {
                    host_cache
                        .entry(tid.to_string())
                        .or_insert_with(|| {
                            store
                                .load_team(tid)
                                .ok()
                                .and_then(|t| t.captain_host)
                                .or_else(|| {
                                    store.list_archived_teams().ok().and_then(|all| {
                                        all.into_iter()
                                            .find(|t| t.id == tid)
                                            .and_then(|t| t.captain_host)
                                    })
                                })
                        })
                        .clone()
                });
                guard.0 += 1;
                let id = guard.0;
                guard.1.push_back(QueuedDirective {
                    id,
                    workspace: ws_str.clone(),
                    directive: dir,
                    target_host,
                    leased_until_ms: None,
                });
            }
            while guard.1.len() > 256 {
                guard.1.pop_front();
            }
            Some(guard.0)
        } else {
            None
        };
        if let Some(seq) = new_seq {
            let _ = self.0.directive_tx.send(seq);
        }
    }

    pub fn subscribe_directives(&self) -> watch::Receiver<u64> {
        self.0.directive_tx.subscribe()
    }

    pub fn drain_directives(
        &self,
        workspace_filter: Option<&str>,
        host_filter: Option<&str>,
    ) -> Vec<QueuedDirective> {
        let Ok(mut guard) = self.0.directive_queue.lock() else {
            return Vec::new();
        };
        let filter = workspace_filter.map(str::trim).filter(|s| !s.is_empty());
        let mut drained = Vec::new();
        let mut remaining = VecDeque::new();
        while let Some(item) = guard.1.pop_front() {
            if filter.is_none_or(|ws| item.workspace == ws)
                && host_matches(item.target_host.as_deref(), host_filter)
            {
                drained.push(item);
            } else {
                remaining.push_back(item);
            }
        }
        guard.1 = remaining;
        drained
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
        for item in &mut guard.1 {
            let matches_ws = filter.is_none_or(|ws| item.workspace == ws);
            let matches_host = host_matches(item.target_host.as_deref(), host_filter);
            let lease_expired = item.leased_until_ms.is_none_or(|until| until <= now);
            if matches_ws && matches_host && lease_expired {
                item.leased_until_ms = Some(now.saturating_add(lease_ms));
                leased.push(item.clone());
            }
        }
        leased
    }

    /// Release a lease immediately when an SSE stream fails to send an event.
    pub fn release_directive_lease(&self, id: u64) {
        if let Ok(mut guard) = self.0.directive_queue.lock() {
            for item in &mut guard.1 {
                if item.id == id {
                    item.leased_until_ms = None;
                    break;
                }
            }
        }
        let next = self.0.directive_tx.borrow().wrapping_add(1);
        let _ = self.0.directive_tx.send(next);
    }

    /// Permanently remove acknowledged directives from the queue.
    pub fn ack_directives(&self, ids: &[u64]) -> usize {
        if ids.is_empty() {
            return 0;
        }
        let Ok(mut guard) = self.0.directive_queue.lock() else {
            return 0;
        };
        let before = guard.1.len();
        guard.1.retain(|item| !ids.contains(&item.id));
        before.saturating_sub(guard.1.len())
    }

    /// Check/record per-attempt auto-recovery state.
    pub fn check_or_record_auto_recovery(
        &self,
        team_id: &str,
        member: &str,
        task_id: &str,
        attempt_id: &str,
        subagent_id: Option<&str>,
    ) -> AutoRecoveryDecision {
        let key = (
            team_id.to_string(),
            member.to_string(),
            task_id.to_string(),
            attempt_id.to_string(),
        );
        let sid = subagent_id.unwrap_or("").trim().to_string();
        let Ok(mut guard) = self.0.auto_recovered_tasks.lock() else {
            return AutoRecoveryDecision::DuplicateTelemetry;
        };
        if let Some(prev_sid) = guard.get(&key) {
            if sid.is_empty() || prev_sid == &sid {
                AutoRecoveryDecision::DuplicateTelemetry
            } else {
                AutoRecoveryDecision::Exhausted
            }
        } else {
            guard.insert(key, sid);
            AutoRecoveryDecision::FireRecovery
        }
    }

    /// Scan active teams across known workspaces (or one filtered workspace), recover stranded
    /// tasks without duplicating already-queued or live subagents, and enqueue directives.
    pub fn recover_workspaces(
        &self,
        ws_filter: Option<&Path>,
        live_subagents: &HashSet<String>,
        clear_errors_for_team: Option<&str>,
        host_filter: Option<&str>,
    ) -> usize {
        let workspaces: Vec<PathBuf> = if let Some(ws) = ws_filter {
            vec![ws.to_path_buf()]
        } else {
            self.known_workspaces()
        };

        // Collect (team_id, task_id) already queued OR in-flight (leased over SSE) so we never
        // duplicate recovery directives.
        let mut queued_tasks_by_team: HashMap<String, HashSet<String>> = HashMap::new();
        let collect_dir = |map: &mut HashMap<String, HashSet<String>>, dir: &EngineDirective| {
            match dir {
                EngineDirective::SpawnMember {
                    team_id,
                    task_id: Some(tid),
                    ..
                }
                | EngineDirective::WakeMember {
                    team_id,
                    task_id: Some(tid),
                    ..
                } => {
                    map.entry(team_id.clone()).or_default().insert(tid.clone());
                }
                _ => {}
            }
        };
        if let Ok(guard) = self.0.directive_queue.lock() {
            for item in &guard.1 {
                collect_dir(&mut queued_tasks_by_team, &item.directive);
            }
        }

        // Merge members with a recent live "running" heartbeat in ActivityStore so automatic
        // boot/reconnect recovery never revokes an active subagent even if a fresh bridge reports
        // an empty local handle list.
        let now_ms = hermes_teams_core::types::now_ms();
        let mut effective_live_subagents = live_subagents.clone();
        if clear_errors_for_team.is_none() {
            if let Ok(act) = self.0.activity.lock() {
                for entry in act.runtime.values() {
                    if entry.state == "running" && now_ms.saturating_sub(entry.updated_at) < 180_000
                    {
                        if let Some(ref sid) = entry.subagent_id {
                            if !sid.is_empty() {
                                effective_live_subagents.insert(sid.clone());
                            }
                        }
                    }
                }
            }
        }

        let auto_grace_ms: u64 = 90_000;
        let mut recovered_count = 0usize;
        for ws in workspaces {
            if !ws.is_dir() {
                continue;
            }
            self.with_engine(&ws, |engine| {
                let teams = engine.store().list_active_teams().unwrap_or_default();
                for mut team in teams {
                    if team.is_staged() || team.is_halted() {
                        continue;
                    }
                    if !host_matches(team.captain_host.as_deref(), host_filter) {
                        continue;
                    }
                    if clear_errors_for_team.is_none() && team.escalated.unwrap_or(false) {
                        continue;
                    }
                    let mut dirty = false;
                    if clear_errors_for_team == Some(team.id.as_str()) {
                        for m in &mut team.members {
                            if m.spawn_error.take().is_some() {
                                dirty = true;
                            }
                        }
                    }
                    let mut skip_tasks = queued_tasks_by_team
                        .get(&team.id)
                        .cloned()
                        .unwrap_or_default();
                    if clear_errors_for_team.is_none() {
                        for t in &team.tasks {
                            if t.status.is_active() {
                                let last_touch = t.active_since.unwrap_or(0).max(t.updated_at);
                                if now_ms.saturating_sub(last_touch) < auto_grace_ms {
                                    skip_tasks.insert(t.id.clone());
                                }
                            }
                        }
                    }
                    let dirs = hermes_teams_core::scheduler::recover_stranded_tasks_filtered(
                        &mut team,
                        &effective_live_subagents,
                        &skip_tasks,
                    );
                    if (!dirs.is_empty() || dirty) && engine.store().save_team(&team).is_ok() {
                        recovered_count += dirs.len().max(usize::from(dirty));
                        if !dirs.is_empty() {
                            self.enqueue_directives(&ws, dirs);
                        }
                    }
                }
            });
        }
        recovered_count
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
        if let Ok(mut recovered) = self.0.auto_recovered_tasks.lock() {
            recovered.retain(|(tid, _, _, _), _| tid != team_id);
        }
    }
}
