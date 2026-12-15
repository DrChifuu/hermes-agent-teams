// T40 regressions for the daemon's durable emission path (LEASE-PERSIST-FAILURE).
// The queue file lives inside the test workspace so a directory squatting on the atomic
// temp path (`.json.tmp`) makes every fsync/rename fail deterministically.

fn t40_state(ws: &std::path::Path) -> AppState {
    AppState::new_with_queue_path(
        AuthMode::Legacy,
        ws.to_path_buf(),
        TeamsConfig::default(),
        Some(ws.join("agent-teams-directives.json")),
    )
}

fn t40_team_with_bound_idle_member(state: &AppState, ws: &std::path::Path) {
    state.with_engine(ws, |engine| {
        let team = engine
            .create_team(
                serde_json::from_value(json!({
                    "name": "t40",
                    "captainSessionId": "cap",
                    "approval": "automatic",
                    "members": [{"name": "a"}],
                    "tasks": [{"subject": "work", "assignee": "a"}]
                }))
                .unwrap(),
            )
            .unwrap()
            .team;
        let order = team.bind_orders.values().next().unwrap().clone();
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
    });
}

fn t40_continuation_id(state: &AppState, ws: &std::path::Path) -> String {
    state.with_engine(ws, |engine| {
        engine
            .store()
            .load_team("t40")
            .unwrap()
            .bind_orders
            .into_values()
            .find(|o| o.kind == "continuation")
            .expect("durable continuation order")
            .directive_id
    })
}

/// A failed enqueue must not lease the directive and must answer an error; the continuation
/// stays durable in `team.json`, so after a restart the same `/activity` post re-emits the
/// exact same directive id once (no loss, no duplicate).
#[tokio::test]
async fn t40_activity_persist_failure_is_recoverable() {
    let ws = temp_workspace();
    let state = t40_state(&ws);
    t40_team_with_bound_idle_member(&state, &ws);
    let post = |st: AppState| {
        let ws = ws.clone();
        async move {
            post_activity_handler(
                State(st),
                HeaderMap::new(),
                Json(
                    serde_json::from_value(json!({
                        "workspace": ws,
                        "teamId": "t40",
                        "member": "a",
                        "subagentId": "a-sid",
                        "kind": "completed",
                        "summary": "done"
                    }))
                    .unwrap(),
                ),
            )
            .await
        }
    };

    let block = ws.join("agent-teams-directives.json.tmp");
    std::fs::create_dir(&block).unwrap();
    assert!(
        post(state.clone()).await.is_err(),
        "failed persist must not answer ok"
    );
    assert!(
        state.lease_directives(None, None, 10).is_empty(),
        "an unpersisted directive must never be leased"
    );
    let did = t40_continuation_id(&state, &ws);

    drop(state);
    std::fs::remove_dir(&block).unwrap();
    let state = t40_state(&ws);
    assert!(state.lease_directives(None, None, 10).is_empty());
    assert!(
        post(state.clone()).await.is_ok(),
        "retry after restart must succeed"
    );
    let leased = state.lease_directives(None, None, 10);
    assert_eq!(leased.len(), 1, "exactly one continuation after the retry");
    assert_eq!(leased[0].directive.directive_id(), did);

    // The same event replayed while the order is durable re-emits the identical id, which the
    // durable dedup window turns into a no-op: still exactly one queued effect on disk.
    assert!(post(state.clone()).await.is_ok());
    let raw = std::fs::read_to_string(ws.join("agent-teams-directives.json")).unwrap();
    let saved: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        saved["directives"].as_array().unwrap().len(),
        1,
        "replay must not duplicate the queued continuation"
    );

    drop(state);
    std::fs::remove_dir_all(&ws).unwrap();
}

/// An ACK that cannot be fsynced must answer an error and keep the item leased; after a
/// restart the item is redelivered, then the ACK succeeds exactly once.
#[tokio::test]
async fn t40_ack_persist_failure_is_retryable() {
    let ws = temp_workspace();
    let state = t40_state(&ws);
    state
        .enqueue_directives(
            &ws,
            vec![EngineDirective::WakeCaptain {
                directive_id: "d1".into(),
                team_id: "t40".into(),
                captain_session_id: "cap".into(),
                message: "hi".into(),
            }],
        )
        .expect("initial enqueue");
    let id = state.lease_directives(None, None, 10)[0].id;

    let block = ws.join("agent-teams-directives.json.tmp");
    std::fs::create_dir(&block).unwrap();
    let ack = |st: AppState| async move {
        ack_directives_handler(
            State(st),
            HeaderMap::new(),
            Json(AckDirectivesBody { ids: vec![id] }),
        )
        .await
    };
    assert!(
        ack(state.clone()).await.is_err(),
        "failed persist must not report success"
    );
    drop(state);
    std::fs::remove_dir(&block).unwrap();

    let state = t40_state(&ws);
    let lease = state.lease_directives(None, None, 10);
    assert_eq!(lease.len(), 1);
    assert_eq!(lease[0].id, id);
    assert_eq!(ack(state.clone()).await.unwrap().0["acked"], 1);
    drop(state);
    assert!(
        t40_state(&ws).lease_directives(None, None, 10).is_empty(),
        "an acknowledged directive must not survive restart"
    );
    std::fs::remove_dir_all(&ws).unwrap();
}

/// t43/ACK-RESTART — leases are memory-only, so an ACK that crosses a daemon restart used to
/// find an unleased item, answer `acked:0` and strand the effect forever (the bridge had
/// already journaled it and never repeats the effect). The durable delivery marker keeps the
/// item drainable, while an effect that was never delivered still cannot be acknowledged.
#[tokio::test]
async fn t43_ack_after_restart_drains_a_delivered_item() {
    let ws = temp_workspace();
    let state = t40_state(&ws);
    let directive = |id: &str| EngineDirective::WakeCaptain {
        directive_id: id.into(),
        team_id: "t43".into(),
        captain_session_id: "cap".into(),
        message: "hi".into(),
    };
    state
        .enqueue_directives(&ws, vec![directive("d1"), directive("d2")])
        .expect("initial enqueue");
    let ids: Vec<u64> = state
        .lease_directives(None, None, 10)
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(ids.len(), 2, "both effects were delivered");
    drop(state);

    // Restart: leases are memory-only, the delivery proof is not.
    let state = t40_state(&ws);
    let ack = |st: AppState, id: u64| async move {
        ack_directives_handler(
            State(st),
            HeaderMap::new(),
            Json(AckDirectivesBody { ids: vec![id] }),
        )
        .await
        .unwrap()
        .0["acked"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(
        ack(state.clone(), ids[0]).await,
        1,
        "a delivered effect must stay acknowledgeable across a restart"
    );
    state
        .enqueue_directives(&ws, vec![directive("d3")])
        .expect("enqueue undelivered effect");
    let raw = std::fs::read_to_string(ws.join("agent-teams-directives.json")).unwrap();
    let saved: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let queued: Vec<u64> = saved["directives"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_u64().unwrap())
        .collect();
    assert_eq!(queued.len(), 2);
    let never_delivered = *queued.iter().max().unwrap();
    assert_eq!(
        ack(state.clone(), never_delivered).await,
        0,
        "an effect that was never handed to a consumer must not be drained by an ACK"
    );
    drop(state);

    let restarted = t40_state(&ws);
    let left: Vec<u64> = restarted
        .lease_directives(None, None, 10)
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(
        left,
        vec![ids[1], never_delivered],
        "only undelivered or unacknowledged effects survive"
    );
    std::fs::remove_dir_all(&ws).unwrap();
}

// ---------------------------------------------------------------------------
// t44 — findings of review t44 (round 2 of the Ferris eco audit)
// ---------------------------------------------------------------------------

async fn t44_post(
    state: AppState,
    ws: std::path::PathBuf,
    sid: &str,
) -> Result<Json<serde_json::Value>, ApiError> {
    post_activity_handler(
        State(state),
        HeaderMap::new(),
        Json(
            serde_json::from_value(json!({
                "workspace": ws,
                "teamId": "t40",
                "member": "a",
                "subagentId": sid,
                "kind": "completed",
                "summary": "turn over"
            }))
            .unwrap(),
        ),
    )
    .await
}

async fn t44_ack(state: AppState, ids: Vec<u64>) -> Result<Json<serde_json::Value>, ApiError> {
    ack_directives_handler(
        State(state),
        HeaderMap::new(),
        Json(AckDirectivesBody { ids }),
    )
    .await
}

fn t44_effects(state: &AppState) -> Vec<EngineDirective> {
    state
        .lease_directives(None, None, 10)
        .into_iter()
        .map(|item| item.directive)
        .collect()
}

fn t44_launches(effects: &[EngineDirective]) -> usize {
    effects
        .iter()
        .filter(|d| {
            matches!(
                d,
                EngineDirective::WakeMember { .. } | EngineDirective::SpawnMember { .. }
            )
        })
        .count()
}

/// t44/CONTINUATION-EXHAUSTION — the second exit of one attempt must fail the task instead of
/// granting a third turn, even after >256 launch orders of another execution pushed the
/// continuation out of the (prunable) bind-order history and after a daemon restart.
#[tokio::test]
async fn t44_continuation_survives_prunable_pressure_and_exhausts() {
    let ws = temp_workspace();
    let state = t40_state(&ws);
    t40_team_with_bound_idle_member(&state, &ws);

    let first = t44_post(state.clone(), ws.clone(), "a-sid")
        .await
        .unwrap()
        .0;
    assert_eq!(first["autoRecovered"], true);
    let leased = state.lease_directives(None, None, 10);
    assert_eq!(leased.len(), 1, "one continuation");
    let continuation_id = leased[0].directive.directive_id().to_string();

    // Restart *without* acknowledging: the ledger, not the launch history, is the source of
    // truth, and the pending effect keeps its original id.
    drop(state);
    let state = t40_state(&ws);
    let replay = t44_post(state.clone(), ws.clone(), "a-sid")
        .await
        .unwrap()
        .0;
    assert_eq!(replay["autoRecovered"], false);
    let replay_items = state.lease_directives(None, None, 10);
    assert_eq!(replay_items.len(), 1, "the replay keeps exactly one effect");
    assert_eq!(
        replay_items[0].directive.directive_id(),
        continuation_id,
        "a replayed exit must reuse the recorded directive id"
    );
    let ids: Vec<u64> = replay_items.into_iter().map(|i| i.id).collect();
    let _ = t44_ack(state.clone(), ids).await.unwrap();

    // The bridge launches the retained turn: bind the new SID the wake produced.
    let order = state.with_engine(&ws, |engine| {
        engine
            .store()
            .load_team("t40")
            .unwrap()
            .bind_orders
            .into_values()
            .find(|o| o.kind == "continuation")
            .expect("continuation order")
    });
    let rebound = state.with_engine(&ws, |engine| {
        engine
            .bind_member_run_with_directive(
                "t40",
                "a",
                "a-sid-2",
                order.run_id.as_deref(),
                Some("cap"),
                order.task_id.as_deref(),
                order.attempt_id.as_deref(),
                Some(&order.directive_id),
                Some("a-sid"),
                None,
            )
            .unwrap()
    });
    assert_eq!(rebound.team.members[0].id, "a-sid-2");

    // >256 real launch orders for the same member: an applied continuation stops counting as
    // pending, so this used to evict it from `bind_orders`.
    state.with_engine(&ws, |engine| {
        let mut team = engine.store().load_team("t40").unwrap();
        let orders: Vec<EngineDirective> = (0..300)
            .map(|i| EngineDirective::SpawnMember {
                directive_id: format!("later-{i}"),
                team_id: "t40".into(),
                captain_session_id: "cap".into(),
                member_name: "a".into(),
                role: "teammate".into(),
                provider: None,
                model: None,
                reasoning_effort: None,
                execution_prompt: None,
                role_template_id: None,
                    skills: Vec::new(),
                    route_explicit: None,
                                    tool_filter: None,
                task_id: None,
                attempt_id: None,
                run_id: None,
                initial_prompt: "pressure".into(),
            })
            .collect();
        team.note_bind_orders(&orders);
        engine.store().save_team(&team).unwrap();
    });

    let second = t44_post(state.clone(), ws.clone(), "a-sid-2")
        .await
        .unwrap()
        .0;
    assert_eq!(second["autoRecovered"], false);
    let effects = t44_effects(&state);
    assert_eq!(
        t44_launches(&effects),
        0,
        "an exhausted attempt must not grant a third launch: {effects:?}"
    );
    assert_eq!(effects.len(), 1, "only the captain notification is emitted");
    assert!(matches!(effects[0], EngineDirective::WakeCaptain { .. }));

    let loaded = state.with_engine(&ws, |engine| engine.store().load_team("t40").unwrap());
    assert_eq!(loaded.find_task("t1").unwrap().status, TaskStatus::Failed);
    let key = format!(
        "t1|{}",
        loaded
            .find_task("t1")
            .unwrap()
            .attempt_id
            .clone()
            .unwrap_or_default()
    );
    assert!(
        loaded.continuations.values().any(|r| r.exhausted),
        "exhaustion must be durable, ledger={:?}",
        loaded.continuations.keys().collect::<Vec<_>>()
    );
    drop(key);

    // Restart and re-post: still no third turn.
    drop(state);
    let state = t40_state(&ws);
    let third = t44_post(state.clone(), ws.clone(), "a-sid-3")
        .await
        .unwrap()
        .0;
    assert_eq!(third["autoRecovered"], false);
    assert_eq!(
        t44_launches(&t44_effects(&state)),
        0,
        "a restart must not resurrect the exhausted attempt"
    );
    drop(state);
    std::fs::remove_dir_all(&ws).unwrap();
}

/// t44/REVOCATION-OUTBOX — a cancel persisted with `update_member` survives a failed enqueue,
/// is re-emitted with the same id by recovery (even with the team halted) and drains exactly once.
#[tokio::test]
async fn t44_revocation_outbox_survives_failed_enqueue() {
    let ws = temp_workspace();
    let state = t40_state(&ws);
    t40_team_with_bound_idle_member(&state, &ws);

    let update = |st: AppState| {
        let ws = ws.clone();
        async move {
            member_update_handler(
                State(st),
                HeaderMap::new(),
                Json(
                    serde_json::from_value(json!({
                        "workspace": ws,
                        "captainSessionId": "cap",
                        "teamId": "t40",
                        "name": "a",
                        "model": "replacement"
                    }))
                    .unwrap(),
                ),
            )
            .await
        }
    };

    let block = ws.join("agent-teams-directives.json.tmp");
    std::fs::create_dir(&block).unwrap();
    assert!(
        update(state.clone()).await.is_err(),
        "a failed enqueue must not answer success"
    );
    let persisted = state.with_engine(&ws, |engine| engine.store().load_team("t40").unwrap());
    assert_eq!(
        persisted.members[0].id, "",
        "the mutation itself was persisted"
    );
    assert_eq!(
        persisted.effect_outbox.len(),
        2,
        "the cancel and relaunch must both be persisted with the mutation"
    );
    let expected_id = persisted.effect_outbox[0].directive_id().to_string();
    assert!(
        !expected_id.is_empty(),
        "the persisted effect must carry its original id"
    );

    // Recovery also fails while the queue is unwritable; it must not report success.
    let recover = |st: AppState| {
        let ws = ws.clone();
        async move {
            recover_handler(
                State(st),
                HeaderMap::new(),
                Json(
                    serde_json::from_value(json!({
                        "workspace": ws,
                        "teamId": "t40",
                        "activeSubagentIds": []
                    }))
                    .unwrap(),
                ),
            )
            .await
        }
    };
    assert!(
        recover(state.clone()).await.is_err(),
        "recovery must not answer ok when it cannot persist the cancel"
    );

    std::fs::remove_dir(&block).unwrap();
    let _ = recover(state.clone())
        .await
        .expect("recovery after unblock");
    let effects = t44_effects(&state);
    let cancels: Vec<&EngineDirective> = effects
        .iter()
        .filter(|d| matches!(d, EngineDirective::CancelMember { .. }))
        .collect();
    assert_eq!(cancels.len(), 1, "exactly one cancel: {effects:?}");
    let EngineDirective::CancelMember {
        directive_id,
        subagent_id,
        ..
    } = cancels[0]
    else {
        unreachable!("filtered")
    };
    assert_eq!(directive_id, &expected_id);
    assert_eq!(subagent_id, "a-sid");
    let drained = state.with_engine(&ws, |engine| engine.store().load_team("t40").unwrap());
    assert!(
        drained.effect_outbox.is_empty(),
        "the confirmed effect must leave the outbox"
    );

    // A second recovery pass must not duplicate the cancel (durable dedup by id). The pending
    // task is re-dispatched as a *new* effect, so count the cancel id, not the queue length.
    let _ = recover(state.clone()).await.expect("idempotent recovery");
    let again = state.with_engine(&ws, |engine| engine.store().load_team("t40").unwrap());
    assert!(again.effect_outbox.is_empty());
    let raw = std::fs::read_to_string(ws.join("agent-teams-directives.json")).unwrap();
    assert_eq!(
        raw.matches(expected_id.as_str()).count(),
        1,
        "recovery must not queue the same cancel twice"
    );
    drop(state);
    std::fs::remove_dir_all(&ws).unwrap();
}

/// t44/RECOVER-FALSE-SUCCESS — a queue that cannot be read is not an empty queue: the daemon
/// refuses to enqueue, refuses to poll, and leaves the file untouched.
#[tokio::test]
async fn t44_unreadable_queue_fails_closed_without_losing_it() {
    let ws = temp_workspace();
    let path = ws.join("agent-teams-directives.json");
    std::fs::write(&path, b"{not json").unwrap();
    let state = t40_state(&ws);
    assert!(
        state.queue_error().is_some(),
        "an unreadable queue must be reported, not swallowed"
    );
    let directive = EngineDirective::WakeCaptain {
        directive_id: "d1".into(),
        team_id: "t40".into(),
        captain_session_id: "cap".into(),
        message: "hi".into(),
    };
    assert!(
        state.enqueue_directives(&ws, vec![directive]).is_err(),
        "queued effects must fail while the queue is unreadable"
    );
    assert!(
        poll_directives_handler(
            State(state.clone()),
            HeaderMap::new(),
            Query(PollQuery {
                workspace: None,
                host: None,
                lease_ms: None,
            }),
        )
        .await
        .is_err(),
        "poll must not lease an empty queue it cannot read"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"{not json",
        "the unreadable queue must not be overwritten"
    );

    // Repairing the file is enough: no data loss, no restart of the process required by us.
    std::fs::write(&path, br#"{"seq":0,"directives":[],"acked":[]}"#).unwrap();
    drop(state);
    let state = t40_state(&ws);
    assert!(state.queue_error().is_none());
    assert!(state
        .enqueue_directives(
            &ws,
            vec![EngineDirective::WakeCaptain {
                directive_id: "d2".into(),
                team_id: "t40".into(),
                captain_session_id: "cap".into(),
                message: "hi".into(),
            }]
        )
        .is_ok());
    drop(state);
    std::fs::remove_dir_all(&ws).unwrap();
}

/// t46/HANDOFF-PREVIOUS-SID — the bulk scan behind `/recover` must see the same execution
/// identity as `load_team`. It used to skip the `task.run_id` hydration, so
/// `handoff_cancellations()` compared a proof with `run_id: Some(..)` against a task with
/// `run_id: None`: a handoff whose cancel could not be enqueued produced no effect and
/// `/recover` answered `ok` while the task stayed `reassigning` forever.
#[tokio::test]
async fn t46_recovery_scan_hydrates_run_ids_for_pending_handoffs() {
    let ws = temp_workspace();
    let state = t40_state(&ws);
    t40_team_with_bound_idle_member(&state, &ws);

    let handoff_id = "dir-handoff-t46".to_string();
    let (task_id, run_id) = state.with_engine(&ws, |engine| {
        let mut team = engine.store().load_team("t40").unwrap();
        let task = team
            .tasks
            .iter_mut()
            .find(|t| t.status.is_active())
            .expect("active task");
        assert!(task.run_id.is_some(), "load_team hydrates the run mirror");
        let run_id = task.run_id.clone();
        task.reassigning = Some(true);
        task.handoff_id = Some(handoff_id.clone());
        let id = task.id.clone();
        team.pending_handoffs.insert(id.clone(), "b".to_string());
        engine.store().save_team(&team).unwrap();
        (id, run_id)
    });

    // Exactly what `/recover` consumes.
    let scanned = state.with_engine(&ws, |engine| engine.store().list_active_teams().unwrap());
    let team = scanned
        .into_iter()
        .find(|t| t.id == "t40")
        .expect("scanned team");
    let task = team.tasks.iter().find(|t| t.id == task_id).unwrap();
    assert_eq!(
        task.run_id, run_id,
        "the scan must hydrate task.run_id from team.runs"
    );
    let cancels = team.handoff_cancellations();
    assert_eq!(
        cancels.len(),
        1,
        "handoff cancel from the scan: {cancels:?}"
    );
    assert_eq!(cancels[0].directive_id(), handoff_id);
    drop(state);
    std::fs::remove_dir_all(&ws).unwrap();
}
#[test]
fn t49_recovery_excludes_reserved_and_queued_executions() {
    let ws = temp_workspace();
    let state = t40_state(&ws);
    t40_team_with_bound_idle_member(&state, &ws);
    let expected = state
        .with_write_engine(&ws, |engine| {
            let out = engine.update_member(
                serde_json::from_value(json!({"teamId":"t40","name":"a","model":"new"})).unwrap(),
            )?;
            let mut team = out.team;
            team.tasks[0].updated_at = 1;
            team.tasks[0].active_since = Some(1);
            engine.store().save_team(&team)?;
            Ok(out.directives)
        })
        .unwrap();
    assert_eq!(t44_launches(&expected), 1);
    let block = ws.join("agent-teams-directives.json.tmp");
    std::fs::create_dir(&block).unwrap();
    for _ in 0..2 {
        assert!(state
            .recover_with_retry(Some(&ws), &Default::default(), None, None)
            .is_err());
        let disk = state.with_engine(&ws, |e| e.store().load_team("t40").unwrap());
        assert_eq!(disk.effect_outbox, expected);
    }
    drop(state);
    std::fs::remove_dir(block).unwrap();
    let state = t40_state(&ws);
    for manual in [None, Some("t40")] {
        state
            .recover_with_retry(Some(&ws), &Default::default(), manual, None)
            .unwrap();
    }
    assert_eq!(t44_effects(&state), expected);
    assert!(state.with_engine(&ws, |e| e
        .store()
        .load_team("t40")
        .unwrap()
        .effect_outbox
        .is_empty()));
    std::fs::remove_dir_all(ws).unwrap();
}
#[test]
fn t49_recover_propagates_owned_store_errors() {
    let ws = temp_workspace();
    let state = t40_state(&ws);
    t40_team_with_bound_idle_member(&state, &ws);
    let path = state.with_engine(&ws, |e| e.store().root().join("t40/team.json"));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(state
        .recover_with_retry(Some(&ws), &Default::default(), None, None)
        .is_err());
    std::fs::remove_dir_all(ws).unwrap();
}
#[test]
fn t60_scan_recovers_after_fault_and_delivers_to_remote_owner() {
    let w = temp_workspace();
    let s = t40_state(&w);
    t40_team_with_bound_idle_member(&s, &w);

    let (path, expected) = s
        .with_write_engine(&w, |e| {
            let out = e.update_member(
                serde_json::from_value(json!({"teamId": "t40", "name": "a", "model": "v2"}))
                    .unwrap(),
            )?;
            let mut g = out.team;
            g.captain_host = Some("gateway".to_string());
            e.store().save_team(&g)?;
            Ok((e.store().team_file("t40"), out.directives))
        })
        .unwrap();

    crate::state::arm_sabotage_next_resolve();
    assert!(s
        .recover_with_retry(Some(&w), &Default::default(), None, None)
        .is_err());
    assert!(path.is_dir());
    assert!(s.lease_directives(None, None, 5000).is_empty());

    std::fs::remove_dir_all(&path).unwrap();
    std::fs::rename(path.with_extension("bak"), &path).unwrap();

    drop(s);
    let s = t40_state(&w);

    assert_eq!(
        s.with_engine(&w, |e| e.store().load_team("t40").unwrap())
            .effect_outbox,
        expected
    );

    s.recover_with_retry(Some(&w), &Default::default(), None, None)
        .unwrap();
    assert!(s.lease_directives(None, Some("webui"), 5000).is_empty());

    let items = s.lease_directives(None, Some("gateway"), 5000);
    assert!(!items.is_empty());
    assert!(items
        .iter()
        .all(|item| !item.directive.directive_id().is_empty()));
    let delivered: Vec<_> = items.into_iter().map(|item| item.directive).collect();
    assert_eq!(delivered, expected);

    assert!(s
        .with_engine(&w, |e| e.store().load_team("t40").unwrap())
        .effect_outbox
        .is_empty());
    let _ = std::fs::remove_dir_all(&w);
}

#[test]
fn t60_scan_ignores_archived_remote_copy_and_delivers_only_to_local() {
    let w = temp_workspace();
    let s = t40_state(&w);
    t40_team_with_bound_idle_member(&s, &w);

    let (path, expected) = s
        .with_write_engine(&w, |e| {
            let out = e.update_member(
                serde_json::from_value(json!({"teamId": "t40", "name": "a", "model": "v2"}))
                    .unwrap(),
            )?;
            let mut g = out.team;
            g.captain_host = None;
            e.store().save_team(&g)?;

            let mut archived = g.clone();
            archived.captain_host = Some("gateway".to_string());
            let archive_path = e.store().archive_root().join("old/team.json");
            if let Some(parent) = archive_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&archive_path, serde_json::to_vec_pretty(&archived)?)?;

            Ok((e.store().team_file("t40"), out.directives))
        })
        .unwrap();

    assert!(path.exists());

    s.recover_with_retry(Some(&w), &Default::default(), None, None)
        .unwrap();
    assert!(s.lease_directives(None, Some("gateway"), 5000).is_empty());

    let items = s.lease_directives(None, Some("webui"), 5000);
    assert!(!items.is_empty());
    assert!(items
        .iter()
        .all(|item| !item.directive.directive_id().is_empty()));
    let delivered: Vec<_> = items.into_iter().map(|item| item.directive).collect();
    assert_eq!(delivered, expected);

    assert!(s
        .with_engine(&w, |e| e.store().load_team("t40").unwrap())
        .effect_outbox
        .is_empty());

    let archive_path = s.with_engine(&w, |e| e.store().archive_root().join("old/team.json"));
    assert!(archive_path.is_file());
    let history = s.with_engine(&w, |e| e.store().list_archived_teams().unwrap());
    assert!(history
        .iter()
        .any(|g| g.id == "t40" && g.captain_host.as_deref() == Some("gateway")));
    let _ = std::fs::remove_dir_all(&w);
}
