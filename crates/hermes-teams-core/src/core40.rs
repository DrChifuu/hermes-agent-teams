// T40 regressions for execution authority and durable ownership (t40 findings).
// Each test names the finding it pins:
// - HANDOFF-PRE-BIND: a reassign without a verified bind is rejected without mutation.
// - BIND-PROOF-EVICTION: 64+ later proofs/orders of another member never evict live authority.
// - IDLE-REVOKE: reconfiguring an idle member cancels its live SID and reconciles its exit once.

fn t40_team(engine: &TeamEngine, idle: bool) -> TeamState {
    let mut input = serde_json::json!({
        "name": "t40",
        "captainSessionId": "cap",
        "approval": "automatic",
        "members": [{"name": "a"}, {"name": "b"}]
    });
    if !idle {
        input["tasks"] = serde_json::json!([{"subject": "work", "assignee": "a"}]);
    }
    engine
        .create_team(serde_json::from_value(input).unwrap())
        .unwrap()
        .team
}

fn t40_bind(engine: &TeamEngine, team: &TeamState) -> TeamState {
    let order = team
        .bind_orders
        .values()
        .find(|o| o.member == "a")
        .expect("spawn order for a")
        .clone();
    engine
        .bind_member_run_with_directive(
            &team.id,
            "a",
            "a-sid",
            order.run_id.as_deref(),
            Some("cap"),
            order.task_id.as_deref(),
            order.attempt_id.as_deref(),
            Some(&order.directive_id),
            None,
            None,
        )
        .unwrap()
        .team
}

fn t40_reassign() -> ReassignTaskInput {
    serde_json::from_value(serde_json::json!({
        "teamId": "t40",
        "taskId": "t1",
        "assignee": "b"
    }))
    .unwrap()
}

/// A handoff requested before the owner's bind callback has no durable proof that A was
/// launched, so it cannot prove a cancel was delivered. It must be refused without touching
/// `reassigning`/`pending_handoffs`, and accepted once the bind is on disk.
#[test]
fn t40_handoff_pre_bind_is_rejected_without_mutation() {
    let (_d, engine) = make_engine();
    let team = t40_team(&engine, false);
    let before = engine.store().load_team(&team.id).unwrap();

    let err = engine.reassign_task(&t40_reassign()).unwrap_err();
    assert!(
        err.to_string().contains("verified bind") || err.to_string().contains("was not launched"),
        "unexpected error: {err}"
    );
    assert_eq!(
        before,
        engine.store().load_team(&team.id).unwrap(),
        "a refused handoff must not persist reassigning/pending_handoffs"
    );

    let bound = t40_bind(&engine, &team);
    assert_eq!(bound.members[0].id, "a-sid");
    let out = engine.reassign_task(&t40_reassign()).unwrap();
    assert_eq!(out.directives.len(), 1, "one cancel for the live owner");
    assert!(matches!(
        &out.directives[0],
        EngineDirective::CancelMember { subagent_id, .. } if subagent_id == "a-sid"
    ));
    let persisted = engine.store().load_team(&team.id).unwrap();
    assert_eq!(persisted.pending_handoffs.get("t1"), Some(&"b".to_string()));
}

/// The handoff completes only on the owner's confirmed exit, and a replayed terminal never
/// assigns B twice.
#[test]
fn t40_handoff_closes_once() {
    let (_d, engine) = make_engine();
    let team = t40_team(&engine, false);
    let bound = t40_bind(&engine, &team);
    let proof = bound.bind_evidence[0].clone();
    {
        let reassigned = engine.reassign_task(&t40_reassign()).unwrap();
        let cancel_ids: Vec<String> = reassigned
            .directives
            .iter()
            .filter(|d| {
                matches!(
                    d,
                    EngineDirective::CancelMember { subagent_id, .. } if subagent_id == "a-sid"
                )
            })
            .map(|d| d.directive_id().to_string())
            .collect();
        assert_eq!(cancel_ids.len(), 1);
        let acked = engine.ack_effect_outbox(&team.id, &cancel_ids).unwrap();
        assert_eq!(acked, 1);
    }

    let first = engine
        .confirm_terminal(&team.id, "cap", proof.clone(), "timeout")
        .unwrap();
    assert_eq!(first.extra["terminalApplied"], true);
    assert_eq!(first.team.tasks[0].assignee.as_deref(), Some("b"));
    assert!(first.team.pending_handoffs.is_empty());
    let assigns = first
        .directives
        .iter()
        .filter(|d| {
            matches!(
                d,
                EngineDirective::SpawnMember { member_name, .. }
                    | EngineDirective::WakeMember { member_name, .. }
                    if member_name == "b"
            )
        })
        .count();
    assert_eq!(
        assigns, 1,
        "B must be launched exactly once after the terminal"
    );

    // t48/REVOCATION-OUTBOX: the assign to B is durable before the queue is touched. Until it
    // is acknowledged, a replayed terminal re-emits the same effect instead of an empty list;
    // after the ACK, the replay is a pure no-op.
    let assign = first
        .directives
        .iter()
        .find(
            |d| matches!(d, EngineDirective::SpawnMember { member_name, .. } if member_name == "b"),
        )
        .expect("assign to b")
        .directive_id()
        .to_string();
    assert!(
        first
            .team
            .effect_outbox
            .iter()
            .any(|d| d.directive_id() == assign),
        "the assign to B must be persisted in the effect outbox"
    );
    let pending = engine
        .confirm_terminal(&team.id, "cap", proof.clone(), "timeout")
        .unwrap();
    assert_eq!(pending.directives.len(), 1, "unacked effects are replayed");
    assert_eq!(pending.directives[0].directive_id(), assign);

    engine
        .ack_effect_outbox(&team.id, std::slice::from_ref(&assign))
        .unwrap();
    let replay = engine
        .confirm_terminal(&team.id, "cap", proof, "timeout")
        .unwrap();
    assert_eq!(replay.extra["terminalApplied"], true);
    assert!(
        replay.directives.is_empty(),
        "replay must not re-dispatch B"
    );
}

/// 68 accepted binds of another member (each followed by a reconfiguration) must not evict the
/// proof of A's live execution: the reassign and terminal of A still work afterwards.
#[test]
fn t40_bind_evidence_keeps_live_authority() {
    let (_d, engine) = make_engine();
    let team = t40_team(&engine, false);
    let bound = t40_bind(&engine, &team);
    let proof = bound.bind_evidence[0].clone();

    for i in 0..68 {
        engine
            .bind_member_run_with_directive(
                &team.id,
                "b",
                &format!("sid-b-{i}"),
                None,
                Some("cap"),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        engine
            .update_member(
                serde_json::from_value(serde_json::json!({
                    "teamId": "t40",
                    "name": "b",
                    "model": format!("m-{i}")
                }))
                .unwrap(),
            )
            .unwrap();
    }

    let loaded = engine.store().load_team(&team.id).unwrap();
    assert!(
        loaded
            .bind_evidence
            .iter()
            .any(|e| e.subagent_id == "a-sid" && e.directive_id == proof.directive_id),
        "A's live proof was evicted by B's history"
    );
    assert_eq!(
        engine
            .reassign_task(&t40_reassign())
            .unwrap()
            .directives
            .len(),
        1
    );
    let ack = engine
        .confirm_terminal(&team.id, "cap", proof, "timeout")
        .unwrap();
    assert_eq!(ack.team.tasks[0].assignee.as_deref(), Some("b"));
}

/// 270 further launch orders do not evict the pending order that A's callback must match, even
/// after the team is persisted and reloaded.
#[test]
fn t40_bind_orders_keep_pending_authority() {
    let (_d, engine) = make_engine();
    let mut team = t40_team(&engine, false);
    let mut order = team.bind_orders.values().next().unwrap().clone();
    order.issued_at = 0;
    team.bind_orders
        .insert(order.directive_id.clone(), order.clone());
    for i in 0..270 {
        order.directive_id = format!("later-{i}");
        order.member = "b".into();
        order.issued_at = 1;
        team.bind_orders
            .insert(order.directive_id.clone(), order.clone());
    }
    team.note_bind_orders(&[]);
    engine.store().save_team(&team).unwrap();

    let loaded = engine.store().load_team(&team.id).unwrap();
    assert!(
        loaded
            .bind_orders
            .values()
            .any(|o| o.member == "a" && o.directive_id != "later-0"),
        "A's pending order was evicted"
    );
    assert_eq!(t40_bind(&engine, &loaded).members[0].id, "a-sid");
}

/// `update_member` on an idle member must cancel the still-live SID, and the child's late exit
/// reconciles exactly once without producing a spawn error on the new generation.
#[test]
fn t40_idle_revoke_cancels_and_reconciles_once() {
    let (_d, engine) = make_engine();
    let team = t40_team(&engine, true);
    let bound = t40_bind(&engine, &team);
    assert_eq!(bound.members[0].status, MemberStatus::Idle);
    let proof = bound.bind_evidence[0].clone();

    let out = engine
        .update_member(
            serde_json::from_value(serde_json::json!({
                "teamId": "t40",
                "name": "a",
                "model": "replacement"
            }))
            .unwrap(),
        )
        .unwrap();
    assert!(
        out.directives.iter().any(|d| matches!(
            d,
            EngineDirective::CancelMember { subagent_id, .. } if subagent_id == "a-sid"
        )),
        "idle live SID was not cancelled"
    );
    let persisted = engine.store().load_team(&team.id).unwrap();
    assert_eq!(
        persisted.members[0].revoked_subagent_id.as_deref(),
        Some("a-sid")
    );

    for _ in 0..2 {
        let ack = engine
            .confirm_terminal(&team.id, "cap", proof.clone(), "timeout")
            .unwrap();
        assert_eq!(ack.extra["terminalApplied"], true);
        assert!(ack.team.members[0].spawn_error.is_none());
        assert!(ack.team.members[0].id.is_empty());
    }

    // A later generation must not be closed by the old SID's proof.
    let rebound = engine
        .bind_member_run_with_directive(
            &team.id,
            "a",
            "a-sid-2",
            None,
            Some("cap"),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(rebound.team.members[0].bind_generation, 2);
    let stale = engine
        .confirm_terminal(
            &team.id,
            "cap",
            proof,
            "late exit of the revoked generation",
        )
        .unwrap();
    assert_eq!(stale.extra["ignored"], true);
    assert_eq!(stale.team.members[0].id, "a-sid-2");
}

/// t43: the 64/256 caps are history bounds, never authority bounds — and once the surplus is
/// reconciled the vector returns under the cap instead of staying unbounded (T40 limit).
#[test]
fn t43_bind_evidence_returns_under_the_cap() {
    let (_d, engine) = make_engine();
    let team = t40_team(&engine, false);
    let bound = t40_bind(&engine, &team);
    let proof = bound.bind_evidence[0].clone();
    for i in 0..80 {
        engine
            .bind_member_run_with_directive(
                &team.id,
                "b",
                &format!("sid-b-{i}"),
                None,
                Some("cap"),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
    }
    let loaded = engine.store().load_team(&team.id).unwrap();
    assert!(
        loaded
            .bind_evidence
            .iter()
            .any(|e| e.directive_id == proof.directive_id && e.subagent_id == "a-sid"),
        "live authority survives the cap pressure"
    );
    assert!(
        loaded.bind_evidence.len() <= 64,
        "reconciled history must fall back under the cap, got {}",
        loaded.bind_evidence.len()
    );
}

/// t44/BIND-RETENTION — the cap must be enforced with stable indices and never evict the proof
/// of a live execution, even when history and authority are interleaved. Previous tests never
/// produced accepted binds (they omitted the run/task tuple and every call returned
/// `ignored:missing_run_id`), so the shifting-index bug in `prune_bind_evidence` was invisible.
#[test]
fn t44_prune_keeps_live_authority_with_interleaved_binds() {
    let (_d, engine) = make_engine();
    let mut tasks = vec![serde_json::json!({"subject": "a-work", "assignee": "a"})];
    for i in 1..=90 {
        tasks.push(serde_json::json!({"subject": format!("b-{i}"), "assignee": "b"}));
    }
    let team = engine
        .create_team(
            serde_json::from_value(serde_json::json!({
                "name": "t44",
                "captainSessionId": "cap",
                "approval": "automatic",
                "members": [{"name": "a"}, {"name": "b"}],
                "tasks": tasks,
            }))
            .unwrap(),
        )
        .unwrap()
        .team;

    let loaded = engine.store().load_team(&team.id).unwrap();
    let a_order = loaded
        .bind_orders
        .values()
        .find(|o| o.member == "a")
        .expect("spawn order for a")
        .clone();
    let bound = engine
        .bind_member_run_with_directive(
            &team.id,
            "a",
            "a-sid",
            a_order.run_id.as_deref(),
            Some("cap"),
            a_order.task_id.as_deref(),
            a_order.attempt_id.as_deref(),
            Some(&a_order.directive_id),
            None,
            None,
        )
        .unwrap()
        .team;
    let a_proof = bound
        .bind_evidence
        .iter()
        .find(|e| e.member == "a")
        .expect("proof of a")
        .clone();

    let mut accepted = 0usize;
    for i in 0..90 {
        let current = engine.store().load_team(&team.id).unwrap();
        let Some(task) = current
            .tasks
            .iter()
            .find(|t| t.assignee.as_deref() == Some("b") && t.status.is_active())
            .cloned()
        else {
            break;
        };
        let Some(order) = current
            .bind_orders
            .values()
            .find(|o| {
                o.member == "b"
                    && o.task_id.as_deref() == Some(task.id.as_str())
                    && o.attempt_id == task.attempt_id
            })
            .cloned()
        else {
            break;
        };
        let out = engine
            .bind_member_run_with_directive(
                &team.id,
                "b",
                &format!("b-sid-{i}"),
                order.run_id.as_deref(),
                Some("cap"),
                order.task_id.as_deref(),
                order.attempt_id.as_deref(),
                Some(&order.directive_id),
                order.previous_subagent_id.as_deref(),
                None,
            )
            .unwrap();
        assert!(
            out.extra.get("ignored").is_none(),
            "bind {i} was ignored: {:?}",
            out.extra
        );
        accepted += 1;
        let attempt_id = task
            .attempt_id
            .clone()
            .expect("claimed task has an attempt");
        engine
            .update_task(
                UpdateTaskInput {
                    team_id: team.id.clone(),
                    task_id: task.id.clone(),
                    actor: "b".to_string(),
                    attempt_id: Some(attempt_id),
                    status: TaskStatus::Completed,
                    output: Some(format!("b work {i}")),
                    verdict: None,
                    findings: None,
                    changed_paths: None,
                    acceptance_results: None,
                    commands_run: None,
                },
                None,
            )
            .unwrap();
    }
    assert!(
        accepted >= 70,
        "the loop must really exceed the 64-entry cap, got {accepted}"
    );

    let final_state = engine.store().load_team(&team.id).unwrap();
    assert!(
        final_state.bind_evidence.len() <= 64,
        "reconciled history must stay under the cap, got {}",
        final_state.bind_evidence.len()
    );
    assert!(
        final_state
            .bind_evidence
            .iter()
            .any(|e| e.subagent_id == a_proof.subagent_id && e.directive_id == a_proof.directive_id),
        "A's live proof was evicted by interleaved history (shifting-index prune)"
    );
    assert!(
        final_state
            .bind_evidence
            .iter()
            .any(|e| e.member == "a" && e.task_id.is_some()),
        "A's task-scoped proof must survive pressure"
    );
}

/// t44/HANDOFF-PREVIOUS-SID — a member that still carries the SID of a *previous* execution
/// cannot authorize a handoff for a new task: absence from the queue is not proof of no launch.
#[test]
fn t44_handoff_rejects_previous_sid_without_task_scoped_proof() {
    let (_d, engine) = make_engine();
    let mut tasks = vec![serde_json::json!({"subject": "old", "assignee": "a"})];
    tasks.push(serde_json::json!({"subject": "new", "assignee": "a"}));
    let team = engine
        .create_team(
            serde_json::from_value(serde_json::json!({
                "name": "t44h",
                "captainSessionId": "cap",
                "approval": "automatic",
                "members": [{"name": "a"}, {"name": "b"}],
                "tasks": tasks,
            }))
            .unwrap(),
        )
        .unwrap()
        .team;
    let loaded = engine.store().load_team(&team.id).unwrap();
    let order = loaded
        .bind_orders
        .values()
        .find(|o| o.member == "a")
        .unwrap()
        .clone();
    engine
        .bind_member_run_with_directive(
            &team.id,
            "a",
            "a-sid",
            order.run_id.as_deref(),
            Some("cap"),
            order.task_id.as_deref(),
            order.attempt_id.as_deref(),
            Some(&order.directive_id),
            None,
            None,
        )
        .unwrap();

    // Close the first task so the scheduler claims the second one for A. At this point the
    // member still carries the SID of the *previous* task's execution and the new attempt has
    // no bind proof yet: exactly the window the finding describes.
    let first_attempt = engine
        .store()
        .load_team(&team.id)
        .unwrap()
        .find_task("t1")
        .unwrap()
        .attempt_id
        .clone()
        .unwrap();
    engine
        .update_task(
            UpdateTaskInput {
                team_id: team.id.clone(),
                task_id: "t1".to_string(),
                actor: "a".to_string(),
                attempt_id: Some(first_attempt),
                status: TaskStatus::Completed,
                output: Some("old".into()),
                verdict: None,
                findings: None,
                changed_paths: None,
                acceptance_results: None,
                commands_run: None,
            },
            None,
        )
        .unwrap();
    let claimed = engine.store().load_team(&team.id).unwrap();
    assert_eq!(claimed.find_task("t2").unwrap().status, TaskStatus::Claimed);
    assert_eq!(claimed.find_member("a").unwrap().id, "a-sid");

    // The member keeps a live SID, but the handoff targets the *second* task, for which there
    // is no task-scoped proof: it must be refused without mutating, exactly like a pre-bind.
    let before = engine.store().load_team(&team.id).unwrap();
    let err = engine
        .reassign_task(
            &serde_json::from_value(serde_json::json!({
                "teamId": team.id.clone(),
                "taskId": "t2",
                "assignee": "b"
            }))
            .unwrap(),
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("task-scoped bind proof"),
        "unexpected error: {err}"
    );
    assert_eq!(
        before,
        engine.store().load_team(&team.id).unwrap(),
        "a refused handoff must not persist reassigning/pending_handoffs"
    );
}

/// t48/CONTINUATION-EXHAUSTION — the continuation cap never evicts live authority. Records
/// are bounded by live attempts, so 300 of them survive the prune that runs on every insert;
/// evicting by count would drop an `exhausted` flag (allowing a third launch) or the replay
/// id of a second exit under pressure from another member.
#[test]
fn t48_continuation_cap_never_evicts_live_authority() {
    use crate::types::{ContinuationRecord, MAX_CONTINUATIONS};

    let count = MAX_CONTINUATIONS + 44;
    let tasks: Vec<serde_json::Value> = (0..count)
        .map(|i| {
            serde_json::json!({
                "id": format!("c{i}"),
                "subject": format!("live-{i}"),
                "status": "in_progress",
                "assignee": "a",
                "attempt": 1,
                "attemptId": format!("att-{i}"),
                "createdAt": 1,
                "updatedAt": 1
            })
        })
        .collect();
    let mut team: TeamState = serde_json::from_value(serde_json::json!({
        "id": "t48c",
        "name": "t48c",
        "captainSessionId": "cap",
        "createdAt": 1,
        "phase": "running",
        "members": [{"id": "", "name": "a", "status": "working", "joinedAt": 0}],
        "tasks": tasks
    }))
    .unwrap();
    let mut records = Vec::new();
    for (i, task) in team.tasks.iter_mut().enumerate() {
        let run = format!("run-{i}");
        task.run_id = Some(run.clone());
        records.push((task.id.clone(), format!("att-{i}"), run));
    }
    for (i, (tid, aid, run)) in records.iter().enumerate() {
        team.runs.insert(tid.clone(), run.clone());
        team.continuations.insert(
            ContinuationRecord::key(tid, aid),
            ContinuationRecord {
                directive_id: format!("dir-{i}"),
                member: "a".to_string(),
                run_id: Some(run.clone()),
                subagent_id: Some("sid-a".to_string()),
                emitted: 1,
                exhausted: i % 2 == 0,
                updated_at: i as u64,
            },
        );
    }
    assert_eq!(team.continuations.len(), count);
    team.prune_continuations();
    assert_eq!(
        team.continuations.len(),
        count,
        "live continuation authority must never be pruned by count"
    );
    assert!(
        team.continuations.values().any(|r| r.exhausted),
        "the exhausted flag of a live attempt must survive"
    );
}

/// t48/BIND-RETENTION — a Removed member keeps its last SID but no longer executes, so its
/// stale proof must not pin history above the cap via the "current binding" predicate.
#[test]
fn t48_prune_drops_removed_member_stale_binding() {
    let (_d, engine) = make_engine();
    let mut tasks = vec![serde_json::json!({"subject": "a-work", "assignee": "a"})];
    for i in 1..=85 {
        tasks.push(serde_json::json!({"subject": format!("b-{i}"), "assignee": "b"}));
    }
    let team = engine
        .create_team(
            serde_json::from_value(serde_json::json!({
                "name": "t48r",
                "captainSessionId": "cap",
                "approval": "automatic",
                "members": [{"name": "a"}, {"name": "b"}],
                "tasks": tasks,
            }))
            .unwrap(),
        )
        .unwrap()
        .team;
    let loaded = engine.store().load_team(&team.id).unwrap();
    let order = loaded
        .bind_orders
        .values()
        .find(|o| o.member == "a")
        .expect("spawn order for a")
        .clone();
    let bound = engine
        .bind_member_run_with_directive(
            &team.id,
            "a",
            "a-sid",
            order.run_id.as_deref(),
            Some("cap"),
            order.task_id.as_deref(),
            order.attempt_id.as_deref(),
            Some(&order.directive_id),
            None,
            None,
        )
        .unwrap()
        .team;
    assert!(bound.bind_evidence.iter().any(|e| e.member == "a"));
    engine.remove_member(&team.id, "a").unwrap();
    let removed = engine.store().load_team(&team.id).unwrap();
    let member_a = removed.find_member("a").unwrap();
    assert_eq!(member_a.status, MemberStatus::Removed);
    assert_eq!(member_a.id, "a-sid", "Removed keeps the stale SID");

    // Real accepted binds of b (each with its own order, attempt, run and SID) interleaved
    // with completions: every call runs the prune above the 64-entry cap.
    let mut accepted = 0usize;
    for i in 0..80 {
        let current = engine.store().load_team(&team.id).unwrap();
        let Some(task) = current
            .tasks
            .iter()
            .find(|t| t.assignee.as_deref() == Some("b") && t.status.is_active())
            .cloned()
        else {
            break;
        };
        let Some(b_order) = current
            .bind_orders
            .values()
            .find(|o| {
                o.member == "b"
                    && o.task_id.as_deref() == Some(task.id.as_str())
                    && o.attempt_id == task.attempt_id
            })
            .cloned()
        else {
            break;
        };
        let out = engine
            .bind_member_run_with_directive(
                &team.id,
                "b",
                &format!("sid-b-{i}"),
                b_order.run_id.as_deref(),
                Some("cap"),
                b_order.task_id.as_deref(),
                b_order.attempt_id.as_deref(),
                Some(&b_order.directive_id),
                b_order.previous_subagent_id.as_deref(),
                None,
            )
            .unwrap();
        assert!(
            out.extra.get("ignored").is_none(),
            "bind {i} was ignored: {:?}",
            out.extra
        );
        accepted += 1;
        let attempt_id = task
            .attempt_id
            .clone()
            .expect("claimed task has an attempt");
        engine
            .update_task(
                UpdateTaskInput {
                    team_id: team.id.clone(),
                    task_id: task.id.clone(),
                    actor: "b".to_string(),
                    attempt_id: Some(attempt_id),
                    status: TaskStatus::Completed,
                    output: Some(format!("b work {i}")),
                    verdict: None,
                    findings: None,
                    changed_paths: None,
                    acceptance_results: None,
                    commands_run: None,
                },
                None,
            )
            .unwrap();
    }
    assert!(
        accepted >= 70,
        "the loop must really exceed the cap, got {accepted}"
    );
    let final_state = engine.store().load_team(&team.id).unwrap();
    assert!(
        final_state.bind_evidence.len() <= 64,
        "reconciled history must stay under the cap, got {}",
        final_state.bind_evidence.len()
    );
    assert!(
        !final_state.bind_evidence.iter().any(|e| e.member == "a"),
        "a stale proof of a Removed member must not be protected by its old SID"
    );
}

/// t48/RECOVER-FALSE-SUCCESS — a second recovery pass for the same stranded attempt retries
/// the exact attempt/run it already issued instead of fabricating a new generation. The
/// effect id stays stable across deliveries.
#[test]
fn t48_recovery_reemits_the_same_ids() {
    let (_d, engine) = make_engine();
    let team = t40_team(&engine, false);
    let mut state = engine.store().load_team(&team.id).unwrap();
    state.bind_orders.clear();
    let empty = std::collections::HashSet::new();

    let first = crate::scheduler::recover_stranded_tasks_filtered(&mut state, &empty, &empty);
    assert_eq!(first.len(), 1, "one stranded execution");
    let attempt = state.tasks[0].attempt_id.clone().expect("attempt");
    let run = state.tasks[0].run_id.clone().expect("run");

    let second = crate::scheduler::recover_stranded_tasks_filtered(&mut state, &empty, &empty);
    assert_eq!(second.len(), 1);
    assert_eq!(state.tasks[0].attempt_id.as_deref(), Some(attempt.as_str()));
    assert_eq!(state.tasks[0].run_id.as_deref(), Some(run.as_str()));
    assert_eq!(
        second[0].directive_id(),
        first[0].directive_id(),
        "an unbound effect must keep its id"
    );
}
#[test]
fn t49_previous_sid_does_not_hide_assign() {
    let (_d, e) = make_engine();
    let mut team = t40_team(&e, false);
    team.members[0].id = "prior".into();
    let order = team
        .bind_orders
        .values()
        .next()
        .unwrap()
        .directive_id
        .clone();
    let dirs = crate::scheduler::recover_stranded_tasks_filtered(
        &mut team,
        &["prior".into()].into(),
        &std::collections::HashSet::<String>::new(),
    );
    assert_eq!(dirs.len(), 1);
    assert_eq!(dirs[0].directive_id(), order);
}
#[test]
fn t49_relaunch_is_durable() {
    let (_d, e) = make_engine();
    let team = t40_team(&e, false);
    let out = e
        .update_member(
            serde_json::from_value(
                serde_json::json!({"teamId":team.id,"name":"a","model":"replacement"}),
            )
            .unwrap(),
        )
        .unwrap();
    assert!(!out.directives.is_empty());
    let disk = e.store().load_team(&team.id).unwrap();
    for dir in out.directives {
        assert!(disk.effect_outbox.contains(&dir));
    }
}
#[test]
fn t49_scan_fails_closed() {
    let (_d, e) = make_engine();
    let team = t40_team(&e, false);
    std::fs::write(e.store().root().join(&team.id).join("team.json"), b"{").unwrap();
    assert!(e.store().list_active_teams().is_err());
}
#[test]
fn t49_sync_after_rename() {
    let (_d, e) = make_engine();
    let mut team = t40_team(&e, false);
    team.name = "visible".into();
    crate::store::fault::arm(crate::store::fault::Fault::SyncDir);
    let result = e.store().save_team(&team);
    assert_eq!(e.store().load_team(&team.id).unwrap().name, "visible");
    assert!(result.is_err());
}
#[test]
fn t49_directory_open_after_rename() {
    let (_d, e) = make_engine();
    let mut team = t40_team(&e, false);
    team.name = "visible".into();
    crate::store::fault::arm(crate::store::fault::Fault::OpenDir);
    let result = e.store().save_team(&team);
    assert_eq!(e.store().load_team(&team.id).unwrap().name, "visible");
    assert!(result.is_err());
    e.store().save_team(&team).expect("transient fault clears");
}
#[test]
fn t60_multi() {
    let (_dir, e) = make_engine();
    let mut x = t40_team(&e, false);
    x.tasks.clear();
    x.members.truncate(1);
    x.members[0].id = String::from("member-1");
    x.members[0].bind_generation = 7;
    let member_name = x.members[0].name.clone();
    let member_id = x.members[0].id.clone();
    let member_gen = x.members[0].bind_generation;

    x.bind_evidence = (0..68usize)
        .map(|i| {
            let (sid, who, gen) = match i {
                1 => (member_id.clone(), member_name.clone(), member_gen),
                4 => (
                    format!("old-sid-{i}"),
                    member_name.clone(),
                    member_gen.wrapping_add(1),
                ),
                _ => (
                    format!("old-sid-{i}"),
                    format!("other-{i}"),
                    member_gen.wrapping_add(1),
                ),
            };

            serde_json::from_value(serde_json::json!({
                "directiveId": format!("proof-{i:02}"),
                "subagentId": sid,
                "member": who,
                "boundAt": 1_000u64 + i as u64,
                "generation": gen,
            }))
            .unwrap()
        })
        .collect();

    crate::operations::prune_bind_evidence(&mut x);

    let expected_kept: Vec<String> = (0..68usize)
        .filter(|i| !matches!(i, 0 | 2 | 3 | 5))
        .map(|i| format!("proof-{i:02}"))
        .collect();
    let expected_dropped = ["proof-00", "proof-02", "proof-03", "proof-05"];

    let actual_kept: Vec<String> = x
        .bind_evidence
        .iter()
        .map(|p| p.directive_id.clone().expect("proof key"))
        .collect();

    assert_eq!(x.bind_evidence.len(), 64);
    assert_eq!(actual_kept, expected_kept);
    for dropped in expected_dropped {
        assert!(!actual_kept.iter().any(|k| k == dropped));
    }
}
