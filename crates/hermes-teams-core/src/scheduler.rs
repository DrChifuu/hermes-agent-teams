use crate::dag::{is_task_ready, unsatisfied_dependencies};
use crate::error::{Result, TeamsError};
use crate::scopes::{validate_objective, validate_prompt};
use crate::types::{
    gen_token, gen_uuid_v4, new_directive_id, now_ms, Delivery, EngineDirective, MemberStatus,
    TaskStatus, TeamState, TeamTask,
};

/// Result of a scheduling pass: newly claimed `(member_name, task_id, attempt_id)` triples
/// plus runtime directives for the Hermes subagent bridge.
#[derive(Debug, Clone, Default)]
pub struct ScheduleOutcome {
    pub claimed: Vec<(String, String, String)>,
    pub directives: Vec<EngineDirective>,
}

/// Return the currently open (`claimed` or `in_progress`) task owned by `member_name`, if any.
pub fn active_task_of<'a>(team: &'a TeamState, member_name: &str) -> Option<&'a TeamTask> {
    team.tasks
        .iter()
        .find(|t| t.assignee.as_deref() == Some(member_name) && t.status.is_active())
}

/// Atomically claim a specific task for `claimer` (`captain` or a member name).
/// Enforces:
/// - Team must be running and not halted
/// - All dependencies must be `completed`
/// - A member may not own two active tasks simultaneously
/// - Increments monotonic `attempt` and issues a fresh unique `attempt_id`
pub fn claim_task(
    team: &mut TeamState,
    task_id: &str,
    claimer: &str,
) -> Result<(TeamTask, Vec<EngineDirective>)> {
    if team.is_staged() {
        return Err(TeamsError::TeamStaged(team.id.clone()));
    }
    if team.is_halted() {
        return Err(TeamsError::TeamHalted(team.id.clone()));
    }

    let task_snapshot = team
        .find_task(task_id)
        .ok_or_else(|| TeamsError::TaskNotFound(task_id.to_string()))?
        .clone();

    if task_snapshot.status.is_terminal() {
        return Err(TeamsError::TaskTerminal(
            task_id.to_string(),
            task_snapshot.status.to_string(),
        ));
    }
    if task_snapshot.status != TaskStatus::Pending {
        return Err(TeamsError::InvalidInput(format!(
            "task '{task_id}' is already {}",
            task_snapshot.status
        )));
    }
    if task_snapshot.reassigning.unwrap_or(false) {
        return Err(TeamsError::InvalidInput(format!(
            "task '{task_id}' is currently quiescing a previous owner"
        )));
    }

    if claimer != "captain" {
        let member = team
            .find_member(claimer)
            .ok_or_else(|| TeamsError::MemberNotFound(claimer.to_string()))?;
        if member.status == MemberStatus::Removed || member.stopping.unwrap_or(false) {
            return Err(TeamsError::PermissionDenied(format!(
                "member '{claimer}' is removed or stopping"
            )));
        }
        if let Some(assignee) = task_snapshot.assignee.as_deref() {
            if assignee != claimer {
                return Err(TeamsError::PermissionDenied(format!(
                    "task '{task_id}' is assigned to '{assignee}', not '{claimer}'"
                )));
            }
        }
        if let Some(existing) = active_task_of(team, claimer) {
            return Err(TeamsError::MemberBusy {
                member: claimer.to_string(),
                task_id: existing.id.clone(),
            });
        }
    }

    let missing = unsatisfied_dependencies(&team.tasks, &task_snapshot);
    if !missing.is_empty() {
        return Err(TeamsError::UnsatisfiedDependencies {
            task_id: task_id.to_string(),
            missing,
        });
    }

    let next_attempt = task_snapshot.attempt.unwrap_or(0) + 1;
    let attempt_id = gen_token("att", u64::from(next_attempt));
    // Execution identity: random UUID v4, generated here and persisted before any directive.
    let run_id = gen_uuid_v4();
    let now = now_ms();

    // Prompt precheck before mutating: an oversized objective must never produce a silent claim.
    validate_objective(task_id, task_snapshot.objective.as_deref())?;
    validate_prompt(
        task_id,
        &build_task_dispatch_prompt(team, &task_snapshot, &attempt_id),
    )?;

    let task = team
        .find_task_mut(task_id)
        .ok_or_else(|| TeamsError::TaskNotFound(task_id.to_string()))?;
    task.status = TaskStatus::Claimed;
    task.assignee = Some(claimer.to_string());
    task.attempt = Some(next_attempt);
    task.attempt_id = Some(attempt_id.clone());
    task.run_id = Some(run_id.clone());
    task.start_work_timer(now);
    task.updated_at = now;
    let claimed_task = task.clone();
    team.runs.insert(claimed_task.id.clone(), run_id.clone());

    let mut directives = Vec::new();
    if claimer != "captain" {
        let prompt = build_task_dispatch_prompt(team, &claimed_task, &attempt_id);
        let team_id = team.id.clone();
        let captain_session_id = team.captain_session_id.clone();
        // t50/HANDOFF-PREVIOUS-SID: the assign carries a stable id derived from the execution
        // identity (task + attempt + run). A retried mutation or recovery re-emits the *same*
        // order instead of a second one, and the id is still unique per execution so a later
        // attempt gets its own.
        let assign_id =
            crate::types::assignment_directive_id(&team_id, &claimed_task.id, &attempt_id, &run_id);
        if let Some(member) = team.find_member_mut(claimer) {
            member.status = MemberStatus::Working;
            let role = member
                .role
                .clone()
                .unwrap_or_else(|| "teammate".to_string());
            if member.id.is_empty() {
                // Lazy spawn: launch member directly with its first claimed task & attempt_id!
                directives.push(EngineDirective::SpawnMember {
                    directive_id: assign_id,
                    team_id,
                    captain_session_id,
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
                    task_id: Some(claimed_task.id.clone()),
                    attempt_id: Some(attempt_id),
                    run_id: Some(run_id.clone()),
                    initial_prompt: prompt,
                });
            } else {
                directives.push(EngineDirective::WakeMember {
                    directive_id: assign_id,
                    team_id,
                    captain_session_id,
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
                    task_id: Some(claimed_task.id.clone()),
                    attempt_id: Some(attempt_id),
                    run_id: Some(run_id),
                    delivery: Delivery::Assign,
                    message: prompt,
                });
            }
        }
    }

    team.note_bind_orders(&directives);
    Ok((claimed_task, directives))
}

use std::collections::HashSet;

const MAX_DEP_OUTPUT_CHARS: usize = 2000;

/// Automatically claim the next ready task for every idle, unstopped member with no open task.
/// Unspawned members in a running team are spawned lazily carrying their first ready task.
pub fn schedule_ready_tasks(team: &mut TeamState) -> ScheduleOutcome {
    let mut outcome = ScheduleOutcome::default();
    if team.is_staged() || team.is_halted() {
        return outcome;
    }

    let idle_members: Vec<String> = team
        .members
        .iter()
        .filter(|m| {
            m.status == MemberStatus::Idle
                && !m.stopping.unwrap_or(false)
                && m.spawn_error.is_none()
                && active_task_of(team, &m.name).is_none()
        })
        .map(|m| m.name.clone())
        .collect();

    for member_name in idle_members {
        // Prefer explicitly assigned ready tasks, then unassigned ready tasks.
        let next_task_id = team
            .tasks
            .iter()
            .find(|t| {
                t.assignee.as_deref() == Some(member_name.as_str()) && is_task_ready(&team.tasks, t)
            })
            .or_else(|| {
                team.tasks
                    .iter()
                    .find(|t| t.assignee.is_none() && is_task_ready(&team.tasks, t))
            })
            .map(|t| t.id.clone());

        if let Some(tid) = next_task_id {
            if let Ok((task, dirs)) = claim_task(team, &tid, &member_name) {
                let aid = task.attempt_id.unwrap_or_default();
                outcome.claimed.push((member_name, tid, aid));
                outcome.directives.extend(dirs);
            }
        }
    }

    outcome
}

/// Cold-start recovery: find stranded open (`claimed`/`in_progress`) tasks after a daemon restart,
/// issue fresh attempts, and emit spawn/wake directives so they resume cleanly.
pub fn recover_stranded_tasks(team: &mut TeamState) -> Vec<EngineDirective> {
    recover_stranded_tasks_filtered(team, &HashSet::new(), &HashSet::new())
}

/// Cold-start recovery with live-handle / queued-task filters so already-running or queued tasks
/// are never duplicated.
pub fn recover_stranded_tasks_filtered<S1: std::hash::BuildHasher, S2: std::hash::BuildHasher>(
    team: &mut TeamState,
    skip_subagents: &HashSet<String, S1>,
    skip_tasks: &HashSet<String, S2>,
) -> Vec<EngineDirective> {
    let mut directives = Vec::new();
    if team.is_staged() || team.is_halted() {
        return directives;
    }

    let open_ids: Vec<String> = team
        .tasks
        .iter()
        .filter(|t| t.status.is_active() && !t.reassigning.unwrap_or(false))
        .map(|t| t.id.clone())
        .collect();

    let now = now_ms();
    for tid in open_ids {
        if skip_tasks.contains(&tid) {
            continue;
        }
        let assignee = team
            .find_task(&tid)
            .and_then(|t| t.assignee.clone())
            .unwrap_or_default();
        if assignee == "captain" {
            continue;
        }
        let member_info = if assignee.is_empty() {
            None
        } else {
            team.find_member(&assignee)
                .filter(|m| m.status != MemberStatus::Removed)
                .cloned()
        };
        let Some(member) = member_info else {
            if let Some(task) = team.find_task_mut(&tid) {
                task.status = TaskStatus::Pending;
                task.active_since = None;
                task.attempt_id = None;
                task.assignee = None;
                task.updated_at = now;
            }
            continue;
        };

        let task_snapshot = team.find_task(&tid).cloned();
        // t50/HANDOFF-PREVIOUS-SID: a live SID only protects the execution it actually bound.
        // A handle left over from a previous task or attempt proves nothing about *this* one,
        // and treating it as proof stranded the task forever when the original assign never
        // reached the queue. Only a task+attempt+run+generation bind of that same SID counts.
        let protected_by_task_scoped_bind = !member.id.is_empty()
            && skip_subagents.contains(&member.id)
            && task_snapshot.as_ref().is_some_and(|t| {
                team.bind_evidence.iter().rev().any(|e| {
                    e.member == assignee
                        && e.subagent_id == member.id
                        && e.generation == member.bind_generation
                        && e.task_id.as_deref() == Some(tid.as_str())
                        && e.attempt_id == t.attempt_id
                        && e.run_id == t.run_id
                })
            });
        if protected_by_task_scoped_bind {
            continue;
        }

        // t48/RECOVER-FALSE-SUCCESS: recovery is idempotent for the same stranded attempt.
        // While an order already issued for this task+attempt still has no bind evidence, it
        // is re-emitted with its *original* directive/attempt/run instead of minting a new
        // generation on every pass. A second pass used to fabricate new ids, so a child that
        // was already launching could be stranded under the old SID or double-launched.
        let existing_order = task_snapshot.as_ref().and_then(|t| {
            let attempt = t.attempt_id.as_deref()?;
            // Only a launch that never bound is retried with the same execution identity. Once
            // a bind exists, that attempt lived and died: relaunching it as a new attempt is
            // the honest recovery (and keeps the terminal/CAS of the dead child separate).
            if team.bind_evidence.iter().any(|e| {
                e.task_id.as_deref() == Some(tid.as_str())
                    && e.attempt_id.as_deref() == Some(attempt)
            }) {
                return None;
            }
            team.bind_orders
                .values()
                .find(|o| {
                    o.member == assignee
                        && o.task_id.as_deref() == Some(tid.as_str())
                        && o.attempt_id.as_deref() == Some(attempt)
                        && !team
                            .bind_evidence
                            .iter()
                            .any(|e| e.directive_id.as_deref() == Some(o.directive_id.as_str()))
                })
                .cloned()
        });
        let reuse = existing_order.is_some();
        let next_attempt = task_snapshot.as_ref().and_then(|t| t.attempt).unwrap_or(0) + 1;
        let new_attempt_id = if reuse {
            existing_order
                .as_ref()
                .and_then(|o| o.attempt_id.clone())
                .or_else(|| task_snapshot.as_ref().and_then(|t| t.attempt_id.clone()))
                .unwrap_or_else(|| gen_token("att-rec", u64::from(next_attempt)))
        } else {
            gen_token("att-rec", u64::from(next_attempt))
        };
        let new_run_id = if reuse {
            existing_order
                .as_ref()
                .and_then(|o| o.run_id.clone())
                .or_else(|| task_snapshot.as_ref().and_then(|t| t.run_id.clone()))
                .unwrap_or_else(gen_uuid_v4)
        } else {
            gen_uuid_v4()
        };
        // A queue item has its own sequence number. Retry the unbound effect, not a
        // new execution; only a genuinely new attempt gets a new directive id.
        let directive_id = existing_order.map_or_else(new_directive_id, |order| order.directive_id);

        let team_id = team.id.clone();
        let captain_session_id = team.captain_session_id.clone();
        if let Some(m) = team.find_member_mut(&assignee) {
            m.status = MemberStatus::Working;
            m.spawn_error = None;
        }
        team.runs.insert(tid.clone(), new_run_id.clone());
        if let Some(task) = team.find_task_mut(&tid) {
            if !reuse {
                task.attempt = Some(next_attempt);
            }
            task.attempt_id = Some(new_attempt_id.clone());
            task.run_id = Some(new_run_id.clone());
            // Reset active_since without adding downtime to work_duration_ms. A re-emitted
            // order keeps the original timestamp so recovery is not delayed by its own retry.
            if !reuse {
                task.active_since = Some(now);
            }
            task.updated_at = now;
            let snapshot = task.clone();
            let prompt = build_task_dispatch_prompt(team, &snapshot, &new_attempt_id);
            let recovery_prompt = format!("[Cold recovery retry]\n{prompt}");
            if member.id.is_empty() {
                directives.push(EngineDirective::SpawnMember {
                    directive_id: directive_id.clone(),
                    team_id,
                    captain_session_id,
                    member_name: assignee,
                    role: member.role.unwrap_or_else(|| "teammate".to_string()),
                    provider: member.provider,
                    model: member.model,
                    reasoning_effort: member.reasoning_effort,
                    execution_prompt: member.execution_prompt,
                    role_template_id: member.role_template_id.clone(),
                    skills: member.skills.clone(),
                    route_explicit: member.route_explicit.clone(),
                                        tool_filter: member.tool_filter,
                    initial_prompt: recovery_prompt,
                    task_id: Some(tid),
                    attempt_id: Some(new_attempt_id),
                    run_id: Some(new_run_id),
                });
            } else {
                directives.push(EngineDirective::WakeMember {
                    directive_id: directive_id.clone(),
                    team_id,
                    captain_session_id,
                    member_name: assignee,
                    role: member.role.unwrap_or_else(|| "teammate".to_string()),
                    provider: member.provider,
                    model: member.model,
                    reasoning_effort: member.reasoning_effort,
                    execution_prompt: member.execution_prompt,
                    role_template_id: member.role_template_id.clone(),
                    skills: member.skills.clone(),
                    route_explicit: member.route_explicit.clone(),
                                        tool_filter: member.tool_filter,
                    subagent_id: member.id,
                    task_id: Some(tid),
                    attempt_id: Some(new_attempt_id),
                    run_id: Some(new_run_id),
                    delivery: Delivery::Assign,
                    message: recovery_prompt,
                });
            }
        }
    }

    // Reset any Working member that no longer has an active task.
    let active_assignees: HashSet<String> = team
        .tasks
        .iter()
        .filter(|t| t.status.is_active())
        .filter_map(|t| t.assignee.clone())
        .collect();
    for m in &mut team.members {
        if m.status == MemberStatus::Working && !active_assignees.contains(&m.name) {
            m.status = MemberStatus::Idle;
        }
    }

    // Dispatch any ready Pending tasks whose in-memory directives were lost.
    let sched = schedule_ready_tasks(team);
    directives.extend(sched.directives);

    // Recovery orders also produce bind callbacks: register them before persisting (t28/B1).
    team.note_bind_orders(&directives);
    directives
}

/// Build the structured task dispatch prompt injected into a member's turn, including
/// completed upstream dependency outputs and quality-gate contract fields.
pub fn build_task_dispatch_prompt(team: &TeamState, task: &TeamTask, attempt_id: &str) -> String {
    let mut lines = vec![
        format!("Assigned Team Task: {} — {}", task.id, task.subject),
        format!("Team: {} ({})", team.name, team.id),
        format!("Attempt ID: {attempt_id} (required on agent_teams_update_task)"),
    ];
    if let Some(desc) = &task.description {
        if !desc.trim().is_empty() {
            lines.push(format!("Description:\n{desc}"));
        }
    }
    if let Some(obj) = &task.objective {
        lines.push(format!("Objective: {obj}"));
    }
    if let Some(scope) = &task.in_scope {
        lines.push(format!("In Scope: {}", scope.join(", ")));
    }
    if let Some(out_scope) = &task.out_of_scope {
        lines.push(format!("Out of Scope: {}", out_scope.join(", ")));
    }
    if let Some(acc) = &task.acceptance {
        lines.push(format!("Acceptance Criteria:\n- {}", acc.join("\n- ")));
    }
    if let Some(ver) = &task.verify {
        lines.push(format!("Verify Commands:\n- {}", ver.join("\n- ")));
    }

    // Pass outputs from completed upstream dependencies (UTF-8 safe truncation).
    let mut dep_blocks = Vec::new();
    for dep_id in &task.dependencies {
        if let Some(dep) = team.find_task(dep_id) {
            if let Some(out) = &dep.output {
                let truncated: String = if out.chars().count() > MAX_DEP_OUTPUT_CHARS {
                    let prefix: String = out.chars().take(MAX_DEP_OUTPUT_CHARS).collect();
                    format!(
                        "{prefix}\n...[truncated — inspect workspace files or agent_teams_status for full output]"
                    )
                } else {
                    out.clone()
                };
                dep_blocks.push(format!("- {} ({}): {}", dep.id, dep.subject, truncated));
            }
        }
    }
    if !dep_blocks.is_empty() {
        lines.push(format!(
            "Upstream Dependency Outputs:\n{}",
            dep_blocks.join("\n")
        ));
    }

    lines.push(
        "Update progress with `agent_teams_update_task` passing this `attempt_id`, and notify teammates or `captain` via `agent_teams_send_message` when done."
            .to_string(),
    );

    lines.join("\n\n")
}
