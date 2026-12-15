use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// Cap on the durable launch-order registry (t28/B1). Only orders that have not produced a
/// bind proof yet are useful, so the oldest entries are dropped first.
pub const MAX_BIND_ORDERS: usize = 256;

/// Cap on the durable continuation ledger (`t44`). Records for closed attempts are pruned by
/// lifetime; this only bounds the pathological case of many live attempts.
pub const MAX_CONTINUATIONS: usize = 256;

/// Stable business tool names — exact 1:1 parity with `dsh-agent-teams`.
pub const TEAM_TOOL_NAMES: &[&str] = &[
    "agent_teams_create",
    "agent_teams_approve",
    "agent_teams_edit_plan",
    "agent_teams_add_member",
    "agent_teams_remove_member",
    "agent_teams_create_task",
    "agent_teams_reassign_task",
    "agent_teams_claim_task",
    "agent_teams_update_task",
    "agent_teams_amend_task",
    "agent_teams_send_message",
    "agent_teams_status",
    "agent_teams_resume",
    "agent_teams_delete",
];

/// Four coordination tools always exposed to team members.
pub const MEMBER_TOOL_NAMES: &[&str] = &[
    "agent_teams_claim_task",
    "agent_teams_update_task",
    "agent_teams_send_message",
    "agent_teams_status",
];

/// Ten captain-only tools that members may never invoke.
pub const CAPTAIN_TOOL_NAMES: &[&str] = &[
    "agent_teams_create",
    "agent_teams_approve",
    "agent_teams_edit_plan",
    "agent_teams_add_member",
    "agent_teams_remove_member",
    "agent_teams_create_task",
    "agent_teams_reassign_task",
    "agent_teams_amend_task",
    "agent_teams_resume",
    "agent_teams_delete",
];

/// Current Unix timestamp in milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Sanitize a human team name into a safe filesystem directory identifier.
pub fn sanitize_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_dash = false;
        } else if (c == '-' || c == '_' || c.is_whitespace() || c == '.')
            && !prev_dash
            && !out.is_empty()
        {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        format!("team-{}", now_ms())
    } else {
        trimmed
    }
}

/// Generate a monotonic-enough opaque unique token (hex timestamp + counter).
pub fn gen_token(prefix: &str, seq: u64) -> String {
    format!("{prefix}-{:x}-{seq}", now_ms())
}

/// Stable id for a cancellation effect derived from its target execution.
///
/// A retry after a failed enqueue, or a recovery pass that re-emits the same persisted
/// cancellation, must reuse the id: the queue/ACK dedup window then turns the replay into a
/// no-op instead of a second cancel (`t44/REVOCATION-OUTBOX`).
pub fn cancellation_directive_id(team_id: &str, member: &str, subagent_id: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    team_id.hash(&mut hasher);
    member.hash(&mut hasher);
    subagent_id.hash(&mut hasher);
    format!("cancel-{:016x}", hasher.finish())
}

/// Stable id of the *original* assign/launch effect of one execution (t50/HANDOFF-PREVIOUS-SID).
///
/// A mutation that schedules work persists the assign in `TeamState.effect_outbox` with this id
/// **before** the queue is touched. If the enqueue fails, recovery re-emits exactly this effect
/// with the same id: the retry is the same order (queue dedup by id), never a second one, and
/// it is still delivered when the member's previous SID is alive because the identity names the
/// new attempt, not the member's last execution.
#[must_use]
pub fn assignment_directive_id(
    team_id: &str,
    task_id: &str,
    attempt_id: &str,
    run_id: &str,
) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    team_id.hash(&mut hasher);
    task_id.hash(&mut hasher);
    attempt_id.hash(&mut hasher);
    run_id.hash(&mut hasher);
    format!("assign-{:016x}", hasher.finish())
}

/// Generate a random UUID v4 string (RFC 4122 layout, lowercase hex).
///
/// Execution identity must not be derived from the clock nor from a shared counter
/// (two `claim`s in the same millisecond still need distinct `run_id`s), so the
/// bytes come from the kernel CSPRNG. A mixed entropy fallback keeps the daemon
/// usable on hosts without `/dev/urandom` (still not clock-only: pid + counter +
/// stack address are folded in).
pub fn gen_uuid_v4() -> String {
    use std::io::Read;
    use std::sync::atomic::{AtomicU64, Ordering};

    static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(1);

    let mut bytes = [0u8; 16];
    let mut filled = false;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        filled = f.read_exact(&mut bytes).is_ok();
    }
    if !filled {
        let mut seed = Vec::new();
        seed.extend_from_slice(&now_ms().to_le_bytes());
        seed.extend_from_slice(&std::process::id().to_le_bytes());
        seed.extend_from_slice(&FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        seed.extend_from_slice(&(&bytes as *const _ as usize).to_le_bytes());
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for (i, slot) in bytes.iter_mut().enumerate() {
            for b in &seed {
                state ^= u64::from(*b).wrapping_add(i as u64);
                state = state.wrapping_mul(0x1000_0000_1B3);
                state ^= state >> 29;
            }
            *slot = (state & 0xff) as u8;
        }
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Stable identifier of one directive *effect* (never of a delivery attempt).
pub fn new_directive_id() -> String {
    format!("dir-{}", gen_uuid_v4())
}

/// How a `wake_member` directive must be delivered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Append to the member mailbox (and optionally steer a live turn).
    #[default]
    Mail,
    /// Scheduler-issued task assignment: cancel/wait the previous turn, then launch.
    Assign,
}

/// Task lifecycle statuses in progression order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Claimed,
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Claimed | Self::InProgress)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Claimed => "claimed",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured quality-gate task kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Requirements,
    Implementation,
    Verification,
    Review,
    Repair,
    Integration,
    #[default]
    Work,
}

impl TaskKind {
    pub const fn is_quality(self) -> bool {
        !matches!(self, Self::Work)
    }

    pub const fn requires_verdict(self) -> bool {
        matches!(self, Self::Review | Self::Requirements)
    }

    pub const fn requires_scope_and_verify(self) -> bool {
        matches!(self, Self::Implementation | Self::Repair)
    }
}

/// Review / requirements conclusion. Only `Pass` may complete those kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Pass,
    NeedsRevision,
    Reject,
}

/// Severity level for review findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    Low,
    Medium,
    High,
    Blocker,
}

/// One structured review finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewFinding {
    #[serde(default)]
    pub id: String,
    pub severity: FindingSeverity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(alias = "description")]
    pub problem: String,
    #[serde(alias = "fix")]
    pub required_fix: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved: Option<bool>,
}

/// Result of one acceptance criterion checked at completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptanceResult {
    pub criterion: String,
    pub status: CheckOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// Result of one verification command executed at completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandResult {
    #[serde(alias = "cmd")]
    pub command: String,
    pub status: CheckOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "output")]
    pub evidence: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    #[serde(alias = "pass", alias = "ok")]
    Passed,
    #[serde(alias = "fail", alias = "error")]
    Failed,
}

/// Deserialize an optional millisecond timestamp that may be stored as an integer or float (e.g. JS `stat.mtimeMs`).
fn deserialize_opt_u64_lenient<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    if let Some(serde_json::Value::Number(n)) = val {
        if let Some(u) = n.as_u64() {
            return Ok(Some(u));
        }
        if let Some(f) = n.as_f64() {
            if f.is_finite() && f >= 0.0 {
                return Ok(Some(f as u64));
            }
        }
    }
    Ok(None)
}

/// Digest of one workspace path at a single instant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactDigest {
    pub path: String,
    pub present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_opt_u64_lenient"
    )]
    pub mtime_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreadable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactScopeGap {
    pub pattern: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactSnapshot {
    pub at: u64,
    pub artifacts: Vec<ArtifactDigest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gaps: Option<Vec<ArtifactScopeGap>>,
}

/// Profile / team review-loop limits.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewPolicy {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requirements_min_rounds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requirements_max_rounds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_max_rounds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_repair_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_reviewers: Option<Vec<String>>,
}

/// One captain-only contract amendment recorded on a quality task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRevision {
    pub at: u64,
    pub by: String,
    pub reason: String,
    pub fields: Vec<String>,
    pub previous: BTreeMap<String, serde_json::Value>,
}

/// Append-only supplemental observations on a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskEvidence {
    pub at: u64,
    pub by: String,
    pub attempt: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acceptance_results: Option<Vec<AcceptanceResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands_run: Option<Vec<CommandResult>>,
}

/// One task inside a team's DAG.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamTask {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_seed_id: Option<String>,
    pub id: String,
    pub subject: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: TaskStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_from_member_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reassigning: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<TaskKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<ReviewVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub findings: Option<Vec<ReviewFinding>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objective: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_scope: Option<Vec<String>>,
    /// Concrete workspace-relative paths this task may write (None = not declared).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scopes: Option<Vec<String>>,
    /// Execution identity of the current attempt (UUID v4, set by `claim`).
    ///
    /// Persisted in `TeamState::runs` rather than inline so a legacy `team.json`
    /// round-trips without inventing new keys (`RT-08`); hydrated on load.
    #[serde(skip)]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_of_scope: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deliverables: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub non_goals: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acceptance_results: Option<Vec<AcceptanceResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands_run: Option<Vec<CommandResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supplemental_evidence: Option<Vec<TaskEvidence>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed_task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed_attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed_artifacts: Option<Vec<ArtifactDigest>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed_gaps: Option<Vec<ArtifactScopeGap>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed_scope: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed_during_drift: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict_start_snapshot: Option<ArtifactSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_snapshot: Option<ArtifactSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finding_source_task_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_finding_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage_of: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revisions: Option<Vec<TaskRevision>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_since: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_duration_ms: Option<u64>,
    pub created_at: u64,
    pub updated_at: u64,
}

impl TeamTask {
    pub fn effective_kind(&self) -> TaskKind {
        self.kind.unwrap_or(TaskKind::Work)
    }

    /// Start (or keep running) the active work timer for this task stage at `now` (epoch ms).
    pub fn start_work_timer(&mut self, now: u64) {
        if self.active_since.is_none() {
            self.active_since = Some(now);
        }
    }

    /// Stop the active work timer for this task stage at `now` (epoch ms) and accumulate elapsed ms.
    pub fn stop_work_timer(&mut self, now: u64) {
        if let Some(since) = self.active_since.take() {
            let delta = now.saturating_sub(since);
            let prev = self.work_duration_ms.unwrap_or(0);
            self.work_duration_ms = Some(prev.saturating_add(delta));
        }
    }
}

/// Member lifecycle status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberStatus {
    Idle,
    Working,
    Removed,
}

/// Owner-declared tool policy filter resolved for a member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberToolFilter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// Fallback LLM route for unavailable member models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamModelFallback {
    pub provider: String,
    pub model: String,
}

/// Which member route fields came from an explicit caller override (prompt / panel)
/// instead of being inherited from the Captain or a role template. `None` on an old team
/// record means "legacy record: every stored field is treated as explicit".
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteProvenance {
    #[serde(default)]
    pub provider: bool,
    #[serde(default)]
    pub model: bool,
    #[serde(default)]
    pub reasoning_effort: bool,
    #[serde(default)]
    pub execution_prompt: bool,
}

/// One team member backed by a continuable Hermes subagent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamMember {
    /// Durable Hermes subagent session ID (empty while staged / unspawned).
    pub id: String,
    /// Unique display name inside the team.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_prompt: Option<String>,
    /// Persistent role template (`RoleTemplate.id`) governing this member (PLAN.md §5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_template_id: Option<String>,
    /// Optional explicit skills requested for this member/turn (merged with role skills).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// Provenance of the stored route fields (prompt override vs inherited Captain).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_explicit: Option<RouteProvenance>,
    /// Effective route resolved by the plugin immediately before the last turn (audit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_route: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<TeamModelFallback>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_active: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_filter: Option<MemberToolFilter>,
    pub joined_at: u64,
    pub status: MemberStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopping: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spawn_error: Option<String>,
    /// Monotonic counter of *accepted* binds for this member (t28/B1). It increments every
    /// time a callback rotates `id` to a new subagent, so a stale callback that only names
    /// a run/task/attempt cannot silently rebind the live execution: it must also match the
    /// previous SID (CAS) recorded with the generation.
    #[serde(default)]
    pub bind_generation: u32,
    /// Subagent id revoked by an in-place `update_member` (t40/IDLE-REVOKE). A live child that
    /// was still `Idle` when its lease was revoked still delivers its terminal callback; this
    /// durable marker lets `confirm_terminal` reconcile exactly that generation once without
    /// touching a later attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_subagent_id: Option<String>,
}

/// One durable JSONL mailbox message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamMessage {
    pub id: String,
    pub from: String,
    pub to: String,
    pub content: String,
    pub ts: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_claimed_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_task_status: Option<TaskStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discarded_at: Option<u64>,
}

/// Planning mode for named profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskPlanningMode {
    Captain,
    Seed,
}

/// Immutable named profile snapshot stored on the team.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamProfileSnapshot {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<TeamModelFallback>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_planning: Option<TaskPlanningMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_policy: Option<ReviewPolicy>,
}

/// Two-phase execution lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamPhase {
    Staged,
    #[default]
    Running,
}

/// Human-facing review sub-state while staged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanReviewState {
    #[default]
    AwaitingReview,
    AwaitingFeedback,
}

/// Durable proof that a spawn/wake callback was accepted for one execution (t24/B1).
///
/// The bind tuple (`run_id`, `task_id`, `attempt_id`, `subagent_id`) is persisted together
/// with the `directive_id` that ordered the launch, so a replay of the same directive can be
/// rejected by comparison instead of guessing from the live member id (which rotates on
/// every legitimate rebind).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BindEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    pub subagent_id: String,
    pub member: String,
    pub bound_at: u64,
    /// Bind generation produced by this accepted callback (starts at 1).
    #[serde(default)]
    pub generation: u32,
    /// SID the member carried before this bind (CAS token). `None` for a first bind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_subagent_id: Option<String>,
}

/// Durable record of a launch order that *may* produce a bind callback (t28/B1).
///
/// The core issues `SpawnMember`/`WakeMember{assign}` and must later accept the callback
/// that reports the new SID. Without this registry any caller could invent a fresh
/// `directiveId` (or omit it) and rotate the live SID of a run it does not own. Each order
/// therefore records the tuple it authorizes plus the SID the member had at issue time,
/// which the callback must echo as a compare-and-swap token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BindOrder {
    pub directive_id: String,
    /// `spawn_member` or `wake_member`.
    pub kind: String,
    pub member: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    /// SID the member carried when the order was issued (`None` for a first spawn).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_subagent_id: Option<String>,
    pub issued_at: u64,
}

/// Durable record of a continuation already applied to one task attempt (`t44`).
///
/// Lives outside `bind_orders` on purpose: that map is a bounded history and an applied
/// continuation stops counting as pending once it produces a bind, so under pressure from
/// other members' emissions it used to disappear and a second exit of the same attempt
/// started a third turn (T36 regression). The ledger is pruned by attempt lifetime, not by
/// emission count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContinuationRecord {
    pub directive_id: String,
    pub member: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// SID observed when the continuation was emitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    /// Turns already granted to this attempt (1 = the original launch).
    #[serde(default)]
    pub emitted: u32,
    /// No further continuation may be issued for this attempt.
    #[serde(default)]
    pub exhausted: bool,
    pub updated_at: u64,
}

impl ContinuationRecord {
    /// Recompose the key `task_id|attempt_id` used in [`TeamState::continuations`].
    pub fn key(task_id: &str, attempt_id: &str) -> String {
        format!("{task_id}|{attempt_id}")
    }
}

/// Receipt for an exit of one specific binding generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalEvidence {
    #[serde(flatten)]
    pub binding: BindEvidence,
    pub spawn_error: String,
    pub closed_at: u64,
}

/// Full durable team record persisted to `<workspace>/.agent-teams/<teamId>/team.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamState {
    pub name: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<TeamProfileSnapshot>,
    pub captain_session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub captain_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub captain_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub captain_reasoning_effort: Option<String>,
    pub created_at: u64,
    #[serde(default)]
    pub members: Vec<TeamMember>,
    #[serde(default)]
    pub tasks: Vec<TeamTask>,
    #[serde(default)]
    pub task_seq: u32,
    /// Durable run registry: `task_id -> run_id` (UUID v4 issued at claim time).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub runs: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<TeamPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_review_state: Option<PlanReviewState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub halted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub halted_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub halt_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_policy: Option<ReviewPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub escalated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captain_host: Option<String>,
    /// Durable bind proofs, one per accepted launch callback (t24/B1). Old `team.json` files
    /// deserialize with an empty list and re-serialize without the key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bind_evidence: Vec<BindEvidence>,
    /// Confirmed exits, separate from launch proofs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terminal_evidence: Vec<TerminalEvidence>,
    /// Destination by task; the active attempt still owns the work.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_handoffs: BTreeMap<String, String>,
    /// Launch orders that may still produce a bind callback, keyed by `directive_id`
    /// (t28/B1). A callback naming an id absent here never mutates member state.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bind_orders: BTreeMap<String, BindOrder>,
    /// Effects persisted with the mutation that produced them but not yet confirmed queued
    /// (`t44/REVOCATION-OUTBOX`). Recovery re-emits them with their original ids, even while
    /// the team is halted, so a failed enqueue cannot strand a live child.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effect_outbox: Vec<EngineDirective>,
    /// Applied continuations per task attempt, outside the prunable bind-order history
    /// (`t44/CONTINUATION-EXHAUSTION`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub continuations: BTreeMap<String, ContinuationRecord>,
}

impl TeamState {
    pub fn effective_phase(&self) -> TeamPhase {
        self.phase.unwrap_or(TeamPhase::Running)
    }

    pub fn is_halted(&self) -> bool {
        self.halted.unwrap_or(false)
    }

    pub fn is_staged(&self) -> bool {
        self.effective_phase() == TeamPhase::Staged
    }

    pub fn find_member(&self, name: &str) -> Option<&TeamMember> {
        self.members.iter().find(|m| m.name == name)
    }

    pub fn find_member_mut(&mut self, name: &str) -> Option<&mut TeamMember> {
        self.members.iter_mut().find(|m| m.name == name)
    }

    pub fn find_task(&self, id: &str) -> Option<&TeamTask> {
        self.tasks.iter().find(|t| t.id == id)
    }

    pub fn find_task_mut(&mut self, id: &str) -> Option<&mut TeamTask> {
        self.tasks.iter_mut().find(|t| t.id == id)
    }

    /// Record the execution identity of one attempt (durable registry + task mirror).
    pub fn set_run(&mut self, task_id: &str, run_id: &str) {
        self.runs.insert(task_id.to_string(), run_id.to_string());
        if let Some(task) = self.find_task_mut(task_id) {
            task.run_id = Some(run_id.to_string());
        }
    }

    /// Persist the launch orders carried by `directives` so a later bind callback can be
    /// checked against an order this daemon really issued (t28/B1).
    pub fn note_bind_orders(&mut self, directives: &[EngineDirective]) {
        for directive in directives {
            let order = match directive {
                EngineDirective::SpawnMember {
                    directive_id,
                    member_name,
                    task_id,
                    attempt_id,
                    run_id,
                    ..
                } => BindOrder {
                    directive_id: directive_id.clone(),
                    kind: "spawn_member".to_string(),
                    member: member_name.clone(),
                    run_id: run_id.clone(),
                    task_id: task_id.clone(),
                    attempt_id: attempt_id.clone(),
                    previous_subagent_id: None,
                    issued_at: now_ms(),
                },
                EngineDirective::WakeMember {
                    directive_id,
                    member_name,
                    subagent_id,
                    task_id,
                    attempt_id,
                    run_id,
                    delivery,
                    ..
                } if matches!(delivery, Delivery::Assign) => BindOrder {
                    directive_id: directive_id.clone(),
                    kind: "wake_member".to_string(),
                    member: member_name.clone(),
                    run_id: run_id.clone(),
                    task_id: task_id.clone(),
                    attempt_id: attempt_id.clone(),
                    previous_subagent_id: (!subagent_id.trim().is_empty())
                        .then(|| subagent_id.clone()),
                    issued_at: now_ms(),
                },
                _ => continue,
            };
            if order.directive_id.trim().is_empty() {
                continue;
            }
            self.bind_orders.insert(order.directive_id.clone(), order);
        }
        // t40/BIND-PROOF-EVICTION: only reconciled orders are prunable. An order that can
        // still produce a bind callback for a member awaiting it (active task, pending
        // handoff, or a member with no live binding yet) is live authority for a CAS/terminal
        // decision and must survive pressure from other members' emissions. The cap is
        // therefore soft: it bounds history, never pending authority.
        if self.bind_orders.len() > MAX_BIND_ORDERS {
            let pending: Vec<String> = self
                .bind_orders
                .values()
                .filter(|o| self.bind_order_is_pending(o))
                .map(|o| o.directive_id.clone())
                .collect();
            let excess = self
                .bind_orders
                .len()
                .saturating_sub(MAX_BIND_ORDERS)
                .min(self.bind_orders.len().saturating_sub(pending.len()));
            if excess > 0 {
                let mut oldest: Vec<(u64, String)> = self
                    .bind_orders
                    .values()
                    .filter(|o| !pending.contains(&o.directive_id))
                    .map(|o| (o.issued_at, o.directive_id.clone()))
                    .collect();
                oldest.sort();
                for (_, id) in oldest.into_iter().take(excess) {
                    self.bind_orders.remove(&id);
                }
            }
        }
    }

    /// Whether a launch order can still legitimately answer a bind callback (t40).
    pub fn bind_order_is_pending(&self, order: &BindOrder) -> bool {
        if self
            .bind_evidence
            .iter()
            .any(|e| e.directive_id.as_deref() == Some(order.directive_id.as_str()))
        {
            return false;
        }
        let Some(member) = self.find_member(&order.member) else {
            return false;
        };
        if member.status == MemberStatus::Removed {
            return false;
        }
        if let Some(task_id) = order.task_id.as_deref() {
            if let Some(task) = self.find_task(task_id) {
                return task.assignee.as_deref() == Some(order.member.as_str())
                    && task.status.is_active();
            }
        }
        // Taskless spawn or a task already released: the order is pending while the member
        // has not bound a live SID and no later order superseded it.
        member.id.is_empty()
    }

    /// Reconstruct pending cancellation orders after a restart or a late initial bind.
    pub fn handoff_cancellations(&self) -> Vec<EngineDirective> {
        self.tasks
            .iter()
            .filter(|t| {
                t.status.is_active()
                    && t.reassigning.unwrap_or(false)
                    && self.pending_handoffs.contains_key(&t.id)
            })
            .filter_map(|t| {
                let m = self.find_member(t.assignee.as_deref()?)?;
                let proof = self
                    .bind_evidence
                    .iter()
                    .rev()
                    .find(|e| e.member == m.name)?;
                if m.id.is_empty()
                    || m.id != proof.subagent_id
                    || proof.generation != m.bind_generation
                    || proof.task_id.as_ref() != Some(&t.id)
                    || proof.attempt_id != t.attempt_id
                    || proof.run_id != t.run_id
                {
                    return None;
                }
                Some(EngineDirective::CancelMember {
                    directive_id: t.handoff_id.clone()?,
                    team_id: self.id.clone(),
                    captain_session_id: self.captain_session_id.clone(),
                    member_name: m.name.clone(),
                    subagent_id: m.id.clone(),
                    reason: format!("task {} reassigned", t.id),
                })
            })
            .collect()
    }

    /// Current run of a task, if any.
    pub fn run_of(&self, task_id: &str) -> Option<&str> {
        self.runs.get(task_id).map(String::as_str)
    }

    /// Continuation already applied to one attempt, if any (`t44/CONTINUATION-EXHAUSTION`).
    pub fn continuation_for(&self, task_id: &str, attempt_id: &str) -> Option<&ContinuationRecord> {
        self.continuations
            .get(&ContinuationRecord::key(task_id, attempt_id))
    }

    /// Persist that a continuation was granted to an attempt. `emitted` counts turns already
    /// granted including the original launch, so the first continuation records `2`.
    pub fn record_continuation(
        &mut self,
        task_id: &str,
        attempt_id: &str,
        member: &str,
        directive_id: &str,
        run_id: Option<&str>,
        subagent_id: Option<&str>,
        emitted: u32,
    ) {
        let key = ContinuationRecord::key(task_id, attempt_id);
        self.continuations.insert(
            key,
            ContinuationRecord {
                directive_id: directive_id.to_string(),
                member: member.to_string(),
                run_id: run_id.map(ToString::to_string),
                subagent_id: subagent_id.map(ToString::to_string),
                emitted,
                exhausted: false,
                updated_at: now_ms(),
            },
        );
        self.prune_continuations();
    }

    /// Mark an attempt as having used every allowed turn; no further continuation is issued.
    pub fn mark_continuation_exhausted(&mut self, task_id: &str, attempt_id: &str) {
        if let Some(record) = self
            .continuations
            .get_mut(&ContinuationRecord::key(task_id, attempt_id))
        {
            record.exhausted = true;
            record.updated_at = now_ms();
        }
    }

    /// Drop continuation records whose attempt is no longer live.
    ///
    /// Exhaustion only has to outlive the attempt it protects: once the task closes, changes
    /// attempt or is reassigned, a new exit legitimately belongs to a new execution.
    pub fn prune_continuations(&mut self) {
        let tasks = &self.tasks;
        self.continuations.retain(|key, record| {
            let Some((task_id, attempt_id)) = key.split_once('|') else {
                return false;
            };
            tasks.iter().any(|t| {
                t.id == task_id
                    && t.status.is_active()
                    && t.assignee.as_deref() == Some(record.member.as_str())
                    && t.attempt_id.as_deref() == Some(attempt_id)
                    && t.run_id.as_deref() == record.run_id.as_deref()
            })
        });
        // t48/CONTINUATION-EXHAUSTION: the cap never evicts a live record. `retain` above
        // already drops every record whose attempt closed; whatever survives is current
        // authority for a second exit, and pruning it by count would let a third launch
        // slip through (or lose the exhausted flag) exactly under pressure from another
        // member. The collection is therefore bounded by live attempts, not by emissions.
        debug_assert!(
            self.continuations.len() <= self.tasks.len().max(MAX_CONTINUATIONS * 4),
            "continuation records must be bounded by live tasks, got {} for {} tasks",
            self.continuations.len(),
            self.tasks.len()
        );
    }

    /// Effects that were persisted with their mutation but not confirmed queued yet.
    pub fn pending_effects(&self) -> &[EngineDirective] {
        &self.effect_outbox
    }

    /// Persist one effect in the durable outbox (t50).
    ///
    /// Returns `true` when the outbox changed. Ids are stable per execution/lease, so a
    /// repeated mutation (a retried `halt`, a replayed recovery pass) does not duplicate the
    /// effect: one identity, one entry, one order.
    pub fn record_effect(&mut self, directive: &EngineDirective) -> bool {
        let id = directive.directive_id();
        if id.is_empty() || self.effect_outbox.iter().any(|d| d.directive_id() == id) {
            return false;
        }
        self.effect_outbox.push(directive.clone());
        true
    }

    /// Tasks an outbox assign/launch already reserves: recovery must not mint a second order
    /// for them while the original one is still unconfirmed (`t50/REVOCATION-OUTBOX`).
    #[must_use]
    pub fn outbox_reserved_tasks(&self) -> std::collections::HashSet<String> {
        self.effect_outbox
            .iter()
            .filter_map(|d| match d {
                EngineDirective::SpawnMember { task_id, .. }
                | EngineDirective::WakeMember { task_id, .. } => task_id.clone(),
                EngineDirective::CancelMember { .. } | EngineDirective::WakeCaptain { .. } => None,
            })
            .collect()
    }

    pub fn active_members_count(&self) -> usize {
        self.members
            .iter()
            .filter(|m| m.status != MemberStatus::Removed)
            .count()
    }
}

/// Runtime directive emitted by the Rust core for the Hermes Python plugin shim
/// to execute against native `ctx.subagent_lifecycle` / `delegate_task` / `inject_message`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EngineDirective {
    /// Spawn a new durable Hermes subagent for a team member (carrying its first claimed task if ready).
    SpawnMember {
        /// Stable id of this effect (persisted with the queued directive, reused on redelivery).
        #[serde(default)]
        directive_id: String,
        team_id: String,
        captain_session_id: String,
        member_name: String,
        role: String,
        provider: Option<String>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        execution_prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role_template_id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skills: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route_explicit: Option<RouteProvenance>,
        tool_filter: Option<MemberToolFilter>,
        task_id: Option<String>,
        attempt_id: Option<String>,
        #[serde(default)]
        run_id: Option<String>,
        initial_prompt: String,
    },
    /// Send a follow-up turn to an existing member subagent (new task or mailbox message).
    WakeMember {
        #[serde(default)]
        directive_id: String,
        team_id: String,
        captain_session_id: String,
        member_name: String,
        role: String,
        provider: Option<String>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        execution_prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role_template_id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skills: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route_explicit: Option<RouteProvenance>,
        tool_filter: Option<MemberToolFilter>,
        subagent_id: String,
        task_id: Option<String>,
        attempt_id: Option<String>,
        #[serde(default)]
        run_id: Option<String>,
        /// Explicit delivery decision: `mail` (absent = mail) or `assign` (scheduler only).
        #[serde(default)]
        delivery: Delivery,
        message: String,
    },
    /// Cancel/interrupt a running member subagent (reassignment, removal, halt, or archive).
    CancelMember {
        #[serde(default)]
        directive_id: String,
        team_id: String,
        captain_session_id: String,
        member_name: String,
        subagent_id: String,
        reason: String,
    },
    /// Wake the captain session with a control message (approval, report, halt, feedback).
    WakeCaptain {
        #[serde(default)]
        directive_id: String,
        team_id: String,
        captain_session_id: String,
        message: String,
    },
}

impl EngineDirective {
    /// Team this directive belongs to.
    pub fn team_id(&self) -> &str {
        match self {
            Self::SpawnMember { team_id, .. }
            | Self::WakeMember { team_id, .. }
            | Self::CancelMember { team_id, .. }
            | Self::WakeCaptain { team_id, .. } => team_id.as_str(),
        }
    }

    /// Stable effect identifier (empty on legacy documents that predate it).
    pub fn directive_id(&self) -> &str {
        match self {
            Self::SpawnMember { directive_id, .. }
            | Self::WakeMember { directive_id, .. }
            | Self::CancelMember { directive_id, .. }
            | Self::WakeCaptain { directive_id, .. } => directive_id.as_str(),
        }
    }

    /// Attach an id only when the directive does not carry one yet (never regenerates a persisted id).
    pub fn ensure_directive_id(&mut self, id: String) {
        let slot = match self {
            Self::SpawnMember { directive_id, .. }
            | Self::WakeMember { directive_id, .. }
            | Self::CancelMember { directive_id, .. }
            | Self::WakeCaptain { directive_id, .. } => directive_id,
        };
        if slot.is_empty() {
            *slot = id;
        }
    }
}
