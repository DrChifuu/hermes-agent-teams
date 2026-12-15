use crate::dag::{direct_unlocks, unsatisfied_dependencies, validate_dependencies};
use crate::error::{Result, TeamsError};
use crate::mailbox::{discard_for_attempt, send_message, SendMessageOptions};
use crate::policies::TeamsConfig;
use crate::quality_gates::{
    maybe_spawn_repair_loop, snapshot_artifacts, validate_quality_transition,
    validate_task_creation_contract, QualityUpdateCheck,
};
use crate::scheduler::{claim_task, schedule_ready_tasks};
use crate::scopes::{
    conflicting_active_tasks, normalize_optional_write_scopes, normalize_write_scopes,
    validate_objective, validate_scopes_under_workspace,
};
use crate::store::TeamStore;
use crate::types::{
    gen_token, new_directive_id, now_ms, sanitize_id, AcceptanceResult, CommandResult, Delivery, EngineDirective, MemberStatus, PlanReviewState, ReviewFinding, ReviewPolicy, ReviewVerdict, TaskKind, TaskPlanningMode, TaskRevision, TaskStatus, TeamMember, TeamMessage, TeamPhase, TeamProfileSnapshot, TeamState, TeamTask, RouteProvenance,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Bounded history of accepted bind proofs per team (t24/B1). Only reconciled proofs age
/// out; proofs that still back a live execution, a pending handoff or a late terminal are
/// never discarded (t40/BIND-PROOF-EVICTION).
const MAX_BIND_EVIDENCE: usize = 64;

/// Drop only *reconciled* bind proofs when a team accumulates more than the history cap.
///
/// Live authority is happily allowed to exceed the cap: a proof is required to cancel an
/// owner for a handoff (`handoff_cancellations`), to confirm its terminal
/// (`confirm_terminal`) and to wake it for recovery, so evicting it would strand the
/// execution behind a member that can no longer be observed.
pub(super) fn prune_bind_evidence(team: &mut TeamState) {
    if team.bind_evidence.len() <= MAX_BIND_EVIDENCE {
        return;
    }
    let latest_per_member: Vec<usize> = team
        .members
        .iter()
        // A removed member no longer executes anything: keeping its last proof only makes
        // the soft cap drift upwards (t44/BIND-RETENTION).
        .filter(|m| m.status != MemberStatus::Removed)
        .filter_map(|m| team.bind_evidence.iter().rposition(|e| e.member == m.name))
        .collect();
    let mut keep = vec![false; team.bind_evidence.len()];
    for (i, e) in team.bind_evidence.iter().enumerate() {
        keep[i] = latest_per_member.contains(&i)
            // Current binding of a member (SID + generation), even while Idle/revoked.
            // A Removed member is excluded here too (t48/BIND-RETENTION): it keeps its last
            // SID but no longer executes anything, so that stale proof must not pin history
            // above the cap.
            || team.members.iter().any(|m| {
                m.status != MemberStatus::Removed
                    && m.name == e.member
                    && m.bind_generation == e.generation
                    && (m.id == e.subagent_id
                        || (m.id.is_empty()
                            && m.revoked_subagent_id.as_deref() == Some(e.subagent_id.as_str())))
            })
            // Execution still owned by a task: needed for handoff cancel and terminal CAS.
            || team.tasks.iter().any(|t| {
                t.assignee.as_deref() == Some(e.member.as_str())
                    && t.status.is_active()
                    && (e.task_id.is_none()
                        || (e.task_id.as_ref() == Some(&t.id)
                            && e.attempt_id == t.attempt_id
                            && e.run_id == t.run_id))
            });
    }
    let mut excess = team.bind_evidence.len().saturating_sub(MAX_BIND_EVIDENCE);
    let mut seen = 0usize;
    // `retain` visits in order, so the predicate sees the *original* index and removing one
    // element never shifts the marks of the rest (the old `remove(index)` loop did).
    team.bind_evidence.retain(|_| {
        let original = seen;
        seen += 1;
        if excess > 0 && !keep.get(original).copied().unwrap_or(false) {
            excess -= 1;
            false
        } else {
            true
        }
    });
}

/// Standard result envelope returned by all 14 Agent Teams operations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationOutput {
    pub team: TeamState,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directives: Vec<EngineDirective>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Inline member row when creating or editing a staged plan.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanMemberInput {
    pub name: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub execution_prompt: Option<String>,
    #[serde(default)]
    pub role_template_id: Option<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub tool_policy: Option<String>,
}

/// Inline task row when creating or editing a staged plan.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanTaskInput {
    #[serde(default)]
    pub id: Option<String>,
    pub subject: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub assignee: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub kind: Option<TaskKind>,
    #[serde(default)]
    pub objective: Option<String>,
    #[serde(default)]
    pub in_scope: Option<Vec<String>>,
    /// Concrete workspace-relative write paths carried from plan -> draft -> edit_plan.
    #[serde(default)]
    pub write_scopes: Option<Vec<String>>,
    #[serde(default)]
    pub out_of_scope: Option<Vec<String>>,
    #[serde(default)]
    pub acceptance: Option<Vec<String>>,
    #[serde(default)]
    pub verify: Option<Vec<String>>,
    #[serde(default)]
    pub reviewed_task_id: Option<String>,
    #[serde(default)]
    pub coverage_of: Option<Vec<String>>,
}

/// Input for `agent_teams_create`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTeamInput {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub captain_session_id: String,
    #[serde(default)]
    pub profile: Option<String>,
    /// `"manual"` (default, staged plan for human review) or `"automatic"`.
    #[serde(default)]
    pub approval: Option<String>,
    #[serde(default)]
    pub members: Vec<PlanMemberInput>,
    #[serde(default)]
    pub tasks: Vec<PlanTaskInput>,
    #[serde(default)]
    pub review_policy: Option<ReviewPolicy>,
    #[serde(default)]
    pub captain_provider: Option<String>,
    #[serde(default)]
    pub captain_model: Option<String>,
    #[serde(default)]
    pub captain_reasoning_effort: Option<String>,
    #[serde(default)]
    pub captain_host: Option<String>,
}

/// Input for `agent_teams_edit_plan`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditPlanInput {
    pub team_id: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub members: Option<Vec<PlanMemberInput>>,
    #[serde(default)]
    pub tasks: Option<Vec<PlanTaskInput>>,
    #[serde(default)]
    pub captain_provider: Option<String>,
    #[serde(default)]
    pub captain_model: Option<String>,
    #[serde(default)]
    pub captain_reasoning_effort: Option<String>,
    #[serde(default)]
    pub captain_host: Option<String>,
}

/// Input for `agent_teams_add_member`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddMemberInput {
    pub team_id: String,
    pub name: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub execution_prompt: Option<String>,
    #[serde(default)]
    pub role_template_id: Option<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub tool_policy: Option<String>,
    #[serde(default)]
    pub captain_provider: Option<String>,
    #[serde(default)]
    pub captain_model: Option<String>,
    #[serde(default)]
    pub captain_reasoning_effort: Option<String>,
    #[serde(default)]
    pub captain_host: Option<String>,
}

/// Input for updating an existing team member in-place (model, provider, reasoning effort, role, policy).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMemberInput {
    pub team_id: String,
    pub name: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub execution_prompt: Option<String>,
    #[serde(default)]
    pub role_template_id: Option<String>,
    #[serde(default)]
    pub skills: Option<Vec<String>>,
    #[serde(default)]
    pub tool_policy: Option<String>,
}

/// Input for `agent_teams_create_task`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTaskInput {
    pub team_id: String,
    pub subject: String,
    /// Concrete workspace-relative write paths (optional; `None` = not declared).
    #[serde(default)]
    pub write_scopes: Option<Vec<String>>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub assignee: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub kind: Option<TaskKind>,
    #[serde(default)]
    pub objective: Option<String>,
    #[serde(default)]
    pub in_scope: Option<Vec<String>>,
    #[serde(default)]
    pub out_of_scope: Option<Vec<String>>,
    #[serde(default)]
    pub acceptance: Option<Vec<String>>,
    #[serde(default)]
    pub verify: Option<Vec<String>>,
    #[serde(default)]
    pub deliverables: Option<Vec<String>>,
    #[serde(default)]
    pub non_goals: Option<Vec<String>>,
    #[serde(default)]
    pub reviewed_task_id: Option<String>,
    #[serde(default)]
    pub coverage_of: Option<Vec<String>>,
    #[serde(default)]
    pub resume: Option<bool>,
    #[serde(default)]
    pub resume_reason: Option<String>,
}

/// Input for `agent_teams_update_task`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTaskInput {
    pub team_id: String,
    pub task_id: String,
    pub actor: String,
    #[serde(default)]
    pub attempt_id: Option<String>,
    pub status: TaskStatus,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub verdict: Option<ReviewVerdict>,
    #[serde(default)]
    pub findings: Option<Vec<ReviewFinding>>,
    #[serde(default)]
    pub changed_paths: Option<Vec<String>>,
    #[serde(default)]
    pub acceptance_results: Option<Vec<AcceptanceResult>>,
    #[serde(default)]
    pub commands_run: Option<Vec<CommandResult>>,
}

/// Input for `agent_teams_amend_task` (captain-only quality contract amendment).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AmendTaskInput {
    pub team_id: String,
    pub task_id: String,
    pub reason: String,
    /// Concrete workspace-relative write paths (optional; `None` = leave unchanged).
    #[serde(default)]
    pub write_scopes: Option<Vec<String>>,
    #[serde(default)]
    pub objective: Option<String>,
    #[serde(default)]
    pub acceptance: Option<Vec<String>>,
    #[serde(default)]
    pub verify: Option<Vec<String>>,
    #[serde(default)]
    pub in_scope: Option<Vec<String>>,
    #[serde(default)]
    pub out_of_scope: Option<Vec<String>>,
}

/// Input for `agent_teams_reassign_task`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReassignTaskInput {
    pub team_id: String,
    pub task_id: String,
    pub assignee: String,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Input for `agent_teams_send_message`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageInput {
    pub team_id: String,
    pub from: String,
    pub to: String,
    pub content: String,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub attempt_id: Option<String>,
}

/// Stateless operations facade backed by `TeamStore` + `TeamsConfig`.
#[derive(Debug, Clone)]
pub struct TeamEngine {
    store: TeamStore,
    config: TeamsConfig,
}

impl TeamEngine {
    pub fn new(store: TeamStore, config: TeamsConfig) -> Self {
        Self { store, config }
    }

    pub fn store(&self) -> &TeamStore {
        &self.store
    }

    pub fn config(&self) -> &TeamsConfig {
        &self.config
    }

    /// Persist a mutation together with every effect it produced (t50).
    ///
    /// The outbox entry is written **in the same `team.json`** as the state change, before any
    /// queue write. That is what makes a failed enqueue recoverable: the effect exists on disk
    /// with a stable id, so `/recover` re-emits exactly it (dedup by id) instead of guessing a
    /// new order from task state — which used to be impossible once the member kept a SID from
    /// an earlier execution (t49/HANDOFF-PREVIOUS-SID) or once the team was halted
    /// (t49/REVOCATION-OUTBOX).
    fn save_with_effects(
        &self,
        team: &mut TeamState,
        directives: &[EngineDirective],
    ) -> Result<()> {
        for directive in directives {
            team.record_effect(directive);
        }
        self.store.save_team(team)
    }

    /// Reject declared scopes that resolve outside the workspace through a link (t21/SCOPES).
    fn validate_team_scopes(&self, team: &TeamState) -> Result<()> {
        if let Some(ws) = self.store.workspace_root() {
            for task in &team.tasks {
                if let Some(scopes) = task.write_scopes.as_deref() {
                    validate_scopes_under_workspace(ws, scopes)?;
                }
            }
        }
        Ok(())
    }

    /// 1. `agent_teams_create`: create a staged (default) or running team for a captain session.
    pub fn create_team(&self, input: CreateTeamInput) -> Result<OperationOutput> {
        let name = input.name.trim();
        let captain = input.captain_session_id.trim();
        if name.is_empty() || captain.is_empty() {
            return Err(TeamsError::InvalidInput(
                "name and captainSessionId are required".to_string(),
            ));
        }

        if let Some(existing) = self.store.find_by_captain(captain)? {
            return Err(TeamsError::CaptainAlreadyHasTeam {
                session_id: captain.to_string(),
                team_id: existing.id,
            });
        }

        let team_id = sanitize_id(name);
        if self.store.team_file(&team_id).is_file() {
            return Err(TeamsError::TeamAlreadyExists(team_id));
        }

        let automatic = input.approval.as_deref() == Some("automatic");
        let now = now_ms();

        let mut profile_snapshot = None;
        let mut seed_members = input.members;
        let mut seed_tasks = input.tasks;
        let mut review_policy = input.review_policy;

        if let Some(profile_name) = input
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let prof = self.config.profiles.get(profile_name).ok_or_else(|| {
                TeamsError::InvalidInput(format!("unknown team profile '{profile_name}'"))
            })?;
            profile_snapshot = Some(TeamProfileSnapshot {
                name: profile_name.to_string(),
                description: prof.description.clone(),
                protocol: prof.protocol.clone(),
                execution_prompt: prof.execution_prompt.clone(),
                fallback: prof.fallback.clone(),
                task_planning: prof.task_planning,
                review_policy: prof.review_policy.clone(),
            });
            if review_policy.is_none() {
                review_policy.clone_from(&prof.review_policy);
            }
            if seed_members.is_empty() {
                for m in &prof.members {
                    seed_members.push(PlanMemberInput {
                        name: m.name.clone(),
                        role: m.role.clone(),
                        provider: m.provider.clone(),
                        model: m.model.clone(),
                        reasoning_effort: m.reasoning_effort.clone(),
                        execution_prompt: m.execution_prompt.clone(),
                        role_template_id: m.role_template_id.clone(),
                        skills: m.skills.clone(),
                        tool_policy: m.tool_policy.clone(),
                    });
                }
            }
            let is_seed_mode =
                prof.task_planning.unwrap_or(TaskPlanningMode::Seed) == TaskPlanningMode::Seed;
            if is_seed_mode && seed_tasks.is_empty() {
                for t in &prof.tasks {
                    seed_tasks.push(PlanTaskInput {
                        id: Some(t.id.clone()),
                        subject: t.subject.clone(),
                        description: t.description.clone(),
                        assignee: t.assignee.clone(),
                        dependencies: t.dependencies.clone(),
                        kind: t.kind,
                        objective: t.objective.clone(),
                        in_scope: t.in_scope.clone(),
                        write_scopes: None,
                        out_of_scope: t.out_of_scope.clone(),
                        acceptance: t.acceptance.clone(),
                        verify: t.verify.clone(),
                        reviewed_task_id: None,
                        coverage_of: None,
                    });
                }
            }
        }

        let mut team = TeamState {
            name: name.to_string(),
            id: team_id,
            description: input.description,
            profile: profile_snapshot,
            captain_session_id: captain.to_string(),
            captain_provider: input.captain_provider.clone(),
            captain_model: input.captain_model.clone(),
            captain_reasoning_effort: input.captain_reasoning_effort.clone(),
            created_at: now,
            members: Vec::new(),
            tasks: Vec::new(),
            task_seq: 0,
            runs: BTreeMap::new(),
            phase: Some(if automatic {
                TeamPhase::Running
            } else {
                TeamPhase::Staged
            }),
            plan_review_state: if automatic {
                None
            } else {
                Some(PlanReviewState::AwaitingReview)
            },
            approved_at: if automatic { Some(now) } else { None },
            halted: None,
            halted_at: None,
            halt_reason: None,
            review_policy,
            escalated: None,
            resolution: None,
            updated_at: Some(now),
            captain_host: input
                .captain_host
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
            bind_evidence: Vec::new(),
            terminal_evidence: Vec::new(),
            pending_handoffs: BTreeMap::new(),
            bind_orders: BTreeMap::new(),
            effect_outbox: Vec::new(),
            continuations: BTreeMap::new(),
        };

        self.apply_plan_members(
            &mut team,
            seed_members,
            input.captain_provider.as_deref(),
            input.captain_model.as_deref(),
            input.captain_reasoning_effort.as_deref(),
        )?;
        Self::apply_plan_tasks(&mut team, seed_tasks)?;
        self.validate_team_scopes(&team)?;

        let mut directives = Vec::new();
        if automatic {
            if team.tasks.is_empty() {
                directives.extend(build_spawn_directives(&mut team));
            } else {
                let sched = schedule_ready_tasks(&mut team);
                directives.extend(sched.directives);
            }
        }

        self.save_with_effects(&mut team, &directives)?;

        let summary = if automatic {
            format!(
                "Team '{}' ({}) created and running with {} members and {} tasks.",
                team.name,
                team.id,
                team.members.len(),
                team.tasks.len()
            )
        } else {
            format!(
                "Staged team plan '{}' ({}) created with {} members and {} tasks. Awaiting Approve & Run.",
                team.name,
                team.id,
                team.members.len(),
                team.tasks.len()
            )
        };

        Ok(OperationOutput {
            team,
            summary,
            directives,
            extra: BTreeMap::new(),
        })
    }

    /// 2. `agent_teams_edit_plan`: atomically edit a staged plan without creating a new team.
    pub fn edit_plan(&self, input: EditPlanInput) -> Result<OperationOutput> {
        let mut team = self.store.load_team(&input.team_id)?;
        if !team.is_staged() {
            return Err(TeamsError::InvalidInput(format!(
                "team '{}' is already running; edit_plan is only valid while staged",
                team.id
            )));
        }

        if let Some(desc) = input.description {
            team.description = Some(desc);
        }
        if team.captain_provider.is_none() {
            if let Some(ref cp) = input.captain_provider {
                if !cp.trim().is_empty() {
                    team.captain_provider = Some(cp.clone());
                }
            }
        }
        if team.captain_model.is_none() {
            if let Some(ref cm) = input.captain_model {
                if !cm.trim().is_empty() {
                    team.captain_model = Some(cm.clone());
                }
            }
        }
        if team.captain_reasoning_effort.is_none() {
            if let Some(ref ce) = input.captain_reasoning_effort {
                if !ce.trim().is_empty() {
                    team.captain_reasoning_effort = Some(ce.clone());
                }
            }
        }
        if let Some(mut members) = input.members {
            let prev_prompts: BTreeMap<String, String> = team
                .members
                .iter()
                .filter_map(|m| {
                    m.execution_prompt
                        .as_ref()
                        .map(|ep| (m.name.clone(), ep.clone()))
                })
                .collect();
            for m in &mut members {
                if m.execution_prompt.is_none() {
                    if let Some(ep) = prev_prompts.get(m.name.trim()) {
                        m.execution_prompt = Some(ep.clone());
                    }
                }
            }
            team.members.clear();
            let eff_provider = input
                .captain_provider
                .as_deref()
                .or(team.captain_provider.as_deref());
            let eff_model = input
                .captain_model
                .as_deref()
                .or(team.captain_model.as_deref());
            let eff_effort = input
                .captain_reasoning_effort
                .as_deref()
                .or(team.captain_reasoning_effort.as_deref());
            let eff_provider_owned = eff_provider.map(ToString::to_string);
            let eff_model_owned = eff_model.map(ToString::to_string);
            let eff_effort_owned = eff_effort.map(ToString::to_string);
            self.apply_plan_members(
                &mut team,
                members,
                eff_provider_owned.as_deref(),
                eff_model_owned.as_deref(),
                eff_effort_owned.as_deref(),
            )?;
        }
        if let Some(mut tasks) = input.tasks {
            let prev_tasks: BTreeMap<String, TeamTask> = team
                .tasks
                .iter()
                .map(|t| (t.id.clone(), t.clone()))
                .collect();
            for row in &mut tasks {
                if let Some(prev) = row
                    .id
                    .as_deref()
                    .map(str::trim)
                    .and_then(|id| prev_tasks.get(id))
                {
                    if row.description.is_none() {
                        row.description = prev.description.clone();
                    }
                    if row.objective.is_none() {
                        row.objective = prev.objective.clone();
                    }
                    if row.in_scope.is_none() {
                        row.in_scope = prev.in_scope.clone();
                    }
                    if row.out_of_scope.is_none() {
                        row.out_of_scope = prev.out_of_scope.clone();
                    }
                    if row.acceptance.is_none() {
                        row.acceptance = prev.acceptance.clone();
                    }
                    if row.verify.is_none() {
                        row.verify = prev.verify.clone();
                    }
                    if row.reviewed_task_id.is_none() {
                        row.reviewed_task_id = prev.reviewed_task_id.clone();
                    }
                    if row.coverage_of.is_none() {
                        row.coverage_of = prev.coverage_of.clone();
                    }
                }
            }
            team.tasks.clear();
            team.task_seq = 0;
            Self::apply_plan_tasks(&mut team, tasks)?;
            self.validate_team_scopes(&team)?;
        }
        team.plan_review_state = Some(PlanReviewState::AwaitingReview);
        self.store.save_team(&team)?;

        Ok(OperationOutput {
            summary: format!(
                "Updated staged plan '{}' ({} members, {} tasks).",
                team.id,
                team.members.len(),
                team.tasks.len()
            ),
            team,
            directives: Vec::new(),
            extra: BTreeMap::new(),
        })
    }

    /// Mark a staged plan as waiting for user chat feedback ("Return to chat to revise").
    pub fn request_plan_feedback(&self, team_id: &str) -> Result<OperationOutput> {
        let mut team = self.store.load_team(team_id)?;
        if !team.is_staged() {
            return Err(TeamsError::InvalidInput(format!(
                "team '{team_id}' is not staged"
            )));
        }
        team.plan_review_state = Some(PlanReviewState::AwaitingFeedback);
        self.store.save_team(&team)?;

        let directives = vec![EngineDirective::WakeCaptain {
            directive_id: new_directive_id(),
            team_id: team.id.clone(),
            captain_session_id: team.captain_session_id.clone(),
            message: format!(
                "User returned to chat to revise staged team plan '{}'. Ask concisely what they want to change, then update this same draft via agent_teams_edit_plan.",
                team.name
            ),
        }];

        Ok(OperationOutput {
            summary: format!("Plan '{}' marked awaiting_feedback.", team.id),
            team,
            directives,
            extra: BTreeMap::new(),
        })
    }

    /// 3. `agent_teams_approve`: Approve & Run a staged plan, spawning all members and waking captain.
    pub fn approve_team(&self, team_id: &str) -> Result<OperationOutput> {
        let mut team = self.store.load_team(team_id)?;
        if !team.is_staged() {
            return Err(TeamsError::InvalidInput(format!(
                "team '{team_id}' is already approved and running"
            )));
        }

        let now = now_ms();
        team.phase = Some(TeamPhase::Running);
        team.plan_review_state = None;
        team.approved_at = Some(now);

        // Claim ready tasks immediately so members spawn directly with their first task + attempt_id!
        let sched = schedule_ready_tasks(&mut team);
        let mut directives = sched.directives;
        if team.tasks.is_empty() {
            directives.extend(build_spawn_directives(&mut team));
        }
        directives.push(EngineDirective::WakeCaptain {
            directive_id: new_directive_id(),
            team_id: team.id.clone(),
            captain_session_id: team.captain_session_id.clone(),
            message: format!(
                "Team '{}' approved and started with {} members and {} tasks ({} ready tasks dispatched). Monitor progress with agent_teams_status.",
                team.name,
                team.members.len(),
                team.tasks.len(),
                sched.claimed.len()
            ),
        });

        self.save_with_effects(&mut team, &directives)?;

        Ok(OperationOutput {
            summary: format!(
                "Approved team '{}': dispatched {} ready tasks.",
                team.id,
                sched.claimed.len()
            ),
            team,
            directives,
            extra: BTreeMap::new(),
        })
    }

    /// Register the real Hermes subagent session ID after the Python bridge spawns a member.
    /// Preserves `Working` status if the member already owns an active claimed task.
    pub fn bind_member_session(
        &self,
        team_id: &str,
        member_name: &str,
        subagent_id: &str,
        spawn_error: Option<String>,
    ) -> Result<OperationOutput> {
        self.bind_member_session_with_evidence(team_id, member_name, subagent_id, spawn_error, None)
    }

    /// Bind implementation that can persist the durable proof of the accepted callback (t24/B1).
    fn bind_member_session_with_evidence(
        &self,
        team_id: &str,
        member_name: &str,
        subagent_id: &str,
        spawn_error: Option<String>,
        evidence: Option<crate::types::BindEvidence>,
    ) -> Result<OperationOutput> {
        let mut team = self.store.load_team(team_id)?;
        if spawn_error.is_some()
            && team.tasks.iter().any(|t| {
                t.reassigning.unwrap_or(false) && t.assignee.as_deref() == Some(member_name)
            })
        {
            return Err(TeamsError::InvalidInput(
                "handoff requires terminal confirmation".into(),
            ));
        }
        let has_active_task = team
            .tasks
            .iter()
            .any(|t| t.assignee.as_deref() == Some(member_name) && t.status.is_active());
        let is_halted = team.is_halted();
        let member = team
            .find_member_mut(member_name)
            .ok_or_else(|| TeamsError::MemberNotFound(member_name.to_string()))?;

        if let Some(err) = spawn_error {
            let clean_sid = subagent_id.trim();
            // A spawn error with no SID cannot be attributed to the live binding: it may belong
            // to an older launch and must never release the task the member is working on
            // (t21/B1). Ignore it instead of mutating.
            if clean_sid.is_empty() && !member.id.is_empty() {
                return Ok(OperationOutput {
                    summary: format!(
                        "Ignored unattributed spawn error for member '{member_name}' (no subagent id)."
                    ),
                    team,
                    directives: Vec::new(),
                    extra: BTreeMap::from([
                        ("ignored".to_string(), serde_json::json!(true)),
                        ("reason".to_string(), serde_json::json!("unattributed_spawn_error")),
                    ]),
                });
            }
            // Ignore stale spawn_error from an obsolete subagent_id or a halted/removed member.
            if is_halted
                || member.status == MemberStatus::Removed
                || (!clean_sid.is_empty() && !member.id.is_empty() && member.id != clean_sid)
            {
                return Ok(OperationOutput {
                    summary: format!(
                        "Ignored stale spawn error for member '{member_name}' (subagent='{clean_sid}')."
                    ),
                    team,
                    directives: Vec::new(),
                    extra: BTreeMap::new(),
                });
            }
            let now = now_ms();
            member.spawn_error = Some(err.clone());
            member.status = MemberStatus::Idle;
            member.id.clear();
            // Release any active task back to pending and stop its work timer.
            let mut released_tasks = Vec::new();
            for t in &mut team.tasks {
                if t.assignee.as_deref() == Some(member_name) && t.status.is_active() {
                    t.status = TaskStatus::Pending;
                    t.stop_work_timer(now);
                    t.attempt_id = None;
                    t.updated_at = now;
                    released_tasks.push(t.id.clone());
                }
            }
            let sched = schedule_ready_tasks(&mut team);
            let mut directives = sched.directives;
            let captain_sid = team.captain_session_id.clone();
            let team_id_owned = team.id.clone();
            let released_note = if released_tasks.is_empty() {
                String::new()
            } else {
                format!(
                    " Released tasks back to pending: {}.",
                    released_tasks.join(", ")
                )
            };
            directives.push(EngineDirective::WakeCaptain {
                directive_id: new_directive_id(),
                team_id: team_id_owned,
                captain_session_id: captain_sid,
                message: format!(
                    "[Spawn Error] Member '{member_name}' failed: {err}.{released_note}"
                ),
            });
            self.save_with_effects(&mut team, &directives)?;
            return Ok(OperationOutput {
                summary: format!("Recorded spawn error for member '{member_name}'."),
                team,
                directives,
                extra: BTreeMap::new(),
            });
        }

        let new_sid = subagent_id.trim().to_string();
        let previous_sid = (!member.id.is_empty()).then(|| member.id.clone());
        member.revoked_subagent_id = None;
        if member.id != new_sid {
            // A rotation is a new generation; an idempotent rebind of the same SID is not
            // (t28/B1). `previous_sid` is the CAS token the next callback must echo.
            member.bind_generation = member.bind_generation.saturating_add(1);
        }
        let generation = member.bind_generation;
        member.id = new_sid;
        member.spawn_error = None;
        member.status = if has_active_task {
            MemberStatus::Working
        } else {
            MemberStatus::Idle
        };

        // Durable bind proof: kept after the member id rotates so a replayed callback can be
        // compared against the directive that actually produced this execution (t24/B1).
        if let Some(mut ev) = evidence {
            ev.generation = generation;
            if ev.previous_subagent_id.is_none() {
                ev.previous_subagent_id = previous_sid;
            }
            team.effect_outbox
                .retain(|d| Some(d.directive_id()) != ev.directive_id.as_deref());
            team.bind_evidence.push(ev);
            prune_bind_evidence(&mut team);
        }

        let mut sched = schedule_ready_tasks(&mut team);
        sched.directives.extend(team.handoff_cancellations().into_iter().filter(|d| {
            matches!(d, EngineDirective::CancelMember { member_name: name, .. } if name == member_name)
        }));
        // The late bind may unlock further work: those assigns are persisted with the bind, so
        // an enqueue failure is retried instead of losing the dispatch (t50).
        self.save_with_effects(&mut team, &sched.directives)?;

        Ok(OperationOutput {
            summary: format!(
                "Bound member '{member_name}' to subagent '{subagent_id}'; dispatched {} additional tasks.",
                sched.claimed.len()
            ),
            team,
            directives: sched.directives,
            extra: BTreeMap::new(),
        })
    }

    /// Fenced bind: register a subagent only when the callback tuple matches the persisted run.
    ///
    /// Contract §3: a callback without `runId`, with a superseded run, or from another
    /// workspace/session **never mutates** state; it answers `ok:true, ignored:true` with a
    /// reason. The only tolerated legacy case is the initial registration of a just-spawned
    /// member that owns no active task yet (nothing to fence), because `SpawnMember` for a
    /// task-less team carries `run_id: null`.
    #[allow(clippy::too_many_arguments)]
    pub fn bind_member_run(
        &self,
        team_id: &str,
        member_name: &str,
        subagent_id: &str,
        run_id: Option<&str>,
        captain_session_id: Option<&str>,
        task_id: Option<&str>,
        attempt_id: Option<&str>,
        spawn_error: Option<String>,
    ) -> Result<OperationOutput> {
        self.bind_member_run_with_directive(
            team_id,
            member_name,
            subagent_id,
            run_id,
            captain_session_id,
            task_id,
            attempt_id,
            None,
            None,
            spawn_error,
        )
    }

    /// Directive-scoped bind: adds the replay fence (t24/B1) on top of [`Self::bind_member_run`].
    ///
    /// `directive_id` names the launch order the callback answers. Once a proof for that
    /// directive is persisted, a second callback for the same directive never mutates state:
    /// an identical tuple is an idempotent `already_bound`, anything else is a
    /// `replayed_directive` (a reused order must not rebind a newer execution).
    #[allow(clippy::too_many_arguments)]
    pub fn bind_member_run_with_directive(
        &self,
        team_id: &str,
        member_name: &str,
        subagent_id: &str,
        run_id: Option<&str>,
        captain_session_id: Option<&str>,
        task_id: Option<&str>,
        attempt_id: Option<&str>,
        directive_id: Option<&str>,
        previous_subagent_id: Option<&str>,
        spawn_error: Option<String>,
    ) -> Result<OperationOutput> {
        let team = self.store.load_team(team_id)?;
        let run = run_id.map(str::trim).filter(|s| !s.is_empty());
        let clean_sid = subagent_id.trim();
        let did = directive_id.map(str::trim).filter(|s| !s.is_empty());
        let clean_task = task_id.map(str::trim).filter(|s| !s.is_empty());
        let clean_attempt = attempt_id.map(str::trim).filter(|s| !s.is_empty());

        let ignored = |reason: &str| OperationOutput {
            summary: format!("Ignored bind callback for member '{member_name}': {reason}."),
            team: team.clone(),
            directives: Vec::new(),
            extra: BTreeMap::from([
                ("ignored".to_string(), serde_json::json!(true)),
                ("reason".to_string(), serde_json::json!(reason)),
            ]),
        };

        if team.is_halted() {
            return Ok(ignored("team_halted"));
        }
        if let Some(session) = captain_session_id.map(str::trim).filter(|s| !s.is_empty()) {
            if session != team.captain_session_id {
                return Ok(ignored("session_mismatch"));
            }
        }
        let Some(member) = team.find_member(member_name) else {
            return Ok(ignored("member_not_found"));
        };
        if member.status == MemberStatus::Removed {
            return Ok(ignored("member_removed"));
        }
        // Replay CAS (t24/B1): an order that already produced a bind proof cannot bind again.
        // Identical retransmission is an idempotent no-op; a different tuple for the same
        // directive is a replay and never touches the live execution.
        if let Some(did_value) = did {
            if let Some(prev) = team
                .bind_evidence
                .iter()
                .find(|e| e.directive_id.as_deref() == Some(did_value))
            {
                let same = prev.subagent_id == clean_sid
                    && prev.task_id.as_deref() == clean_task
                    && prev.attempt_id.as_deref() == clean_attempt
                    && prev.run_id.as_deref() == run;
                return Ok(ignored(if same {
                    "already_bound"
                } else {
                    "replayed_directive"
                }));
            }
            // A directive-scoped callback must name the whole execution: session, task,
            // attempt and (unless it reports a spawn failure) the subagent id.
            let claims_execution = run.is_some() || clean_task.is_some() || clean_attempt.is_some();
            if claims_execution
                && (captain_session_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none()
                    || clean_task.is_none()
                    || clean_attempt.is_none()
                    || (spawn_error.is_none() && clean_sid.is_empty()))
            {
                return Ok(ignored("incomplete_tuple"));
            }
        }
        let active_task = team.tasks.iter().find(|t| {
            t.assignee.as_deref() == Some(member_name)
                && t.status.is_active()
                && !t.run_id.as_deref().unwrap_or("").is_empty()
        });

        // A callback without `runId` can only *register* an unbound member: once the member
        // carries a live SID (or an active execution) the callback cannot name what it
        // rebinds, so it never mutates (t21/B1).
        let bound_sid = team
            .find_member(member_name)
            .map(|m| !m.id.trim().is_empty())
            .unwrap_or(false);
        let Some(run) = run else {
            if bound_sid || active_task.is_some() {
                return Ok(ignored("missing_run_id"));
            }
            if did.is_some() {
                // If the callback names an order, it must be the real spawn order. The bare
                // legacy registration (no run, no order, member unbound) stays readable so
                // old clients keep working (RT-08); it can never rotate a live SID.
                let issued_spawn = did
                    .and_then(|id| team.bind_orders.get(id))
                    .is_some_and(|o| {
                        o.kind == "spawn_member"
                            && o.member == member_name
                            && o.run_id.is_none()
                            && o.task_id.is_none()
                    });
                if !issued_spawn {
                    return Ok(ignored("missing_run_id"));
                }
            }
            return self.bind_member_session_with_evidence(
                team_id,
                member_name,
                clean_sid,
                spawn_error,
                (!clean_sid.is_empty()).then(|| crate::types::BindEvidence {
                    directive_id: did.map(ToString::to_string),
                    run_id: None,
                    task_id: None,
                    attempt_id: None,
                    subagent_id: clean_sid.to_string(),
                    member: member_name.to_string(),
                    bound_at: now_ms(),
                    generation: 0,
                    previous_subagent_id: None,
                }),
            );
        };

        // The tuple must name the *active* execution: runId alone is not enough because a
        // historical task of the same run would otherwise be accepted (t21/B1).
        let (Some(tid), Some(aid)) = (clean_task, clean_attempt) else {
            return Ok(ignored("incomplete_tuple"));
        };
        let Some(task) = team.find_task(tid) else {
            return Ok(ignored("unknown_task"));
        };
        if task.assignee.as_deref() != Some(member_name) {
            return Ok(ignored("task_not_owned"));
        }
        if !task.status.is_active() {
            return Ok(ignored("stale_run"));
        }
        if task.run_id.as_deref() != Some(run) {
            return Ok(ignored("stale_run"));
        }
        if task.attempt_id.as_deref() != Some(aid) {
            return Ok(ignored("stale_attempt"));
        }

        // Validate the callback against an order this daemon really issued for this exact
        // execution (t28/B1). A new `directiveId` invented by the caller, or one issued for
        // another member/tuple, never mutates state.
        let order = did.and_then(|id| team.bind_orders.get(id));
        if let Some(value) = did {
            let Some(order) = order else {
                return Ok(ignored("unissued_directive"));
            };
            if order.member != member_name {
                return Ok(ignored("directive_member_mismatch"));
            }
            if order.run_id.as_deref() != Some(run)
                || order.task_id.as_deref() != clean_task
                || order.attempt_id.as_deref() != clean_attempt
            {
                return Ok(ignored("directive_tuple_mismatch"));
            }
            debug_assert_eq!(order.directive_id, value);
        }

        // A new turn of the *current* run rotates `member.id` to a new subagent id. That is a
        // legitimate rebind only when the callback proves it observed the live SID: the CAS
        // token must equal `member.id` **and** the order must have been issued against it.
        // Run/task/attempt alone no longer authorize a rotation (they always matched, t27/B1).
        let prev_sid = previous_subagent_id
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if prev_sid.is_some()
            && (prev_sid != Some(member.id.as_str())
                || order.and_then(|o| o.previous_subagent_id.as_deref()) != prev_sid)
        {
            return Ok(ignored("stale_subagent"));
        }
        if !clean_sid.is_empty() && !member.id.is_empty() && member.id != clean_sid {
            let cas_ok = prev_sid == Some(member.id.as_str());
            let order_ok = order
                .is_some_and(|o| o.previous_subagent_id.as_deref() == Some(member.id.as_str()));
            if !cas_ok || !order_ok {
                return Ok(ignored("stale_subagent"));
            }
        }

        // Durable bind proof for this execution (t24/B1); a failed launch proves nothing and
        // is not recorded as an accepted bind.
        let evidence = spawn_error.is_none().then(|| crate::types::BindEvidence {
            directive_id: did.map(ToString::to_string),
            run_id: Some(run.to_string()),
            task_id: Some(tid.to_string()),
            attempt_id: Some(aid.to_string()),
            subagent_id: clean_sid.to_string(),
            member: member_name.to_string(),
            bound_at: now_ms(),
            generation: 0,
            previous_subagent_id: prev_sid.map(ToString::to_string),
        });
        self.bind_member_session_with_evidence(
            team_id,
            member_name,
            clean_sid,
            spawn_error,
            evidence,
        )
    }

    /// 4. `agent_teams_add_member`: add a member (placeholder if staged, spawned immediately if running).
    pub fn add_member(&self, input: AddMemberInput) -> Result<OperationOutput> {
        let mut team = self.store.load_team(&input.team_id)?;
        let name = input.name.trim();
        if name.is_empty() || name.eq_ignore_ascii_case("captain") {
            return Err(TeamsError::InvalidInput(
                "member name must be non-empty and cannot be 'captain'".to_string(),
            ));
        }
        if let Some(existing) = team.find_member(name) {
            if existing.status != MemberStatus::Removed {
                return self.update_member(UpdateMemberInput {
                    team_id: input.team_id,
                    name: name.to_string(),
                    role: input.role,
                    provider: input.provider,
                    model: input.model,
                    reasoning_effort: input.reasoning_effort,
                    execution_prompt: input.execution_prompt,
                    role_template_id: input.role_template_id,
                    skills: Some(input.skills),
                    tool_policy: input.tool_policy,
                });
            }
            return Err(TeamsError::MemberAlreadyExists(name.to_string()));
        }
        if team.active_members_count() >= self.config.max_members {
            return Err(TeamsError::MaxMembersReached(self.config.max_members));
        }

        let member = self.build_member_record(
            PlanMemberInput {
                name: name.to_string(),
                role: input.role,
                provider: input.provider,
                model: input.model,
                reasoning_effort: input.reasoning_effort,
                execution_prompt: input.execution_prompt,
                role_template_id: input.role_template_id,
                skills: input.skills,
                tool_policy: input.tool_policy,
            },
            input.captain_provider.as_deref(),
            input.captain_model.as_deref(),
            input.captain_reasoning_effort.as_deref(),
        )?;

        team.members.push(member.clone());

        let directives = if team.is_staged() {
            Vec::new()
        } else {
            schedule_ready_tasks(&mut team).directives
        };

        self.save_with_effects(&mut team, &directives)?;

        Ok(OperationOutput {
            summary: format!("Added member '{}' to team '{}'.", member.name, team.id),
            team,
            directives,
            extra: BTreeMap::new(),
        })
    }

    /// 5. `agent_teams_remove_member`: safely remove a member, revoke active attempts, reclaim tasks, reschedule.
    pub fn remove_member(&self, team_id: &str, member_name: &str) -> Result<OperationOutput> {
        let mut team = self.store.load_team(team_id)?;
        if team
            .tasks
            .iter()
            .any(|t| t.reassigning.unwrap_or(false) && t.assignee.as_deref() == Some(member_name))
            || team
                .pending_handoffs
                .values()
                .any(|name| name == member_name)
        {
            return Err(TeamsError::InvalidInput("handoff pending".into()));
        }
        let member = team
            .find_member_mut(member_name)
            .ok_or_else(|| TeamsError::MemberNotFound(member_name.to_string()))?;

        let subagent_id = member.id.clone();
        member.status = MemberStatus::Removed;
        member.stopping = Some(true);

        let now = now_ms();
        let mut reclaimed = Vec::new();
        for task in &mut team.tasks {
            if task.assignee.as_deref() == Some(member_name) && !task.status.is_terminal() {
                if let Some(old_aid) = task.attempt_id.as_deref() {
                    let _ = discard_for_attempt(&self.store, team_id, member_name, Some(old_aid));
                }
                task.status = TaskStatus::Pending;
                task.stop_work_timer(now);
                task.assignee = None;
                task.attempt_id = None;
                task.reassigning = None;
                task.updated_at = now;
                reclaimed.push(task.id.clone());
            }
        }
        let _ = discard_for_attempt(&self.store, team_id, member_name, None);

        let mut directives = Vec::new();
        if !subagent_id.is_empty() {
            directives.push(EngineDirective::CancelMember {
                directive_id: new_directive_id(),
                team_id: team.id.clone(),
                captain_session_id: team.captain_session_id.clone(),
                member_name: member_name.to_string(),
                subagent_id,
                reason: "member removed from team".to_string(),
            });
        }

        let sched = schedule_ready_tasks(&mut team);
        directives.extend(sched.directives);
        self.save_with_effects(&mut team, &directives)?;

        Ok(OperationOutput {
            summary: format!(
                "Removed member '{member_name}' and reclaimed {} tasks ({reclaimed:?}).",
                reclaimed.len()
            ),
            team,
            directives,
            extra: BTreeMap::new(),
        })
    }

    /// 6. `agent_teams_create_task`: add a dependency-aware task; rejects on halted team unless `resume=true`.
    pub fn create_task(&self, input: CreateTaskInput) -> Result<OperationOutput> {
        let mut team = self.store.load_team(&input.team_id)?;

        if team.is_halted() {
            if input.resume.unwrap_or(false) {
                let reason = input.resume_reason.as_deref().unwrap_or("").trim();
                if reason.is_empty() {
                    return Err(TeamsError::InvalidInput(
                        "resuming a halted team via create_task requires non-empty resumeReason"
                            .to_string(),
                    ));
                }
                team.halted = Some(false);
                team.halt_reason = None;
            } else {
                return Err(TeamsError::TeamHalted(team.id.clone()));
            }
        }

        let subject = input.subject.trim();
        if subject.is_empty() {
            return Err(TeamsError::InvalidInput(
                "task subject cannot be empty".to_string(),
            ));
        }

        if let Some(assignee) = input.assignee.as_deref() {
            if assignee != "captain" && team.find_member(assignee).is_none() {
                return Err(TeamsError::MemberNotFound(assignee.to_string()));
            }
        }

        team.task_seq += 1;
        let task_id = format!("t{}", team.task_seq);
        validate_dependencies(&team.tasks, &task_id, &input.dependencies)?;

        // Write scopes: concrete, normalized, in-workspace; conflicts resolved by segments.
        let write_scopes = normalize_optional_write_scopes(input.write_scopes)?;
        if let (Some(ws), Some(scopes)) = (self.store.workspace_root(), write_scopes.as_deref()) {
            validate_scopes_under_workspace(ws, scopes)?;
        }
        validate_objective(&task_id, input.objective.as_deref())?;
        if let Some(scopes) = write_scopes.as_deref() {
            let conflicts = conflicting_active_tasks(&team.tasks, &task_id, scopes);
            if !conflicts.is_empty() {
                return Err(TeamsError::InvalidInput(format!(
                    "task '{task_id}' writeScopes {scopes:?} overlap active write leases {conflicts:?}"
                )));
            }
        }

        let now = now_ms();
        let task = TeamTask {
            profile_seed_id: None,
            id: task_id.clone(),
            subject: subject.to_string(),
            description: input.description,
            status: TaskStatus::Pending,
            assignee: input.assignee,
            dependencies: input.dependencies,
            output: None,
            attempt: None,
            attempt_id: None,
            handoff_id: None,
            handoff_from_member_id: None,
            reassigning: None,
            kind: input.kind,
            round: if input.kind.unwrap_or(TaskKind::Work).is_quality() {
                Some(1)
            } else {
                None
            },
            verdict: None,
            findings: None,
            objective: input.objective,
            in_scope: input.in_scope,
            write_scopes,
            run_id: None,
            out_of_scope: input.out_of_scope,
            acceptance: input.acceptance,
            verify: input.verify,
            deliverables: input.deliverables,
            non_goals: input.non_goals,
            changed_paths: None,
            acceptance_results: None,
            commands_run: None,
            supplemental_evidence: None,
            reviewed_task_id: input.reviewed_task_id,
            reviewed_attempt: None,
            reviewed_artifacts: None,
            reviewed_gaps: None,
            reviewed_scope: None,
            reviewed_during_drift: None,
            verdict_start_snapshot: None,
            contract_snapshot: None,
            source_task_id: None,
            finding_source_task_ids: None,
            source_finding_ids: None,
            coverage_of: input.coverage_of,
            revisions: None,
            active_since: None,
            work_duration_ms: None,
            created_at: now,
            updated_at: now,
        };

        validate_task_creation_contract(&task)?;
        team.tasks.push(task);

        let sched = schedule_ready_tasks(&mut team);
        // The assign this task produced is part of the mutation: persist it before the caller
        // touches the queue, so a failed enqueue is retried from the outbox (t50).
        self.save_with_effects(&mut team, &sched.directives)?;

        let mut extra = BTreeMap::new();
        extra.insert("taskId".to_string(), serde_json::json!(task_id));

        Ok(OperationOutput {
            summary: format!("Created task '{task_id}' in team '{}'.", team.id),
            team,
            directives: sched.directives,
            extra,
        })
    }

    /// Accept an exit only for the latest bound generation of the current attempt.
    pub fn confirm_terminal(
        &self,
        team_id: &str,
        session: &str,
        binding: crate::types::BindEvidence,
        error: &str,
    ) -> Result<OperationOutput> {
        let mut team = self.store.load_team(team_id)?;
        let ignored = |reason: &str| OperationOutput {
            summary: reason.to_string(),
            team: team.clone(),
            directives: vec![],
            extra: BTreeMap::from([
                ("ignored".into(), serde_json::json!(true)),
                ("reason".into(), serde_json::json!(reason)),
            ]),
        };
        let Some(member) = team.find_member(&binding.member) else {
            return Ok(ignored("unknown_member"));
        };
        let idle =
            binding.task_id.is_none() && binding.run_id.is_none() && binding.attempt_id.is_none();
        let tid = binding.task_id.as_deref().unwrap_or_default();
        let matches = |e: &crate::types::BindEvidence| {
            e.member == binding.member
                && e.subagent_id == binding.subagent_id
                && e.generation == member.bind_generation
                && e.directive_id == binding.directive_id
                && e.task_id == binding.task_id
                && e.run_id == binding.run_id
                && e.attempt_id == binding.attempt_id
        };
        if session != team.captain_session_id
            || team.is_halted()
            || member.status == MemberStatus::Removed
            || error.trim().is_empty()
            || binding.subagent_id.trim().is_empty()
            || binding
                .directive_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            || (!idle
                && [&binding.task_id, &binding.attempt_id, &binding.run_id]
                    .iter()
                    .any(|v| v.as_deref().is_none_or(|s| s.trim().is_empty())))
        {
            return Ok(ignored("invalid_terminal"));
        }
        if team
            .terminal_evidence
            .iter()
            .any(|e| matches(&e.binding) && e.spawn_error == error)
        {
            let mut ack = ignored("already_terminal");
            ack.extra
                .insert("terminalApplied".into(), serde_json::json!(true));
            // t48/REVOCATION-OUTBOX: the first pass persisted its effects (including B's
            // assign) before touching the queue. If that enqueue never confirmed, replay the
            // durable outbox instead of reporting success with no directives at all.
            ack.directives = team.pending_effects().to_vec();
            return Ok(ack);
        }
        let Some(proof) = team
            .bind_evidence
            .iter()
            .rev()
            .find(|e| e.member == binding.member)
            .filter(|e| matches(e))
        else {
            return Ok(ignored("stale_binding"));
        };
        // t40/IDLE-REVOKE: `update_member` revokes the live SID of an idle child too. Its
        // terminal callback still arrives and must close exactly the revoked generation once.
        let revoked_generation = member.id.is_empty()
            && member.revoked_subagent_id.as_deref() == Some(binding.subagent_id.trim());
        if (member.id != binding.subagent_id && !revoked_generation)
            || !idle
                && !team.find_task(tid).is_some_and(|t| {
                    t.status.is_active()
                        && t.assignee.as_ref() == Some(&binding.member)
                        && t.run_id == binding.run_id
                        && t.attempt_id == binding.attempt_id
                })
        {
            return Ok(ignored("stale_terminal"));
        }
        let now = now_ms();
        team.terminal_evidence.push(crate::types::TerminalEvidence {
            binding: proof.clone(),
            spawn_error: error.to_owned(),
            closed_at: now,
        });
        if team.terminal_evidence.len() > MAX_BIND_EVIDENCE {
            team.terminal_evidence.remove(0);
        }
        if idle {
            // An assign already issued against this SID still needs its CAS token.
            if !team
                .tasks
                .iter()
                .any(|t| t.status.is_active() && t.assignee.as_ref() == Some(&binding.member))
            {
                let owner = team
                    .find_member_mut(&binding.member)
                    .expect("validated member");
                owner.id.clear();
                owner.status = MemberStatus::Idle;
            }
            self.store.save_team(&team)?;
            return Ok(OperationOutput {
                summary: "Confirmed taskless exit".into(),
                team,
                directives: vec![],
                extra: BTreeMap::from([("terminalApplied".into(), serde_json::json!(true))]),
            });
        }
        let target = team.pending_handoffs.remove(tid);
        let member = team
            .find_member_mut(&binding.member)
            .expect("validated member");
        member.id.clear();
        member.status = MemberStatus::Idle;
        member.spawn_error = target.is_none().then(|| error.to_owned());
        let task = team.find_task_mut(tid).expect("validated task");
        task.stop_work_timer(now);
        task.status = TaskStatus::Pending;
        task.attempt_id = None;
        task.reassigning = None;
        task.updated_at = now;
        if target.is_some() {
            task.assignee = target;
        }
        let captain = task.assignee.as_deref() == Some("captain");
        let mut directives = if captain {
            claim_task(&mut team, tid, "captain")?.1
        } else {
            schedule_ready_tasks(&mut team).directives
        };
        if !captain
            && team
                .find_member(&binding.member)
                .is_some_and(|m| m.spawn_error.is_some())
        {
            directives.push(EngineDirective::WakeCaptain {
                directive_id: new_directive_id(),
                team_id: team.id.clone(),
                captain_session_id: team.captain_session_id.clone(),
                message: format!("Member {} exited: {error}. Released {tid}.", binding.member),
            });
        }
        // t48/REVOCATION-OUTBOX: persist every effect produced by the terminal — including the
        // assign that releases B — before the queue is touched. `bind_member_handler` acks the
        // ids once enqueue succeeds; when it fails the replay above returns these directives.
        for directive in &directives {
            let id = directive.directive_id();
            if !id.is_empty() && !team.effect_outbox.iter().any(|d| d.directive_id() == id) {
                team.effect_outbox.push(directive.clone());
            }
        }
        self.store.save_team(&team)?;
        let _ = discard_for_attempt(
            &self.store,
            team_id,
            &binding.member,
            binding.attempt_id.as_deref(),
        );
        Ok(OperationOutput {
            summary: format!("Confirmed exit for {tid}"),
            team,
            directives,
            extra: BTreeMap::from([("terminalApplied".into(), serde_json::json!(true))]),
        })
    }

    /// Keep active owners reserved until their exit is confirmed.
    pub fn reassign_task(&self, input: &ReassignTaskInput) -> Result<OperationOutput> {
        self.reassign_task_with_guard(input, |_| Ok(()))
    }

    /// `reassign_task` plus a caller gate evaluated once the handoff is provably deliverable and
    /// before anything is persisted (t43/HANDOFF-ORDER-RACE).
    ///
    /// The daemon uses it to refuse a handoff while an effect for the same task is still queued
    /// and unacknowledged: the bridge could replay that retained turn for the old owner after B
    /// starts. The gate runs after the pre-bind refusal so callers keep both diagnostics, and a
    /// gate error leaves `reassigning`, `pending_handoffs` and `handoff_id` untouched.
    pub fn reassign_task_with_guard<F>(
        &self,
        input: &ReassignTaskInput,
        guard: F,
    ) -> Result<OperationOutput>
    where
        F: FnOnce(&TeamState) -> Result<()>,
    {
        let mut team = self.store.load_team(&input.team_id)?;
        let new_assignee = input.assignee.trim();
        if new_assignee != "captain" && team.find_member(new_assignee).is_none() {
            return Err(TeamsError::MemberNotFound(new_assignee.to_string()));
        }

        let old_task = team
            .find_task(&input.task_id)
            .ok_or_else(|| TeamsError::TaskNotFound(input.task_id.clone()))?
            .clone();

        if old_task.status == TaskStatus::Completed || old_task.status == TaskStatus::Cancelled {
            return Err(TeamsError::TaskTerminal(
                old_task.id,
                old_task.status.to_string(),
            ));
        }

        if old_task.reassigning.unwrap_or(false) {
            return Err(TeamsError::InvalidInput("handoff already pending".into()));
        }
        if old_task.status.is_active() {
            if let Some(owner) = old_task.assignee.as_deref().filter(|v| *v != "captain") {
                let owner_member = team.find_member(owner).cloned();
                let live_sid = owner_member
                    .as_ref()
                    .map(|m| m.id.clone())
                    .unwrap_or_default();
                // t44/HANDOFF-PREVIOUS-SID: only a task-scoped proof for *this* attempt can
                // authorize a cancel. A SID left over from a previous task/attempt says
                // nothing about whether A is running this one, and the absence of a queued
                // directive is not proof either (the enqueue between `save_team` and the
                // queue can fail). Both cases are refused without mutating.
                let proof = owner_member.as_ref().and_then(|m| {
                    team.bind_evidence.iter().rev().find(|e| {
                        e.member == owner
                            && e.subagent_id == m.id
                            && e.generation == m.bind_generation
                            && e.task_id.as_ref() == Some(&old_task.id)
                            && e.attempt_id == old_task.attempt_id
                            && e.run_id == old_task.run_id
                    })
                });
                let launch_may_still_bind = team.bind_orders.values().any(|o| {
                    o.member == owner
                        && o.task_id.as_deref() == Some(old_task.id.as_str())
                        && o.attempt_id == old_task.attempt_id
                });
                if !live_sid.is_empty() && proof.is_none() {
                    return Err(TeamsError::InvalidInput(format!(
                        "handoff for task '{}' requires a task-scoped bind proof of '{owner}' for the current attempt; the member SID belongs to another execution, retry after the bind callback",
                        input.task_id
                    )));
                }
                if live_sid.is_empty() && launch_may_still_bind {
                    return Err(TeamsError::InvalidInput(format!(
                        "handoff for task '{}' cannot prove that '{owner}' was not launched (pending order); retry after the bind or spawn failure callback",
                        input.task_id
                    )));
                }
                // `live_sid` empty is proven-never-launched: there is no child to cancel and
                // the task is reassigned immediately by the path below.
                if !live_sid.is_empty() {
                    let id = new_directive_id();
                    let task = team.find_task_mut(&input.task_id).expect("validated task");
                    task.reassigning = Some(true);
                    task.handoff_id = Some(id);
                    task.updated_at = now_ms();
                    team.pending_handoffs
                        .insert(input.task_id.clone(), new_assignee.to_owned());
                    let mut directives: Vec<EngineDirective> = team
                        .handoff_cancellations()
                        .into_iter()
                        .filter(|d| {
                            matches!(d, EngineDirective::CancelMember { member_name, .. } if member_name == owner)
                        })
                        .collect();
                    if directives.is_empty() {
                        let handoff_id = team
                            .find_task(&input.task_id)
                            .and_then(|t| t.handoff_id.clone())
                            .unwrap_or_else(new_directive_id);
                        directives.push(EngineDirective::CancelMember {
                            directive_id: handoff_id,
                            team_id: team.id.clone(),
                            captain_session_id: team.captain_session_id.clone(),
                            member_name: owner.to_string(),
                            subagent_id: live_sid,
                            reason: format!("task {} reassigned", input.task_id),
                        });
                    }
                    guard(&team)?;
                    // The cancel is the effect of this mutation: persist it with `reassigning`
                    // so a failed enqueue is replayed with the same id (t50).
                    self.save_with_effects(&mut team, &directives)?;
                    return Ok(OperationOutput {
                        team,
                        directives,
                        summary: format!(
                            "Waiting for {owner} to exit before handoff to {new_assignee}"
                        ),
                        extra: BTreeMap::new(),
                    });
                }
            }
        }
        let mut directives = Vec::new();

        let now = now_ms();
        let next_attempt = old_task.attempt.unwrap_or(0) + 1;
        let handoff_id = gen_token("handoff", u64::from(next_attempt));

        if let Some(task) = team.find_task_mut(&input.task_id) {
            task.status = TaskStatus::Pending;
            task.stop_work_timer(now);
            task.assignee = Some(new_assignee.to_string());
            task.attempt = Some(next_attempt);
            task.attempt_id = None;
            task.handoff_id = Some(handoff_id);
            task.reassigning = None;
            task.updated_at = now;
        }

        if new_assignee == "captain" {
            let (_claimed, claim_dirs) = claim_task(&mut team, &input.task_id, "captain")?;
            directives.extend(claim_dirs);
        } else {
            let sched = schedule_ready_tasks(&mut team);
            directives.extend(sched.directives);
        }

        self.save_with_effects(&mut team, &directives)?;

        Ok(OperationOutput {
            summary: format!(
                "Reassigned task '{}' to '{new_assignee}' (revoked prior attempt).",
                input.task_id
            ),
            team,
            directives,
            extra: BTreeMap::new(),
        })
    }

    /// 8. `agent_teams_claim_task`: claim a ready task and issue a unique `attempt_id`.
    pub fn claim_task_op(
        &self,
        team_id: &str,
        task_id: &str,
        claimer: &str,
    ) -> Result<OperationOutput> {
        let mut team = self.store.load_team(team_id)?;
        let (claimed_task, directives) = claim_task(&mut team, task_id, claimer)?;
        self.save_with_effects(&mut team, &directives)?;

        let mut extra = BTreeMap::new();
        extra.insert("taskId".to_string(), serde_json::json!(claimed_task.id));
        extra.insert(
            "attemptId".to_string(),
            serde_json::json!(claimed_task.attempt_id),
        );
        extra.insert("runId".to_string(), serde_json::json!(claimed_task.run_id));

        Ok(OperationOutput {
            summary: format!("Task '{task_id}' claimed by '{claimer}'."),
            team,
            directives,
            extra,
        })
    }

    /// 9. `agent_teams_update_task`: advance or finalize a task with `attempt_id` capability verification,
    ///    quality-gate enforcement, auto-repair spawning, and automatic downstream scheduling.
    pub fn update_task(
        &self,
        input: UpdateTaskInput,
        workspace: Option<&Path>,
    ) -> Result<OperationOutput> {
        let mut team = self.store.load_team(&input.team_id)?;
        if team.is_staged() {
            return Err(TeamsError::TeamStaged(team.id));
        }
        if team.is_halted() {
            return Err(TeamsError::TeamHalted(team.id));
        }
        if input.status == TaskStatus::Pending {
            return Err(TeamsError::InvalidInput(
                "update_task cannot transition a task back to pending".to_string(),
            ));
        }
        let task_snapshot = team
            .find_task(&input.task_id)
            .ok_or_else(|| TeamsError::TaskNotFound(input.task_id.clone()))?
            .clone();

        if task_snapshot.status.is_terminal() {
            return Err(TeamsError::TaskTerminal(
                task_snapshot.id,
                task_snapshot.status.to_string(),
            ));
        }

        if task_snapshot.reassigning.unwrap_or(false) {
            return Err(TeamsError::InvalidInput("handoff pending".into()));
        }
        // Enforce attempt_id capability on member updates so stale/revoked attempts cannot overwrite results.
        if input.actor != "captain" {
            if !task_snapshot.status.is_active() {
                return Err(TeamsError::PermissionDenied(format!(
                    "task '{}' is not active (status={})",
                    input.task_id, task_snapshot.status
                )));
            }
            if task_snapshot.assignee.as_deref() != Some(input.actor.as_str()) {
                return Err(TeamsError::PermissionDenied(format!(
                    "member '{}' does not own task '{}'",
                    input.actor, input.task_id
                )));
            }
            let expected_aid = task_snapshot
                .attempt_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| TeamsError::StaleAttempt {
                    task_id: input.task_id.clone(),
                    expected: "<active-attempt>".to_string(),
                    actual: input.attempt_id.clone().unwrap_or_default(),
                })?;
            let actual_aid = input.attempt_id.as_deref().unwrap_or("");
            if actual_aid != expected_aid {
                return Err(TeamsError::StaleAttempt {
                    task_id: input.task_id.clone(),
                    expected: expected_aid.to_string(),
                    actual: actual_aid.to_string(),
                });
            }
        }

        // Enforce quality-gate contracts before accepting terminal state.
        let qcheck = QualityUpdateCheck {
            verdict: input.verdict,
            findings: input.findings.as_deref(),
            changed_paths: input.changed_paths.as_deref(),
            acceptance_results: input.acceptance_results.as_deref(),
            commands_run: input.commands_run.as_deref(),
        };
        validate_quality_transition(&task_snapshot, input.status, &qcheck)?;

        // Optional SHA-256 artifact snapshot on review completion.
        let artifact_snapshot = if input.status.is_terminal() {
            if let (Some(ws), Some(paths)) = (workspace, input.changed_paths.as_deref()) {
                Some(snapshot_artifacts(ws, paths))
            } else {
                None
            }
        } else {
            None
        };

        let now = now_ms();
        let owner_name = task_snapshot.assignee.clone();
        if let Some(task) = team.find_task_mut(&input.task_id) {
            task.status = input.status;
            if input.status.is_active() {
                task.start_work_timer(now);
            } else {
                task.stop_work_timer(now);
            }
            if let Some(out) = input.output {
                task.output = Some(out);
            }
            if let Some(v) = input.verdict {
                task.verdict = Some(v);
            }
            if let Some(f) = input.findings {
                task.findings = Some(f);
            }
            if let Some(cp) = input.changed_paths {
                task.changed_paths = Some(cp);
            }
            if let Some(ar) = input.acceptance_results {
                task.acceptance_results = Some(ar);
            }
            if let Some(cr) = input.commands_run {
                task.commands_run = Some(cr);
            }
            if let Some(snap) = artifact_snapshot {
                task.reviewed_artifacts = Some(snap.artifacts);
                task.reviewed_gaps = snap.gaps;
            }
            task.updated_at = now;
        }

        let mut directives = Vec::new();
        let mut spawned_loop = Vec::new();

        if input.status.is_terminal() {
            if let Some(owner) = owner_name.as_deref() {
                if owner != "captain" {
                    if let Some(m) = team.find_member_mut(owner) {
                        if m.status == MemberStatus::Working {
                            m.status = MemberStatus::Idle;
                        }
                    }
                }
            }

            let was_escalated = team.escalated.unwrap_or(false);
            if input.status == TaskStatus::Failed {
                spawned_loop = maybe_spawn_repair_loop(&mut team, &input.task_id);
            }

            let sched = schedule_ready_tasks(&mut team);
            directives.extend(sched.directives);

            // Notify captain when all tasks reach a terminal state, when review escalation triggers,
            // or when the DAG reaches a deadlock (no active tasks and remaining pending tasks depend
            // on failed/cancelled tasks).
            let all_done =
                !team.tasks.is_empty() && team.tasks.iter().all(|t| t.status.is_terminal());
            let newly_escalated = !was_escalated && team.escalated.unwrap_or(false);
            let active_count = team.tasks.iter().filter(|t| t.status.is_active()).count();
            let blocked_pending: Vec<String> = team
                .tasks
                .iter()
                .filter(|t| t.status == TaskStatus::Pending)
                .map(|t| t.id.clone())
                .collect();
            let deadlocked = !all_done
                && !blocked_pending.is_empty()
                && active_count == 0
                && directives.is_empty()
                && spawned_loop.is_empty()
                && !team.is_halted();

            if all_done {
                directives.push(EngineDirective::WakeCaptain {
                    directive_id: new_directive_id(),
                    team_id: team.id.clone(),
                    captain_session_id: team.captain_session_id.clone(),
                    message: format!(
                        "All {} tasks in team '{}' have finished. Review results with agent_teams_status and deliver your consolidated final report. Do NOT call agent_teams_delete automatically — leave the team open so the user can inspect the Resolution tab and close/delete it manually.",
                        team.tasks.len(),
                        team.name
                    ),
                });
            } else if newly_escalated {
                directives.push(EngineDirective::WakeCaptain {
                    directive_id: new_directive_id(),
                    team_id: team.id.clone(),
                    captain_session_id: team.captain_session_id.clone(),
                    message: format!(
                        "Team '{}' escalated to Captain: review task '{}' reached the review-round limit (needs_revision). Pending downstream tasks ({}) are blocked until you intervene. Inspect with agent_teams_status and decide next steps.",
                        team.name,
                        input.task_id,
                        if blocked_pending.is_empty() {
                            "none".to_string()
                        } else {
                            blocked_pending.join(", ")
                        }
                    ),
                });
            } else if deadlocked {
                directives.push(EngineDirective::WakeCaptain {
                    directive_id: new_directive_id(),
                    team_id: team.id.clone(),
                    captain_session_id: team.captain_session_id.clone(),
                    message: format!(
                        "Team '{}' escalated (DAG deadlock): task '{}' ended as '{}', no active tasks remain, and pending tasks ({}) are blocked on unsatisfied dependencies. Inspect with agent_teams_status and intervene.",
                        team.name,
                        input.task_id,
                        input.status,
                        blocked_pending.join(", ")
                    ),
                });
            }
        }

        let unlocked = if input.status == TaskStatus::Completed {
            direct_unlocks(&team.tasks, &input.task_id)
        } else {
            Vec::new()
        };

        // Terminal/dispatch effects (downstream assigns, repair launches, captain wake-ups) are
        // persisted with the transition so a failed enqueue is replayed from the outbox (t50).
        self.save_with_effects(&mut team, &directives)?;

        let mut extra = BTreeMap::new();
        extra.insert("taskId".to_string(), serde_json::json!(&input.task_id));
        if !unlocked.is_empty() {
            extra.insert("unlockedTasks".to_string(), serde_json::json!(unlocked));
        }
        if !spawned_loop.is_empty() {
            extra.insert(
                "spawnedRepairTasks".to_string(),
                serde_json::json!(spawned_loop),
            );
        }

        Ok(OperationOutput {
            summary: format!("Task '{}' updated to '{}'.", input.task_id, input.status),
            team,
            directives,
            extra,
        })
    }

    /// 10. `agent_teams_amend_task`: captain-only contract amendment recorded in revisions ledger.
    pub fn amend_task(&self, input: AmendTaskInput) -> Result<OperationOutput> {
        let reason = input.reason.trim();
        if reason.is_empty() {
            return Err(TeamsError::InvalidInput(
                "amend_task requires a non-empty reason".to_string(),
            ));
        }
        let mut team = self.store.load_team(&input.team_id)?;
        let task = team
            .find_task_mut(&input.task_id)
            .ok_or_else(|| TeamsError::TaskNotFound(input.task_id.clone()))?;

        if task.status.is_terminal() {
            return Err(TeamsError::TaskTerminal(
                task.id.clone(),
                task.status.to_string(),
            ));
        }

        let mut fields = Vec::new();
        let mut previous = BTreeMap::new();

        if let Some(obj) = input.objective {
            fields.push("objective".to_string());
            if let Some(old) = task.objective.replace(obj) {
                previous.insert("objective".to_string(), serde_json::json!(old));
            }
        }
        if let Some(acc) = input.acceptance {
            fields.push("acceptance".to_string());
            if let Some(old) = task.acceptance.replace(acc) {
                previous.insert("acceptance".to_string(), serde_json::json!(old));
            }
        }
        if let Some(ver) = input.verify {
            fields.push("verify".to_string());
            if let Some(old) = task.verify.replace(ver) {
                previous.insert("verify".to_string(), serde_json::json!(old));
            }
        }
        if let Some(in_s) = input.in_scope {
            fields.push("inScope".to_string());
            if let Some(old) = task.in_scope.replace(in_s) {
                previous.insert("inScope".to_string(), serde_json::json!(old));
            }
        }
        if let Some(out_s) = input.out_of_scope {
            fields.push("outOfScope".to_string());
            if let Some(old) = task.out_of_scope.replace(out_s) {
                previous.insert("outOfScope".to_string(), serde_json::json!(old));
            }
        }
        if let Some(raw_scopes) = input.write_scopes {
            let scopes = normalize_write_scopes(&raw_scopes)?;
            if let Some(ws) = self.store.workspace_root() {
                validate_scopes_under_workspace(ws, &scopes)?;
            }
            fields.push("writeScopes".to_string());
            if let Some(old) = task.write_scopes.replace(scopes) {
                previous.insert("writeScopes".to_string(), serde_json::json!(old));
            }
        }
        validate_objective(&input.task_id, task.objective.as_deref())?;

        if fields.is_empty() {
            return Err(TeamsError::InvalidInput(
                "amend_task must modify at least one contract field".to_string(),
            ));
        }

        let now = now_ms();
        let rev = TaskRevision {
            at: now,
            by: "captain".to_string(),
            reason: reason.to_string(),
            fields: fields.clone(),
            previous,
        };
        task.revisions.get_or_insert_with(Vec::new).push(rev);
        task.updated_at = now;

        validate_task_creation_contract(task)?;
        self.store.save_team(&team)?;

        Ok(OperationOutput {
            summary: format!("Amended task '{}' fields {fields:?}.", input.task_id),
            team,
            directives: Vec::new(),
            extra: BTreeMap::new(),
        })
    }

    /// 11. `agent_teams_send_message`: P2P durable mailbox delivery + live wake directive.
    pub fn send_message_op(
        &self,
        input: SendMessageInput,
    ) -> Result<(TeamMessage, Vec<EngineDirective>)> {
        let team = self.store.load_team(&input.team_id)?;
        let msg = send_message(
            &self.store,
            &team,
            &input.from,
            &input.to,
            &input.content,
            SendMessageOptions {
                task_id: input.task_id.clone(),
                attempt_id: input.attempt_id.clone(),
                ..SendMessageOptions::default()
            },
        )?;

        let mut directives = Vec::new();
        if msg.to == "captain" {
            directives.push(EngineDirective::WakeCaptain {
                directive_id: new_directive_id(),
                team_id: team.id.clone(),
                captain_session_id: team.captain_session_id.clone(),
                message: format!("[Team message from {}]: {}", msg.from, msg.content),
            });
        } else if !team.is_staged() && !team.is_halted() {
            if let Some(member) = team.find_member(&msg.to) {
                if member.status != MemberStatus::Removed {
                    // Live wake of an existing turn only: a mailbox message never spawns a member.
                    // The explicit `delivery: mail` says so on the wire (the bridge must not infer it).
                    if !member.id.is_empty() {
                        let role = member
                            .role
                            .clone()
                            .unwrap_or_else(|| "teammate".to_string());
                        let body = format!("[Direct message from {}]: {}", msg.from, msg.content);
                        let active_run = team
                            .tasks
                            .iter()
                            .find(|t| {
                                t.assignee.as_deref() == Some(member.name.as_str())
                                    && t.status.is_active()
                            })
                            .and_then(|t| t.run_id.clone());
                        directives.push(EngineDirective::WakeMember {
                            directive_id: new_directive_id(),
                            team_id: team.id.clone(),
                            captain_session_id: team.captain_session_id.clone(),
                            member_name: member.name.clone(),
                            role,
                            provider: member.provider.clone(),
                            model: member.model.clone(),
                            reasoning_effort: member.reasoning_effort.clone(),
                            execution_prompt: member.execution_prompt.clone(),
                            role_template_id: member.role_template_id.clone(),
                    skills: member.skills.clone(),
                    route_explicit: member.route_explicit.clone(),
                                                tool_filter: member.tool_filter.clone(),
                            subagent_id: member.id.clone(),
                            task_id: input.task_id,
                            attempt_id: input.attempt_id,
                            run_id: active_run,
                            delivery: Delivery::Mail,
                            message: body,
                        });
                    }
                }
            }
        }

        Ok((msg, directives))
    }

    /// 12. `agent_teams_status`: full team overview including tasks, members, pending deps, and unread counts.
    pub fn team_status(&self, team_id: &str) -> Result<serde_json::Value> {
        let team = self.store.load_team(team_id)?;
        let team_dir = self.store.team_dir(&team.id);
        // Single pass per inbox: total + unread per agent (B3/t18: status target ≤1 ms core).
        let (total_messages, unread_by_agent) = self.store.inbox_stats(&team_dir);

        let task_summaries: Vec<serde_json::Value> = team
            .tasks
            .iter()
            .map(|t| {
                let waiting_on = unsatisfied_dependencies(&team.tasks, t);
                let unlocks = direct_unlocks(&team.tasks, &t.id);
                serde_json::json!({
                    "id": t.id,
                    "subject": t.subject,
                    "status": t.status,
                    "kind": t.effective_kind(),
                    "round": t.round,
                    "verdict": t.verdict,
                    "assignee": t.assignee,
                    "attempt": t.attempt,
                    "attemptId": t.attempt_id,
                    "runId": t.run_id,
                    "writeScopes": t.write_scopes,
                    "dependencies": t.dependencies,
                    "waitingOn": waiting_on,
                    "unlocks": unlocks,
                    "output": t.output,
                })
            })
            .collect();

        let bind_evidence_json: Vec<serde_json::Value> = team
            .bind_evidence
            .iter()
            .map(|b| {
                serde_json::json!({
                    "directiveId": b.directive_id,
                    "runId": b.run_id,
                    "taskId": b.task_id,
                    "attemptId": b.attempt_id,
                    "subagentId": b.subagent_id,
                    "member": b.member,
                    "boundAt": b.bound_at,
                })
            })
            .collect();

        let member_summaries: Vec<serde_json::Value> = team
            .members
            .iter()
            .map(|m| {
                serde_json::json!({
                    "id": m.id,
                    "name": m.name,
                    "role": m.role,
                    "status": m.status,
                    "provider": m.provider,
                    "model": m.model,
                    "reasoningEffort": m.reasoning_effort,
                    "toolPolicy": m.tool_policy,
                    "unread": unread_by_agent.get(&m.name).copied().unwrap_or(0),
                    "spawnError": m.spawn_error,
                })
            })
            .collect();

        Ok(serde_json::json!({
            "id": team.id,
            "name": team.name,
            "description": team.description,
            "captainSessionId": team.captain_session_id,
            "phase": team.effective_phase(),
            "planReviewState": team.plan_review_state,
            "halted": team.is_halted(),
            "haltReason": team.halt_reason,
            "escalated": team.escalated.unwrap_or(false),
            "totalMessages": total_messages,
            "captainUnread": unread_by_agent.get("captain").copied().unwrap_or(0),
            "members": member_summaries,
            "tasks": task_summaries,
            "bindings": bind_evidence_json,
            "bindOrders": team.bind_orders,
            "terminalEvidence": team.terminal_evidence,
            "pendingHandoffs": team.pending_handoffs,
        }))
    }

    /// Halt a running team (user clicked Stop Team): cancels all active members and unfinished tasks,
    /// preserves the team on disk so `agent_teams_resume` can continue later.
    pub fn halt_team(&self, team_id: &str, reason: Option<&str>) -> Result<OperationOutput> {
        let mut team = self.store.load_team(team_id)?;
        let now = now_ms();
        team.halted = Some(true);
        team.halted_at = Some(now);
        team.halt_reason = reason.map(ToString::to_string);
        team.bind_orders.clear();

        let captain_sid = team.captain_session_id.clone();
        let mut directives = Vec::new();
        for member in &mut team.members {
            if member.status != MemberStatus::Removed {
                if !member.id.is_empty() {
                    let directive = EngineDirective::CancelMember {
                        // Stable id so a failed enqueue is retried with the same effect
                        // (t44/REVOCATION-OUTBOX); halt used to lose it entirely.
                        directive_id: crate::types::cancellation_directive_id(
                            &team.id,
                            &member.name,
                            &member.id,
                        ),
                        team_id: team.id.clone(),
                        captain_session_id: captain_sid.clone(),
                        member_name: member.name.clone(),
                        subagent_id: member.id.clone(),
                        reason: reason.unwrap_or("team halted by user").to_string(),
                    };
                    if !team
                        .effect_outbox
                        .iter()
                        .any(|d| d.directive_id() == directive.directive_id())
                    {
                        team.effect_outbox.push(directive.clone());
                    }
                    directives.push(directive);
                    if team.tasks.iter().any(|t| {
                        t.reassigning.unwrap_or(false) && t.assignee.as_ref() == Some(&member.name)
                    }) {
                        continue;
                    }
                    member.id.clear();
                }
                if member.status == MemberStatus::Working {
                    member.status = MemberStatus::Idle;
                }
            }
        }

        // Preserve pending work across pause/resume: never cancel non-terminal tasks.
        for task in &mut team.tasks {
            if task.reassigning.unwrap_or(false) {
                continue;
            }
            if task.status == TaskStatus::Pending {
                task.stop_work_timer(now);
            } else if task.status.is_active() {
                if let (Some(assignee), Some(old_aid)) =
                    (task.assignee.as_deref(), task.attempt_id.as_deref())
                {
                    let _ = crate::mailbox::discard_for_attempt(
                        &self.store,
                        &team.id,
                        assignee,
                        Some(old_aid),
                    );
                }
                task.status = TaskStatus::Pending;
                task.stop_work_timer(now);
                task.attempt_id = None;
                task.reassigning = None;
                task.updated_at = now;
            }
        }

        team.effect_outbox.retain(|d| {
            !matches!(
                d,
                EngineDirective::SpawnMember { .. } | EngineDirective::WakeMember { .. }
            )
        });
        // t48/REVOCATION-OUTBOX: a retried halt no longer regenerates cancels (member ids were
        // cleared by the first pass), so re-emit whatever is still in the durable outbox.
        // Without this, the second call reports success with an empty directive list while the
        // children are never cancelled.
        for directive in &team.effect_outbox {
            let id = directive.directive_id();
            if !id.is_empty() && !directives.iter().any(|d| d.directive_id() == id) {
                directives.push(directive.clone());
            }
        }

        self.store.save_team(&team)?;

        Ok(OperationOutput {
            summary: format!("Team '{}' halted; active members interrupted.", team.id),
            team,
            directives,
            extra: BTreeMap::new(),
        })
    }

    /// 13. `agent_teams_resume`: explicitly resume a halted team with a non-empty reason.
    ///     Never recreates cancelled tasks.
    pub fn resume_team(&self, team_id: &str, reason: &str) -> Result<OperationOutput> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(TeamsError::InvalidInput(
                "agent_teams_resume requires a non-empty reason".to_string(),
            ));
        }
        let mut team = self.store.load_team(team_id)?;
        if !team.is_halted() {
            return Err(TeamsError::InvalidInput(format!(
                "team '{team_id}' is not halted"
            )));
        }
        team.halted = Some(false);
        team.halt_reason = None;

        let mut sched = schedule_ready_tasks(&mut team);
        sched.directives.extend(team.handoff_cancellations());
        self.save_with_effects(&mut team, &sched.directives)?;

        Ok(OperationOutput {
            summary: format!("Resumed team '{}' (reason: {reason}).", team.id),
            team,
            directives: sched.directives,
            extra: BTreeMap::new(),
        })
    }

    /// Update an existing team member's model/provider/reasoning effort/role in-place
    /// without spawning duplicate mini-agents. When the team is paused/halted, preserves the
    /// paused state; when active and the member has ready work, dispatches immediately.
    pub fn update_member(&self, input: UpdateMemberInput) -> Result<OperationOutput> {
        let mut team = self.store.load_team(&input.team_id)?;
        let name = input.name.trim();
        if team
            .tasks
            .iter()
            .any(|t| t.reassigning.unwrap_or(false) && t.assignee.as_deref() == Some(name))
            || team.pending_handoffs.values().any(|target| target == name)
        {
            return Err(TeamsError::InvalidInput("handoff pending".into()));
        }
        let mut directives = Vec::new();
        // t44/REVOCATION-OUTBOX: a cancel persisted with a previous mutation but never
        // confirmed queued is re-emitted on retry with its original id.
        directives.extend(
            team.effect_outbox
                .iter()
                .filter(|d| {
                    matches!(d, EngineDirective::CancelMember { member_name, .. } if member_name == name)
                })
                .cloned(),
        );

        let (resolved_policy_opt, resolved_filter_opt) =
            match input.tool_policy.as_deref().map(str::trim) {
                Some(pid) if !pid.is_empty() => {
                    let filter = self.config.resolve_policy_id(pid)?;
                    (Some(pid.to_string()), Some(filter))
                }
                _ => (None, None),
            };

        let captain_id = team.captain_session_id.clone();
        let team_id = team.id.clone();
        let is_halted = team.is_halted();
        let is_staged = team.is_staged();

        // Validate roleTemplateId syntax before touching state (fail closed).
        let new_template_id = match input.role_template_id.as_deref().map(str::trim) {
            Some(raw) if !raw.is_empty() => Some(validate_role_template_id(raw)?),
            _ => None,
        };
        let new_skills = input.skills.as_ref().map(|list| normalize_member_skills(list));

        let member = team
            .find_member_mut(name)
            .ok_or_else(|| TeamsError::MemberNotFound(name.to_string()))?;
        let legacy_provenance = member.route_explicit.clone().unwrap_or(RouteProvenance {
            provider: member.provider.is_some(),
            model: member.model.is_some(),
            reasoning_effort: member.reasoning_effort.is_some(),
            execution_prompt: member.execution_prompt.is_some(),
        });
        let mut provenance = legacy_provenance;

        // If a previous subagent handle existed and the member is being reconfigured, cancel it if
        // still working and clear `id` so the next launch binds cleanly to the new model/effort.
        let old_subagent_id = member.id.clone();
        // t40/IDLE-REVOKE: a live child that is merely Idle still owns its SID. Revoking the
        // lease must cancel that SID too, otherwise the orphan keeps writing and its late
        // terminal callback is rejected as `stale_terminal` forever.
        let had_live_sid = !old_subagent_id.trim().is_empty();
        if let Some(role) = input
            .role
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            member.role = Some(role.to_string());
        }
        if let Some(prov) = input.provider {
            let trimmed = prov.trim();
            member.provider = if trimmed.is_empty() {
                provenance.provider = false;
                None
            } else {
                provenance.provider = true;
                Some(trimmed.to_string())
            };
        }
        if let Some(mod_id) = input.model {
            let trimmed = mod_id.trim();
            member.model = if trimmed.is_empty() {
                provenance.model = false;
                None
            } else {
                provenance.model = true;
                Some(trimmed.to_string())
            };
        }
        if let Some(eff) = input.reasoning_effort {
            let trimmed = eff.trim();
            if trimmed.is_empty() || trimmed == "default" {
                provenance.reasoning_effort = false;
                member.reasoning_effort = None;
            } else {
                provenance.reasoning_effort = true;
                member.reasoning_effort = Some(trimmed.to_string());
            }
        }
        if let Some(prompt) = input.execution_prompt {
            let trimmed = prompt.trim();
            if trimmed.is_empty() {
                provenance.execution_prompt = false;
                member.execution_prompt = None;
            } else {
                provenance.execution_prompt = true;
                member.execution_prompt = Some(trimmed.to_string());
            }
        }
        if input.role_template_id.is_some() {
            member.role_template_id = new_template_id;
        }
        if let Some(skills) = new_skills {
            member.skills = skills;
        }
        member.route_explicit = Some(provenance);
        member.effective_route = None;
        if let Some(pid) = resolved_policy_opt {
            member.tool_policy = Some(pid);
            member.tool_filter = resolved_filter_opt;
        }

        member.active_provider = None;
        member.active_model = None;
        member.fallback_active = None;
        member.spawn_error = None;
        member.id = String::new();
        member.status = MemberStatus::Idle;
        if had_live_sid {
            member.revoked_subagent_id = Some(old_subagent_id.clone());
        }

        if had_live_sid {
            let directive = EngineDirective::CancelMember {
                // Stable id: a retry/recovery re-emits this same effect (t44/REVOCATION-OUTBOX).
                directive_id: crate::types::cancellation_directive_id(
                    &team_id,
                    name,
                    &old_subagent_id,
                ),
                team_id: team_id.clone(),
                captain_session_id: captain_id,
                member_name: name.to_string(),
                subagent_id: old_subagent_id.clone(),
                reason: format!("member '{name}' lease revoked (model/effort/policy updated)"),
            };
            if !team
                .effect_outbox
                .iter()
                .any(|d| d.directive_id() == directive.directive_id())
            {
                team.effect_outbox.push(directive.clone());
            }
            if !directives
                .iter()
                .any(|d| d.directive_id() == directive.directive_id())
            {
                directives.push(directive);
            }
        }
        team.bind_orders.retain(|_, order| order.member != name);
        team.effect_outbox.retain(|d| !matches!(d, EngineDirective::SpawnMember { member_name, .. } | EngineDirective::WakeMember { member_name, .. } if member_name == name));
        // Unconditionally release any active task held by this member so it re-dispatches cleanly on the new model.
        let now = now_ms();
        for t in &mut team.tasks {
            if t.assignee.as_deref() == Some(name) && t.status.is_active() {
                t.status = TaskStatus::Pending;
                t.stop_work_timer(now);
                t.attempt_id = None;
                t.updated_at = now;
            }
        }

        if !is_staged && !is_halted {
            let sched = schedule_ready_tasks(&mut team);
            directives.extend(sched.directives);
        }

        // t50: the revocation cancel *and* the re-dispatch the new model produced are both
        // persisted before the queue is touched. Only the cancel was durable before, so a
        // failed enqueue of the fresh assign left the member idle with ready work forever.
        self.save_with_effects(&mut team, &directives)?;
        Ok(OperationOutput {
            summary: format!("Updated member '{name}' in-place in team '{}'.", team.id),
            team,
            directives,
            extra: BTreeMap::new(),
        })
    }

    /// Remove effects from the durable outbox once the queue confirmed them (`t44`).
    ///
    /// Returns how many entries were dropped. A missing team or an already-clean outbox is a
    /// no-op so a retried ACK stays idempotent.
    pub fn ack_effect_outbox(&self, team_id: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut team = self.store.load_team(team_id)?;
        let before = team.effect_outbox.len();
        team.effect_outbox
            .retain(|d| !ids.iter().any(|id| id == d.directive_id()));
        let removed = before - team.effect_outbox.len();
        if removed > 0 {
            self.store.save_team(&team)?;
        }
        Ok(removed)
    }

    /// Persist a consolidated final resolution summary for a team (shown in the `WebUI` Resolution tab).
    #[allow(clippy::needless_pass_by_value)]
    pub fn set_resolution(&self, team_id: &str, resolution: String) -> Result<OperationOutput> {
        let mut team = self.store.load_team(team_id)?;
        let trimmed = resolution.trim();
        team.resolution = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
        self.store.save_team(&team)?;
        Ok(OperationOutput {
            summary: format!("Saved resolution summary for team '{}'.", team.id),
            team,
            directives: Vec::new(),
            extra: BTreeMap::new(),
        })
    }

    /// 14. `agent_teams_delete`: stop active members and archive the full team directory on disk.
    pub fn delete_and_archive(
        &self,
        team_id: &str,
        reason: Option<&str>,
    ) -> Result<OperationOutput> {
        let mut team = self.store.load_team(team_id)?;
        let now = now_ms();
        let captain_sid = team.captain_session_id.clone();
        let mut directives = Vec::new();

        for member in &mut team.members {
            if member.status != MemberStatus::Removed && !member.id.is_empty() {
                directives.push(EngineDirective::CancelMember {
                    directive_id: new_directive_id(),
                    team_id: team.id.clone(),
                    captain_session_id: captain_sid.clone(),
                    member_name: member.name.clone(),
                    subagent_id: member.id.clone(),
                    reason: reason.unwrap_or("team archived").to_string(),
                });
            }
            member.status = MemberStatus::Removed;
        }
        for task in &mut team.tasks {
            if !task.status.is_terminal() {
                task.status = TaskStatus::Cancelled;
                task.stop_work_timer(now);
                task.attempt_id = None;
                task.updated_at = now;
            }
        }

        let archive_path = self.store.archive_team(&team)?;
        let mut extra = BTreeMap::new();
        extra.insert(
            "archivePath".to_string(),
            serde_json::json!(archive_path.to_string_lossy()),
        );

        Ok(OperationOutput {
            summary: format!("Team '{}' archived to {}.", team.id, archive_path.display()),
            team,
            directives,
            extra,
        })
    }

    /// Discard a staged draft without ever spawning members; archives draft and notifies captain.
    pub fn discard_staged_plan(&self, team_id: &str) -> Result<OperationOutput> {
        let team = self.store.load_team(team_id)?;
        if !team.is_staged() {
            return Err(TeamsError::InvalidInput(format!(
                "team '{team_id}' is not staged; use halt or delete instead"
            )));
        }
        let mut out = self.delete_and_archive(team_id, Some("staged plan discarded by user"))?;
        out.directives.push(EngineDirective::WakeCaptain {
            directive_id: new_directive_id(),
            team_id: out.team.id.clone(),
            captain_session_id: out.team.captain_session_id.clone(),
            message: format!(
                "The user discarded staged team plan '{}'. Do NOT automatically recreate the team unless they explicitly ask again.",
                out.team.name
            ),
        });
        Ok(out)
    }

    /// Permanently delete an active or archived team from disk (cancelling any active members first).
    pub fn purge_team(&self, team_id: &str, archived: bool) -> Result<Vec<EngineDirective>> {
        if archived {
            self.store.delete_archived_team(team_id)?;
            return Ok(Vec::new());
        }
        let team = self.store.load_team(team_id)?;
        let captain_sid = team.captain_session_id.clone();
        let mut directives = Vec::new();
        for member in &team.members {
            if member.status != MemberStatus::Removed && !member.id.is_empty() {
                directives.push(EngineDirective::CancelMember {
                    directive_id: new_directive_id(),
                    team_id: team.id.clone(),
                    captain_session_id: captain_sid.clone(),
                    member_name: member.name.clone(),
                    subagent_id: member.id.clone(),
                    reason: "team deleted permanently by user".to_string(),
                });
            }
        }
        self.store.delete_active_team(team_id)?;
        Ok(directives)
    }

    fn apply_plan_members(
        &self,
        team: &mut TeamState,
        inputs: Vec<PlanMemberInput>,
        captain_provider: Option<&str>,
        captain_model: Option<&str>,
        captain_reasoning_effort: Option<&str>,
    ) -> Result<()> {
        if inputs.len() > self.config.max_members {
            return Err(TeamsError::MaxMembersReached(self.config.max_members));
        }
        for m in inputs {
            if team.find_member(m.name.trim()).is_some() {
                return Err(TeamsError::MemberAlreadyExists(m.name));
            }
            let record = self.build_member_record(
                m,
                captain_provider,
                captain_model,
                captain_reasoning_effort,
            )?;
            team.members.push(record);
        }
        Ok(())
    }

    fn build_member_record(
        &self,
        input: PlanMemberInput,
        captain_provider: Option<&str>,
        captain_model: Option<&str>,
        captain_reasoning_effort: Option<&str>,
    ) -> Result<TeamMember> {
        let name = input.name.trim();
        if name.is_empty() || name.eq_ignore_ascii_case("captain") {
            return Err(TeamsError::InvalidInput(format!(
                "invalid member name '{name}'"
            )));
        }

        let explicit_provider = input.provider.filter(|s| !s.trim().is_empty());
        let explicit_model = input.model.filter(|s| !s.trim().is_empty());
        let explicit_provider_flag = explicit_provider.is_some();
        let explicit_model_flag = explicit_model.is_some();
        let explicit_prompt = input
            .execution_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let role_template_id = match input.role_template_id.as_deref().map(str::trim) {
            Some(raw) if !raw.is_empty() => Some(validate_role_template_id(raw)?),
            _ => None,
        };
        let skills = normalize_member_skills(&input.skills);

        let changed_route = explicit_provider.is_some() || explicit_model.is_some();
        let resolved_provider = explicit_provider
            .or_else(|| self.config.member_llm_provider.clone())
            .or_else(|| captain_provider.map(ToString::to_string));
        let resolved_model = explicit_model
            .or_else(|| self.config.member_model.clone())
            .or_else(|| captain_model.map(ToString::to_string));

        // Inherit captain reasoning effort only when keeping the captain's route.
        let explicit_effort = input
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "default")
            .map(ToString::to_string);
        let resolved_effort = match input.reasoning_effort.as_deref().map(str::trim) {
            Some("default" | "") => None,
            Some(explicit) => Some(explicit.to_string()),
            None => {
                if changed_route {
                    None
                } else {
                    captain_reasoning_effort.map(ToString::to_string)
                }
            }
        };
        let route_explicit = Some(RouteProvenance {
            provider: explicit_provider_flag,
            model: explicit_model_flag,
            reasoning_effort: explicit_effort.is_some(),
            execution_prompt: explicit_prompt.is_some(),
        });

        let (tool_policy, tool_filter) = match input.tool_policy.as_deref().map(str::trim) {
            Some(pid) if !pid.is_empty() => {
                let filter = self.config.resolve_policy_id(pid)?;
                (Some(pid.to_string()), Some(filter))
            }
            _ => {
                if crate::policies::is_readonly_role(input.role.as_deref()) {
                    let filter = self.config.resolve_policy_id("readonly")?;
                    (Some("readonly".to_string()), Some(filter))
                } else {
                    (None, None)
                }
            }
        };

        Ok(TeamMember {
            id: String::new(),
            name: name.to_string(),
            role: input.role,
            provider: resolved_provider,
            model: resolved_model,
            reasoning_effort: resolved_effort,
            execution_prompt: explicit_prompt.or_else(|| self.config.execution_prompt.clone()),
            role_template_id,
            skills,
            route_explicit,
            effective_route: None,
            fallback: self.config.fallback.clone(),
            active_provider: None,
            active_model: None,
            fallback_active: None,
            tool_policy,
            tool_filter,
            joined_at: now_ms(),
            status: MemberStatus::Idle,
            stopping: None,
            spawn_error: None,
            bind_generation: 0,
            revoked_subagent_id: None,
        })
    }

    fn apply_plan_tasks(team: &mut TeamState, inputs: Vec<PlanTaskInput>) -> Result<()> {
        let mut seed_map: BTreeMap<String, String> = BTreeMap::new();
        let now = now_ms();

        // First pass: assign sequential `t1`, `t2`, ... ids and map seed aliases.
        let mut pending_records: Vec<(TeamTask, Vec<String>)> = Vec::with_capacity(inputs.len());
        for row in inputs {
            team.task_seq += 1;
            let assigned_id = format!("t{}", team.task_seq);
            if let Some(seed_id) = row.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                seed_map.insert(seed_id.to_string(), assigned_id.clone());
            }
            seed_map.insert(assigned_id.clone(), assigned_id.clone());

            if let Some(assignee) = row.assignee.as_deref() {
                if assignee != "captain" && team.find_member(assignee).is_none() {
                    return Err(TeamsError::MemberNotFound(assignee.to_string()));
                }
            }

            // `writeScopes` must survive plan -> draft -> edit_plan (t18/SCOPES); normalize
            // here so a plan cannot smuggle globs, `..` or workspace-escaping paths.
            let write_scopes = normalize_optional_write_scopes(row.write_scopes)?;
            let task = TeamTask {
                write_scopes,
                run_id: None,
                profile_seed_id: row.id,
                id: assigned_id,
                subject: row.subject,
                description: row.description,
                status: TaskStatus::Pending,
                assignee: row.assignee,
                dependencies: Vec::new(),
                output: None,
                attempt: None,
                attempt_id: None,
                handoff_id: None,
                handoff_from_member_id: None,
                reassigning: None,
                kind: row.kind,
                round: if row.kind.unwrap_or(TaskKind::Work).is_quality() {
                    Some(1)
                } else {
                    None
                },
                verdict: None,
                findings: None,
                objective: row.objective,
                in_scope: row.in_scope,
                out_of_scope: row.out_of_scope,
                acceptance: row.acceptance,
                verify: row.verify,
                deliverables: None,
                non_goals: None,
                changed_paths: None,
                acceptance_results: None,
                commands_run: None,
                supplemental_evidence: None,
                reviewed_task_id: row.reviewed_task_id,
                reviewed_attempt: None,
                reviewed_artifacts: None,
                reviewed_gaps: None,
                reviewed_scope: None,
                reviewed_during_drift: None,
                verdict_start_snapshot: None,
                contract_snapshot: None,
                source_task_id: None,
                finding_source_task_ids: None,
                source_finding_ids: None,
                coverage_of: row.coverage_of,
                revisions: None,
                active_since: None,
                work_duration_ms: None,
                created_at: now,
                updated_at: now,
            };
            validate_task_creation_contract(&task)?;
            pending_records.push((task, row.dependencies));
        }

        // Second pass: remap dependency seed IDs to `tN` and validate acyclicity.
        for (mut task, raw_deps) in pending_records {
            let deps: Vec<String> = raw_deps
                .into_iter()
                .map(|d| seed_map.get(&d).cloned().unwrap_or(d))
                .collect();
            task.dependencies = deps;
            if let Some(ref rev) = task.reviewed_task_id {
                if let Some(mapped) = seed_map.get(rev) {
                    task.reviewed_task_id = Some(mapped.clone());
                }
            }
            team.tasks.push(task);
        }

        // Validate all edges and acyclicity across the complete batch.
        for idx in 0..team.tasks.len() {
            let tid = team.tasks[idx].id.clone();
            let deps = team.tasks[idx].dependencies.clone();
            validate_dependencies(&team.tasks, &tid, &deps)?;
        }

        Ok(())
    }

    /// Build a deterministic auto-recovery `WakeMember` directive if `member_name` exited
    /// `succeeded` while still owning an active (`claimed` or `in_progress`) task.
    /// Returns `Some((task_id, EngineDirective))` if recovery is warranted, `None` otherwise.
    #[must_use]
    pub fn build_stalled_member_recovery(
        &self,
        team_id: &str,
        member_name: &str,
        exited_subagent_id: Option<&str>,
    ) -> Option<(String, EngineDirective)> {
        self.build_stalled_member_recovery_opts(team_id, member_name, exited_subagent_id, false)
            .map(|(tid, _aid, dir)| (tid, dir))
    }

    #[must_use]
    pub fn build_stalled_member_recovery_opts(
        &self,
        team_id: &str,
        member_name: &str,
        exited_subagent_id: Option<&str>,
        truncated: bool,
    ) -> Option<(String, String, EngineDirective)> {
        let team = self.store.load_team(team_id).ok()?;
        if team.effective_phase() != TeamPhase::Running || team.is_halted() {
            return None;
        }
        let member = team.find_member(member_name)?;
        if member.status == MemberStatus::Removed {
            return None;
        }
        let clean_sid = exited_subagent_id.map(str::trim).filter(|s| !s.is_empty());
        if let Some(sid) = clean_sid {
            if !member.id.is_empty() && member.id != sid {
                return None;
            }
        }
        let open_task = team.tasks.iter().find(|t| {
            t.assignee.as_deref() == Some(member_name)
                && matches!(t.status, TaskStatus::Claimed | TaskStatus::InProgress)
        })?;
        let sid = clean_sid?;
        if open_task.reassigning.unwrap_or(false)
            || member.id != sid
            || !team
                .bind_evidence
                .iter()
                .rev()
                .find(|e| e.member == member_name)
                .is_some_and(|e| {
                    e.subagent_id == sid
                        && e.generation == member.bind_generation
                        && e.task_id.as_ref() == Some(&open_task.id)
                        && e.run_id == open_task.run_id
                        && e.attempt_id == open_task.attempt_id
                        && e.directive_id.is_some()
                })
        {
            return None;
        }
        let status_str = open_task.status.to_string();
        let subj = if open_task.subject.trim().is_empty() {
            open_task.id.as_str()
        } else {
            open_task.subject.as_str()
        };
        let attempt_id = open_task
            .attempt_id
            .clone()
            .unwrap_or_else(|| "recovery".to_string());
        let message = if truncated {
            format!(
                "[Auto-Recovery: Output Truncated] Your previous turn hit the token limit before closing task '{}' ({}) in team '{}'. If your toolPolicy allows writing, save any long report/code to a workspace file first; otherwise synthesize key findings. Call `agent_teams_update_task(teamId=\"{}\", taskId=\"{}\", status=\"completed\", attemptId=\"{}\", output=...)` IMMEDIATELY with a concise summary (<= 1200 chars, no huge code/log dumps).",
                open_task.id, subj, team.id, team.id, open_task.id, attempt_id
            )
        } else {
            format!(
                "[Auto-Recovery] Your previous turn exited while task '{}' ({}) is still status='{}' assigned to you in team '{}'. Call `agent_teams_status(teamId=\"{}\")` to confirm your current `attemptId`, finish any remaining work for '{}', and report completion with `agent_teams_update_task`.",
                open_task.id, subj, status_str, team.id, team.id, open_task.id
            )
        };
        let role = member
            .role
            .clone()
            .unwrap_or_else(|| "teammate".to_string());
        let subagent_id = clean_sid.map_or_else(|| member.id.clone(), ToString::to_string);
        let directive = EngineDirective::WakeMember {
            directive_id: new_directive_id(),
            team_id: team.id.clone(),
            captain_session_id: team.captain_session_id.clone(),
            member_name: member.name.clone(),
            role,
            provider: member.provider.clone(),
            model: member.model.clone(),
            reasoning_effort: member.reasoning_effort.clone(),
            execution_prompt: member.execution_prompt.clone(),
            role_template_id: member.role_template_id.clone(),
                    skills: member.skills.clone(),
                    route_explicit: member.route_explicit.clone(),
                                tool_filter: member.tool_filter.clone(),
            subagent_id,
            task_id: Some(open_task.id.clone()),
            attempt_id: Some(attempt_id.clone()),
            run_id: open_task.run_id.clone(),
            delivery: Delivery::Assign,
            message,
        };
        Some((open_task.id.clone(), attempt_id, directive))
    }

    /// Fail an attempt that already consumed its continuation without closing the task
    /// (`t44/CONTINUATION-EXHAUSTION`).
    ///
    /// Unlike a spawn error, the task is **not** released for another attempt: releasing it
    /// would schedule a third launch of the same work after the second exit, which is exactly
    /// the T36 regression. The task becomes terminal (`Failed`) and the Captain is notified.
    pub fn fail_exhausted_attempt(
        &self,
        team_id: &str,
        task_id: &str,
        attempt_id: &str,
        member_name: &str,
        subagent_id: &str,
        reason: &str,
    ) -> Result<OperationOutput> {
        let mut team = self.store.load_team(team_id)?;
        let now = now_ms();
        let mut applied = false;
        if let Some(task) = team.find_task_mut(task_id) {
            if task.status.is_active() && task.attempt_id.as_deref() == Some(attempt_id) {
                task.status = TaskStatus::Failed;
                task.stop_work_timer(now);
                task.attempt_id = None;
                task.updated_at = now;
                applied = true;
            }
        }
        team.mark_continuation_exhausted(task_id, attempt_id);
        if let Some(member) = team.find_member_mut(member_name) {
            if !subagent_id.is_empty() && member.id == subagent_id {
                member.id.clear();
            }
            if !subagent_id.is_empty() {
                member.revoked_subagent_id = Some(subagent_id.to_string());
            }
            member.spawn_error = Some(format!("auto-recovery exhausted: {reason}"));
            member.status = MemberStatus::Idle;
        }
        let directives = if applied {
            vec![EngineDirective::WakeCaptain {
                directive_id: new_directive_id(),
                team_id: team.id.clone(),
                captain_session_id: team.captain_session_id.clone(),
                message: format!(
                    "[Recovery] Task '{task_id}' failed: member '{member_name}' exited twice without closing it; no further continuation was granted."
                ),
            }]
        } else {
            Vec::new()
        };
        self.save_with_effects(&mut team, &directives)?;
        Ok(OperationOutput {
            summary: if applied {
                format!("Task '{task_id}' failed after exhausting its continuation.")
            } else {
                format!("Task '{task_id}' was already terminal; exhaustion recorded only.")
            },
            team,
            directives,
            extra: BTreeMap::from([("terminalApplied".into(), serde_json::json!(applied))]),
        })
    }

    /// Escalate when an auto-recovery turn also exited without closing the active task:
    /// release the task to Pending, record `spawn_error`, reset member to Idle, and wake captain.
    pub fn fail_exhausted_recovery(
        &self,
        team_id: &str,
        member_name: &str,
        subagent_id: Option<&str>,
        reason: &str,
    ) -> Result<OperationOutput> {
        self.bind_member_session(
            team_id,
            member_name,
            subagent_id.unwrap_or(""),
            Some(format!("auto-recovery exhausted: {reason}")),
        )
    }
}

fn build_spawn_directives(team: &mut TeamState) -> Vec<EngineDirective> {
    let names: Vec<String> = team
        .members
        .iter()
        .filter(|m| m.status != MemberStatus::Removed && m.id.is_empty())
        .map(|m| m.name.clone())
        .collect();
    let mut orders = Vec::new();
    for name in names {
        if let Some(member) = team.find_member(&name).cloned() {
            orders.push(spawn_directive_for(team, &member));
        }
    }
    // Record issuance before the caller persists the team (t28/B1).
    team.note_bind_orders(&orders);
    orders
}

fn validate_role_template_id(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    let valid = (2..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
    if valid {
        Ok(raw.to_string())
    } else {
        Err(TeamsError::InvalidInput(format!(
            "invalid roleTemplateId '{raw}' (expected [a-z0-9][a-z0-9._-]{{1,63}})"
        )))
    }
}

fn normalize_member_skills(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if !trimmed.is_empty() && !out.iter().any(|s| s == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn spawn_directive_for(team: &TeamState, member: &TeamMember) -> EngineDirective {
    let role = member
        .role
        .clone()
        .unwrap_or_else(|| "teammate".to_string());
    let initial_prompt = format!(
        "You are team member '{}' (role: {}) in Agent Team '{}' ({}). Wait for assigned tasks or claim ready work with agent_teams_claim_task, update results with agent_teams_update_task (including attempt_id), and communicate directly with teammates or 'captain' via agent_teams_send_message.",
        member.name, role, team.name, team.id
    );
    EngineDirective::SpawnMember {
        directive_id: new_directive_id(),
        team_id: team.id.clone(),
        captain_session_id: team.captain_session_id.clone(),
        member_name: member.name.clone(),
        role,
        provider: member.provider.clone(),
        model: member.model.clone(),
        reasoning_effort: member.reasoning_effort.clone(),
        execution_prompt: member.execution_prompt.clone(),
        role_template_id: member.role_template_id.clone(),
                    skills: member.skills.clone(),
                    route_explicit: member.route_explicit.clone(),
                            tool_filter: member.tool_filter.clone(),
        task_id: None,
        attempt_id: None,
        run_id: None,
        initial_prompt,
    }
}
