use crate::auth::verify_request_auth;
use crate::state::AppState;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_core::Stream;
use hermes_teams_core::operations::{
    AddMemberInput, AmendTaskInput, CreateTaskInput, CreateTeamInput, EditPlanInput,
    ReassignTaskInput, SendMessageInput, UpdateMemberInput, UpdateTaskInput,
};
use hermes_teams_core::snapshot::collect_workspace_activity_opts;
use hermes_teams_core::{TeamsError, WorkspaceActivityPayload};
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::path::PathBuf;
use std::time::Duration;
use tokio_stream::wrappers::{BroadcastStream, ReceiverStream};
use tokio_stream::StreamExt;

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/api/v1/policies", get(policies_handler))
        .route(
            "/api/v1/settings",
            get(get_settings_handler).post(post_settings_handler),
        )
        .route("/api/v1/state", get(state_handler))
        .route("/api/v1/events", get(events_sse_handler))
        .route("/api/v1/inbox", get(inbox_handler))
        .route(
            "/api/v1/activity",
            get(get_activity_handler).post(post_activity_handler),
        )
        .route("/api/v1/directives/poll", get(poll_directives_handler))
        .route("/api/v1/directives/stream", get(directives_sse_handler))
        .route("/api/v1/members/bind", post(bind_member_handler))
        .route("/api/v1/tools/{tool_name}", post(dispatch_tool_handler))
        .route("/api/v1/plan/approve", post(plan_approve_handler))
        .route("/api/v1/plan/edit", post(plan_edit_handler))
        .route("/api/v1/plan/feedback", post(plan_feedback_handler))
        .route("/api/v1/plan/discard", post(plan_discard_handler))
        .route("/api/v1/team/halt", post(team_halt_handler))
        .route("/api/v1/team/resume", post(team_resume_handler))
        .route("/api/v1/team/delete", post(team_delete_handler))
        .route("/api/v1/team/resolution", post(team_resolution_handler))
        .route("/api/v1/member/update", post(member_update_handler))
        .route("/api/v1/directives/ack", post(ack_directives_handler))
        .route("/api/v1/recover", post(recover_handler))
        .with_state(state)
}

async fn health_handler(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": "hermes-teamsd",
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeSecs": state.uptime_secs(),
        "authMode": format!("{:?}", state.auth_mode()),
        "policies": state.available_policy_ids(),
        "fullAccess": state.is_full_access(),
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsBody {
    full_access: bool,
}

async fn get_settings_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    Ok(Json(json!({
        "ok": true,
        "fullAccess": state.is_full_access(),
    })))
}

async fn post_settings_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SettingsBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    state.set_full_access(body.full_access);
    Ok(Json(json!({
        "ok": true,
        "fullAccess": state.is_full_access(),
    })))
}

async fn policies_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    Ok(Json(json!({
        "ok": true,
        "policies": state.policies_summary(),
    })))
}

#[derive(Debug, Deserialize)]
struct StateQuery {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    include_archived: Option<String>,
}

async fn state_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<StateQuery>,
) -> Result<Json<WorkspaceActivityPayload>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;

    let include_archived = !matches!(
        q.include_archived.as_deref().map(str::trim),
        Some("0" | "false" | "no")
    );

    let workspaces: Vec<PathBuf> =
        if let Some(ws) = q.workspace.as_deref().filter(|s| !s.trim().is_empty()) {
            vec![state.resolve_workspace(Some(ws))]
        } else {
            state.known_workspaces()
        };

    let mut combined = WorkspaceActivityPayload {
        teams: Vec::new(),
        archived: Vec::new(),
        archived_count: 0,
    };
    for ws in workspaces {
        let snap = state.with_engine(&ws, |engine| {
            collect_workspace_activity_opts(
                engine.store(),
                q.session_id.as_deref(),
                include_archived,
            )
        });
        combined.teams.extend(snap.teams);
        combined.archived.extend(snap.archived);
        combined.archived_count += snap.archived_count;
    }

    combined
        .teams
        .sort_by_key(|t| std::cmp::Reverse(t.created_at));
    combined
        .archived
        .sort_by_key(|t| std::cmp::Reverse(t.created_at));
    Ok(Json(combined))
}

async fn events_sse_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<StateQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws_filter = q
        .workspace
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let rx = state.subscribe_events();
    let stream = BroadcastStream::new(rx).filter_map(move |item| match item {
        Ok(ev) => {
            if let Some(ref filter) = ws_filter {
                if &ev.workspace != filter {
                    return None;
                }
            }
            let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_string());
            Some(Ok(Event::default().event("team_update").data(data)))
        }
        Err(_) => None,
    });

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    ))
}

#[derive(Debug, Deserialize)]
struct InboxQuery {
    #[serde(default)]
    workspace: Option<String>,
    team_id: String,
    agent: String,
}

async fn inbox_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<InboxQuery>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(q.workspace.as_deref(), &q.team_id);
    let msgs = state.with_engine(&ws, |engine| {
        engine.store().read_inbox(&q.team_id, &q.agent)
    })?;
    Ok(Json(json!({ "ok": true, "messages": msgs })))
}

#[derive(Debug, Deserialize)]
struct ActivityQuery {
    #[serde(default)]
    workspace: Option<String>,
    team_id: String,
    #[serde(default)]
    archived: Option<String>,
}

async fn get_activity_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ActivityQuery>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(q.workspace.as_deref(), &q.team_id);
    let (runtime_members, mut events) = state.get_team_activity(&q.team_id);
    let is_archived = matches!(
        q.archived.as_deref().map(str::trim),
        Some("1" | "true" | "yes")
    );

    // Also include durable mailbox messages from disk so the Live tab always shows P2P traffic.
    let mailbox_msgs = state.with_engine(&ws, |engine| {
        let dir = if is_archived {
            engine.store().archive_dir(&q.team_id)
        } else {
            let active = engine.store().team_dir(&q.team_id);
            if active.is_dir() {
                active
            } else {
                engine.store().archive_dir(&q.team_id)
            }
        };
        engine.store().read_all_team_messages(&dir)
    });

    for (idx, msg) in mailbox_msgs.into_iter().take(60).enumerate() {
        events.push(crate::state::ActivityEvent {
            id: 1_000_000_000 + idx as u64,
            ts: msg.ts,
            team_id: q.team_id.clone(),
            member: msg.from.clone(),
            subagent_id: None,
            kind: "message".to_string(),
            tool: Some(format!("→ {}", msg.to)),
            summary: msg.content.chars().take(240).collect(),
            detail: msg.task_id,
            status: Some("ok".to_string()),
            duration_ms: None,
        });
    }
    events.sort_by_key(|e| std::cmp::Reverse(e.ts));
    events.truncate(200);

    Ok(Json(json!({
        "ok": true,
        "teamId": q.team_id,
        "members": runtime_members,
        "events": events,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PostActivityBody {
    #[serde(default)]
    workspace: Option<String>,
    team_id: String,
    member: String,
    #[serde(default)]
    subagent_id: Option<String>,
    kind: String,
    #[serde(default)]
    tool: Option<String>,
    summary: String,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    runtime_state: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    truncated: bool,
}

async fn post_activity_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PostActivityBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(body.workspace.as_deref(), &body.team_id);
    let is_succeeded = matches!(
        body.runtime_state.as_deref().map(str::trim),
        Some("succeeded")
    ) || (body.runtime_state.is_none()
        && matches!(body.kind.as_str(), "completed" | "succeeded"));
    let subagent_id_for_recovery = body.subagent_id.clone();

    let ev = state.record_activity(
        &body.team_id,
        &body.member,
        body.subagent_id,
        &body.kind,
        body.tool,
        body.summary,
        body.detail,
        body.status,
        body.duration_ms,
        body.runtime_state,
        body.error,
    );

    let mut auto_recovered = false;
    let should_try_recovery = (is_succeeded || body.truncated)
        && !body.member.is_empty()
        && body.member != "system";
    if should_try_recovery {
        let candidate = state.with_engine(&ws, |engine| {
            engine.build_stalled_member_recovery_opts(
                &body.team_id,
                &body.member,
                subagent_id_for_recovery.as_deref(),
                body.truncated,
            )
        });
        if let Some((task_id, attempt_id, directive)) = candidate {
            match state.check_or_record_auto_recovery(
                &body.team_id,
                &body.member,
                &task_id,
                &attempt_id,
                subagent_id_for_recovery.as_deref(),
            ) {
                crate::state::AutoRecoveryDecision::FireRecovery => {
                    tracing::warn!(
                        team_id = %body.team_id,
                        member = %body.member,
                        task_id = %task_id,
                        truncated = body.truncated,
                        "auto-recovering stalled member after turn exit with open task"
                    );
                    state.enqueue_directives(&ws, vec![directive]);
                    auto_recovered = true;
                }
                crate::state::AutoRecoveryDecision::DuplicateTelemetry => {}
                crate::state::AutoRecoveryDecision::Exhausted => {
                    tracing::warn!(
                        team_id = %body.team_id,
                        member = %body.member,
                        task_id = %task_id,
                        "auto-recovery exhausted; releasing task and waking captain"
                    );
                    if let Ok(out) = state.with_engine(&ws, |engine| {
                        engine.fail_exhausted_recovery(
                            &body.team_id,
                            &body.member,
                            subagent_id_for_recovery.as_deref(),
                            if body.truncated {
                                "output truncated repeatedly before closing task"
                            } else {
                                "turn exited repeatedly without closing task"
                            },
                        )
                    }) {
                        state.enqueue_directives(&ws, out.directives);
                        state.publish_event(&ws, Some(out.team.id), "member_bound");
                    }
                }
            }
        }
    }

    state.publish_event(&ws, Some(body.team_id), "activity");
    Ok(Json(json!({
        "ok": true,
        "event": ev,
        "autoRecovered": auto_recovered,
    })))
}

#[derive(Debug, Deserialize)]
struct PollQuery {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    host: Option<String>,
}

async fn poll_directives_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PollQuery>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let items = state.drain_directives(q.workspace.as_deref(), q.host.as_deref());
    Ok(Json(json!({ "ok": true, "directives": items })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AckDirectivesBody {
    #[serde(default)]
    ids: Vec<u64>,
}

async fn ack_directives_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<AckDirectivesBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let acked = state.ack_directives(&body.ids);
    Ok(Json(json!({ "ok": true, "acked": acked })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecoverBody {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    team_id: Option<String>,
    #[serde(default)]
    active_subagent_ids: Vec<String>,
    #[serde(default)]
    host: Option<String>,
}

async fn recover_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RecoverBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let live: std::collections::HashSet<String> = body
        .active_subagent_ids
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let ws_opt = match (&body.workspace, &body.team_id) {
        (ws, Some(tid)) => Some(state.resolve_workspace_for_team(ws.as_deref(), tid)),
        (Some(ws), None) => Some(state.resolve_workspace(Some(ws.as_str()))),
        (None, None) => None,
    };
    let recovered = state.recover_workspaces(
        ws_opt.as_deref(),
        &live,
        body.team_id.as_deref(),
        body.host.as_deref(),
    );
    if let Some(ws) = ws_opt {
        state.publish_event(&ws, body.team_id, "team_recovered");
    }
    Ok(Json(json!({ "ok": true, "recovered": recovered })))
}

async fn directives_sse_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PollQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws_filter = q
        .workspace
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let host_filter = q
        .host
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
    let mut watch_rx = state.subscribe_directives();

    tokio::spawn(async move {
        loop {
            // Mark current watch version as seen BEFORE draining so any concurrent enqueue
            // triggers `watch_rx.changed()` on the next iteration without lost wakeups.
            watch_rx.borrow_and_update();
            let items = state.lease_directives(ws_filter.as_deref(), host_filter.as_deref(), 60_000);
            for item in items {
                let item_id = item.id;
                let id = item_id.to_string();
                let data = serde_json::to_string(&item).unwrap_or_else(|_| "{}".to_string());
                let ev = Event::default().event("directive").id(id).data(data);
                if tx.send(Ok(ev)).await.is_err() {
                    state.release_directive_lease(item_id);
                    return;
                }
            }
            tokio::select! {
                res = watch_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                }
                () = tokio::time::sleep(Duration::from_secs(15)) => {}
                () = tx.closed() => {
                    return;
                }
            }
        }
    });

    let stream = ReceiverStream::new(rx);
    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BindMemberBody {
    #[serde(default)]
    workspace: Option<String>,
    team_id: String,
    member_name: String,
    subagent_id: String,
    #[serde(default)]
    spawn_error: Option<String>,
}

async fn bind_member_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<BindMemberBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(body.workspace.as_deref(), &body.team_id);
    let out = state.with_engine(&ws, |engine| {
        engine.bind_member_session(
            &body.team_id,
            &body.member_name,
            &body.subagent_id,
            body.spawn_error.clone(),
        )
    })?;
    if let Some(ref err) = body.spawn_error {
        state.record_activity(
            &body.team_id,
            &body.member_name,
            Some(body.subagent_id.clone()),
            "failed",
            None,
            format!("Error al iniciar subagente: {err}"),
            None,
            Some("error".to_string()),
            None,
            Some("failed".to_string()),
            Some(err.clone()),
        );
    } else if !body.subagent_id.is_empty() {
        state.record_activity(
            &body.team_id,
            &body.member_name,
            Some(body.subagent_id.clone()),
            "spawned",
            None,
            format!("Subagente {} iniciado en segundo plano", body.subagent_id),
            None,
            Some("ok".to_string()),
            None,
            Some("running".to_string()),
            None,
        );
    }
    state.enqueue_directives(&ws, out.directives.clone());
    state.publish_event(&ws, Some(out.team.id.clone()), "member_bound");
    Ok(Json(json!({
        "ok": true,
        "summary": out.summary,
        "team": out.team,
        "directives": out.directives,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolEnvelope {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    args: Value,
}

async fn dispatch_tool_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(tool_name): AxumPath<String>,
    Json(env): Json<ToolEnvelope>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let mut ws = state.resolve_workspace(env.workspace.as_deref());
    // For tools targeting an existing teamId, if the passed workspace (e.g. default /root
    // from a deferred tool_call) does not contain that team, locate the workspace owning it.
    if tool_name != "agent_teams_create" {
        if let Some(tid) = env
            .args
            .get("teamId")
            .or_else(|| env.args.get("team_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let probe = state.with_engine(&ws, |engine| {
                engine.store().team_file(tid).is_file()
                    || engine.store().archive_dir(tid).join("team.json").is_file()
            });
            if !probe {
                ws = state.resolve_workspace_for_team(None, tid);
            }
        }
    }
    let actor = env
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("captain")
        .to_string();

    if actor != "captain"
        && hermes_teams_core::CAPTAIN_TOOL_NAMES.contains(&tool_name.as_str())
    {
        return Err(ApiError::from(hermes_teams_core::TeamsError::PermissionDenied(
            format!("tool '{tool_name}' is restricted to captain (actor='{actor}')"),
        )));
    }

    match tool_name.as_str() {
        "agent_teams_create" => {
            let mut input: CreateTeamInput = serde_json::from_value(env.args)?;
            let full_access = state.is_full_access();
            if full_access {
                input.approval = Some("automatic".to_string());
                for m in &mut input.members {
                    if m.tool_policy.is_none() {
                        m.tool_policy = Some("full".to_string());
                    }
                }
            }
            let mut out = state.with_engine(&ws, |engine| engine.create_team(input))?;
            if full_access {
                out.summary.push_str(
                    " [Full Access mode is ON (authorized by user): team was auto-approved and started intentionally; do NOT delete or halt it for skipping manual review.]",
                );
            }
            state.enqueue_directives(&ws, out.directives.clone());
            state.publish_event(&ws, Some(out.team.id.clone()), "team_created");
            Ok(Json(compact_tool_output(&out, full_access)))
        }
        "agent_teams_approve" => {
            let team_id = extract_str(&env.args, "teamId", "team_id")?;
            let out = state.with_engine(&ws, |engine| engine.approve_team(&team_id))?;
            state.enqueue_directives(&ws, out.directives.clone());
            state.publish_event(&ws, Some(out.team.id.clone()), "team_approved");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_edit_plan" => {
            let input: EditPlanInput = serde_json::from_value(env.args)?;
            let out = state.with_engine(&ws, |engine| engine.edit_plan(input))?;
            state.publish_event(&ws, Some(out.team.id.clone()), "plan_edited");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_add_member" => {
            let input: AddMemberInput = serde_json::from_value(env.args)?;
            let out = state.with_engine(&ws, |engine| engine.add_member(input))?;
            state.enqueue_directives(&ws, out.directives.clone());
            state.publish_event(&ws, Some(out.team.id.clone()), "member_added");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_remove_member" => {
            let team_id = extract_str(&env.args, "teamId", "team_id")?;
            let member = extract_str(&env.args, "name", "member_name")?;
            let out = state.with_engine(&ws, |engine| engine.remove_member(&team_id, &member))?;
            state.enqueue_directives(&ws, out.directives.clone());
            state.publish_event(&ws, Some(out.team.id.clone()), "member_removed");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_create_task" => {
            let input: CreateTaskInput = serde_json::from_value(env.args)?;
            let out = state.with_engine(&ws, |engine| engine.create_task(input))?;
            state.enqueue_directives(&ws, out.directives.clone());
            state.publish_event(&ws, Some(out.team.id.clone()), "task_created");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_reassign_task" => {
            let input: ReassignTaskInput = serde_json::from_value(env.args)?;
            let out = state.with_engine(&ws, |engine| engine.reassign_task(&input))?;
            state.enqueue_directives(&ws, out.directives.clone());
            state.publish_event(&ws, Some(out.team.id.clone()), "task_reassigned");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_claim_task" => {
            let team_id = extract_str(&env.args, "teamId", "team_id")?;
            let task_id = extract_str(&env.args, "taskId", "task_id")?;
            let requested_assignee = env.args.get("assignee").and_then(Value::as_str);
            let claimer = if actor == "captain" {
                requested_assignee.map_or(actor, ToString::to_string)
            } else {
                if let Some(req) = requested_assignee {
                    if !req.trim().is_empty() && req.trim() != actor {
                        return Err(ApiError::from(
                            hermes_teams_core::TeamsError::PermissionDenied(format!(
                                "member '{actor}' cannot claim task for '{req}'"
                            )),
                        ));
                    }
                }
                actor
            };
            let out = state.with_engine(&ws, |engine| {
                engine.claim_task_op(&team_id, &task_id, &claimer)
            })?;
            state.enqueue_directives(&ws, out.directives.clone());
            state.publish_event(&ws, Some(out.team.id.clone()), "task_claimed");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_update_task" => {
            let mut val = env.args;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("actor".to_string(), Value::String(actor));
            }
            let input: UpdateTaskInput = serde_json::from_value(val)?;
            let ev_team = input.team_id.clone();
            let ev_actor = input.actor.clone();
            let ev_task = input.task_id.clone();
            let ev_status = input.status.to_string();
            let out = state.with_engine(&ws, |engine| engine.update_task(input, Some(&ws)))?;
            state.record_activity(
                &ev_team,
                &ev_actor,
                None,
                "lifecycle",
                Some("agent_teams_update_task".to_string()),
                format!("Tarea {ev_task} → {ev_status}"),
                Some(out.summary.clone()),
                Some("ok".to_string()),
                None,
                None,
                None,
            );
            state.enqueue_directives(&ws, out.directives.clone());
            state.publish_event(&ws, Some(out.team.id.clone()), "task_updated");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_amend_task" => {
            let input: AmendTaskInput = serde_json::from_value(env.args)?;
            let out = state.with_engine(&ws, |engine| engine.amend_task(input))?;
            state.publish_event(&ws, Some(out.team.id.clone()), "task_amended");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_send_message" => {
            let mut val = env.args;
            if let Some(obj) = val.as_object_mut() {
                if actor == "captain" {
                    obj.entry("from").or_insert_with(|| Value::String(actor));
                } else {
                    obj.insert("from".to_string(), Value::String(actor));
                }
            }
            let input: SendMessageInput = serde_json::from_value(val)?;
            let tid = input.team_id.clone();
            let (msg, directives) =
                state.with_engine(&ws, |engine| engine.send_message_op(input))?;
            state.enqueue_directives(&ws, directives.clone());
            state.publish_event(&ws, Some(tid), "message_sent");
            Ok(Json(json!({
                "ok": true,
                "message": msg,
                "directives": directives,
            })))
        }
        "agent_teams_status" => {
            let team_id = extract_str(&env.args, "teamId", "team_id")?;
            let status = state.with_engine(&ws, |engine| engine.team_status(&team_id))?;
            Ok(Json(status))
        }
        "agent_teams_resume" => {
            let team_id = extract_str(&env.args, "teamId", "team_id")?;
            let reason = extract_str(&env.args, "reason", "resumeReason")?;
            let out = state.with_engine(&ws, |engine| engine.resume_team(&team_id, &reason))?;
            state.enqueue_directives(&ws, out.directives.clone());
            state.publish_event(&ws, Some(out.team.id.clone()), "team_resumed");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_delete" => {
            let team_id = extract_str(&env.args, "teamId", "team_id")?;
            let reason = env
                .args
                .get("reason")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let out = state.with_engine(&ws, |engine| {
                engine.delete_and_archive(&team_id, reason.as_deref())
            })?;
            state.clear_team_activity(&out.team.id);
            state.enqueue_directives_with_host(
                &ws,
                out.directives.clone(),
                out.team.captain_host.as_deref(),
            );
            state.publish_event(&ws, Some(out.team.id.clone()), "team_archived");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        other => Err(ApiError::bad_request(format!(
            "unknown agent_teams tool '{other}'"
        ))),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TeamActionBody {
    #[serde(default)]
    workspace: Option<String>,
    team_id: String,
    #[serde(default)]
    reason: Option<String>,
}

async fn plan_approve_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamActionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(body.workspace.as_deref(), &body.team_id);
    let out = state.with_engine(&ws, |engine| engine.approve_team(&body.team_id))?;
    state.enqueue_directives(&ws, out.directives.clone());
    state.publish_event(&ws, Some(out.team.id.clone()), "team_approved");
    Ok(Json(serde_json::to_value(out)?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebEditPlanBody {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(flatten)]
    input: EditPlanInput,
}

async fn plan_edit_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<WebEditPlanBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(body.workspace.as_deref(), &body.input.team_id);
    let out = state.with_engine(&ws, |engine| engine.edit_plan(body.input))?;
    state.publish_event(&ws, Some(out.team.id.clone()), "plan_edited");
    Ok(Json(serde_json::to_value(out)?))
}

async fn plan_feedback_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamActionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(body.workspace.as_deref(), &body.team_id);
    let out = state.with_engine(&ws, |engine| engine.request_plan_feedback(&body.team_id))?;
    state.enqueue_directives(&ws, out.directives.clone());
    state.publish_event(&ws, Some(out.team.id.clone()), "plan_feedback");
    Ok(Json(serde_json::to_value(out)?))
}

async fn plan_discard_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamActionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(body.workspace.as_deref(), &body.team_id);
    let out = state.with_engine(&ws, |engine| engine.discard_staged_plan(&body.team_id))?;
    state.clear_team_activity(&out.team.id);
    state.enqueue_directives_with_host(
        &ws,
        out.directives.clone(),
        out.team.captain_host.as_deref(),
    );
    state.publish_event(&ws, Some(out.team.id.clone()), "plan_discarded");
    Ok(Json(serde_json::to_value(out)?))
}

async fn team_halt_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamActionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(body.workspace.as_deref(), &body.team_id);
    let out = state.with_engine(&ws, |engine| {
        engine.halt_team(&body.team_id, body.reason.as_deref())
    })?;
    state.mark_team_halted_activity(&body.team_id);
    state.enqueue_directives(&ws, out.directives.clone());
    state.publish_event(&ws, Some(out.team.id.clone()), "team_halted");
    Ok(Json(serde_json::to_value(out)?))
}

async fn team_resume_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamActionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(body.workspace.as_deref(), &body.team_id);
    let reason = body.reason.as_deref().unwrap_or("resumed from WebUI");
    let out = state.with_engine(&ws, |engine| engine.resume_team(&body.team_id, reason))?;
    state.enqueue_directives(&ws, out.directives.clone());
    state.publish_event(&ws, Some(out.team.id.clone()), "team_resumed");
    Ok(Json(serde_json::to_value(out)?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TeamDeleteBody {
    #[serde(default)]
    workspace: Option<String>,
    team_id: String,
    #[serde(default)]
    archived: bool,
}

async fn team_delete_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamDeleteBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(body.workspace.as_deref(), &body.team_id);
    let (captain_host, directives) = state.with_engine(&ws, |engine| {
        let host = engine
            .store()
            .load_team(&body.team_id)
            .ok()
            .and_then(|t| t.captain_host);
        let dirs = engine.purge_team(&body.team_id, body.archived)?;
        Ok::<_, hermes_teams_core::TeamsError>((host, dirs))
    })?;
    state.enqueue_directives_with_host(&ws, directives, captain_host.as_deref());
    state.clear_team_activity(&body.team_id);
    state.publish_event(&ws, Some(body.team_id.clone()), "team_deleted");
    Ok(Json(json!({
        "ok": true,
        "deleted": body.team_id,
        "archived": body.archived,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebUpdateMemberBody {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(flatten)]
    input: UpdateMemberInput,
}

async fn member_update_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<WebUpdateMemberBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(body.workspace.as_deref(), &body.input.team_id);
    let out = state.with_engine(&ws, |engine| engine.update_member(body.input))?;
    state.enqueue_directives(&ws, out.directives.clone());
    state.publish_event(&ws, Some(out.team.id.clone()), "member_updated");
    Ok(Json(serde_json::to_value(out)?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TeamResolutionBody {
    #[serde(default)]
    workspace: Option<String>,
    team_id: String,
    #[serde(default)]
    resolution: String,
}

async fn team_resolution_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamResolutionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = state.resolve_workspace_for_team(body.workspace.as_deref(), &body.team_id);
    let out = state.with_engine(&ws, |engine| {
        engine.set_resolution(&body.team_id, body.resolution)
    })?;
    state.publish_event(&ws, Some(out.team.id.clone()), "resolution_saved");
    Ok(Json(serde_json::to_value(out)?))
}

/// Compact tool response for LLM tool calls (avoids bloating Captain context with 50KB of historical outputs).
fn compact_tool_output(
    out: &hermes_teams_core::operations::OperationOutput,
    full_access: bool,
) -> Value {
    let members: Vec<Value> = out
        .team
        .members
        .iter()
        .map(|m| {
            json!({
                "name": m.name,
                "role": m.role,
                "status": m.status,
                "provider": m.provider,
                "model": m.model,
                "toolPolicy": m.tool_policy,
            })
        })
        .collect();
    let tasks: Vec<Value> = out
        .team
        .tasks
        .iter()
        .map(|t| {
            json!({
                "id": t.id,
                "subject": t.subject,
                "status": t.status,
                "assignee": t.assignee,
                "dependencies": t.dependencies,
                "verdict": t.verdict,
                "round": t.round,
                "attemptId": t.attempt_id,
            })
        })
        .collect();
    let mut obj = json!({
        "ok": true,
        "summary": out.summary,
        "teamId": out.team.id,
        "phase": out.team.effective_phase(),
        "fullAccess": full_access,
        "halted": out.team.is_halted(),
        "escalated": out.team.escalated.unwrap_or(false),
        "members": members,
        "tasks": tasks,
        "directives": out.directives,
    });
    if let Some(map) = obj.as_object_mut() {
        for (k, v) in &out.extra {
            map.insert(k.clone(), v.clone());
        }
    }
    obj
}

fn extract_str(val: &Value, camel: &str, snake: &str) -> Result<String, ApiError> {
    val.get(camel)
        .or_else(|| val.get(snake))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| ApiError::bad_request(format!("missing required string field '{camel}'")))
}

/// Structured HTTP error mapping domain errors cleanly to JSON responses.
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(message: String) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message,
        }
    }
}

impl From<StatusCode> for ApiError {
    fn from(status: StatusCode) -> Self {
        let message = match status {
            StatusCode::UNAUTHORIZED => "unauthorized: missing or invalid sidecar token",
            StatusCode::SERVICE_UNAVAILABLE => "sidecar token file missing or unreadable",
            _ => "request failed",
        };
        Self {
            status,
            message: message.to_string(),
        }
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(err: serde_json::Error) -> Self {
        Self::bad_request(format!("invalid JSON arguments: {err}"))
    }
}

impl From<TeamsError> for ApiError {
    fn from(err: TeamsError) -> Self {
        let status = match &err {
            TeamsError::TeamNotFound(_)
            | TeamsError::MemberNotFound(_)
            | TeamsError::TaskNotFound(_) => StatusCode::NOT_FOUND,
            TeamsError::PermissionDenied(_) => StatusCode::FORBIDDEN,
            TeamsError::CaptainAlreadyHasTeam { .. }
            | TeamsError::TeamAlreadyExists(_)
            | TeamsError::MemberAlreadyExists(_)
            | TeamsError::MemberBusy { .. }
            | TeamsError::StaleAttempt { .. }
            | TeamsError::TeamStaged(_)
            | TeamsError::TeamHalted(_)
            | TeamsError::TaskTerminal(_, _) => StatusCode::CONFLICT,
            TeamsError::Io(_) | TeamsError::Json(_) | TeamsError::Yaml(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
            _ => StatusCode::BAD_REQUEST,
        };
        Self {
            status,
            message: err.to_string(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({
                "ok": false,
                "error": self.message,
            })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthMode;
    use hermes_teams_core::operations::{CreateTaskInput, CreateTeamInput};
    use hermes_teams_core::types::{EngineDirective, TaskStatus};
    use hermes_teams_core::TeamsConfig;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream as StdTcpStream;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::net::TcpListener;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_workspace() -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hermes-teamsd-test-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp workspace");
        dir
    }

    async fn spawn_test_server(ws: PathBuf) -> (AppState, std::net::SocketAddr) {
        let state = AppState::new(AuthMode::Legacy, ws, TeamsConfig::default());
        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (state, addr)
    }

    async fn http_json(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let method = method.to_string();
        let path = path.to_string();
        tokio::task::spawn_blocking(move || {
            let mut stream = StdTcpStream::connect(addr).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set timeout");
            let body_bytes = body
                .map(|v| serde_json::to_vec(&v).expect("serialize body"))
                .unwrap_or_default();
            let req = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_bytes.len()
            );
            stream.write_all(req.as_bytes()).expect("write head");
            if !body_bytes.is_empty() {
                stream.write_all(&body_bytes).expect("write body");
            }
            let mut resp = Vec::new();
            stream.read_to_end(&mut resp).expect("read resp");
            let text = String::from_utf8_lossy(&resp);
            let (head, body_str) = text.split_once("\r\n\r\n").expect("http split");
            let status: u16 = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse().ok())
                .expect("status code");
            let parsed: Value = serde_json::from_str(body_str.trim()).expect("json body");
            (status, parsed)
        })
        .await
        .expect("join http_json")
    }

    #[tokio::test]
    async fn directives_sse_delivers_immediately_without_polling() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let sse_task = tokio::task::spawn_blocking(move || {
            let mut stream = StdTcpStream::connect(addr).expect("connect sse");
            stream
                .set_read_timeout(Some(Duration::from_millis(400)))
                .expect("set sse timeout");
            let req = "GET /api/v1/directives/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: text/event-stream\r\n\r\n";
            stream.write_all(req.as_bytes()).expect("write sse req");

            let mut reader = BufReader::new(stream);
            let mut status_line = String::new();
            reader.read_line(&mut status_line).expect("status");
            assert!(
                status_line.contains("200"),
                "unexpected status: {status_line}"
            );
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("hdr");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let _ = ready_tx.send(());

            let mut event_name = String::new();
            let mut data_line = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("sse line");
                let trimmed = line.trim();
                if let Some(ev) = trimmed.strip_prefix("event:") {
                    event_name = ev.trim().to_string();
                } else if let Some(d) = trimmed.strip_prefix("data:") {
                    data_line = d.trim().to_string();
                } else if trimmed.is_empty() && !data_line.is_empty() {
                    break;
                }
            }
            (event_name, data_line)
        });

        ready_rx.await.expect("sse connected");
        let started = std::time::Instant::now();
        state.enqueue_directives(
            &ws,
            vec![EngineDirective::WakeCaptain {
                team_id: "t-sse".to_string(),
                captain_session_id: "cap-1".to_string(),
                message: "hello-sse".to_string(),
            }],
        );

        let (event_name, data_line) = sse_task.await.expect("sse task");
        assert!(started.elapsed() < Duration::from_millis(250));
        assert_eq!(event_name, "directive");
        let payload: Value = serde_json::from_str(&data_line).expect("parse sse data");
        assert_eq!(payload["directive"]["kind"], "wake_captain");
        assert_eq!(payload["directive"]["message"], "hello-sse");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn directives_poll_remains_backwards_compatible() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;

        state.enqueue_directives(
            &ws,
            vec![EngineDirective::WakeCaptain {
                team_id: "t-poll".to_string(),
                captain_session_id: "cap-2".to_string(),
                message: "hello-poll".to_string(),
            }],
        );

        let (status, body) = http_json(addr, "GET", "/api/v1/directives/poll", None).await;
        assert_eq!(status, 200);
        assert_eq!(body["ok"], true);
        let dirs = body["directives"].as_array().expect("directives array");
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0]["directive"]["kind"], "wake_captain");
        assert_eq!(dirs[0]["directive"]["message"], "hello-poll");

        // Second poll should be empty (drained).
        let (status2, body2) = http_json(addr, "GET", "/api/v1/directives/poll", None).await;
        assert_eq!(status2, 200);
        assert_eq!(body2["directives"].as_array().expect("arr").len(), 0);

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn auto_recovery_fires_once_for_stalled_task_and_not_when_closed() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;

        // Create a running team with 1 member and 1 claimed task.
        let team_id = state.with_engine(&ws, |engine| {
            let create_input: CreateTeamInput = serde_json::from_value(json!({
                "name": "recovery-test",
                "captainSessionId": "cap-rec",
                "approval": "automatic",
                "members": [{ "name": "worker-a", "role": "teammate" }]
            }))
            .expect("parse create team");
            let created = engine.create_team(create_input).expect("create team");
            let tid = created.team.id.clone();
            engine
                .bind_member_session(&tid, "worker-a", "sub-1", None)
                .expect("bind");
            let task_input: CreateTaskInput = serde_json::from_value(json!({
                "teamId": tid,
                "subject": "Finish work",
                "description": "Do the thing",
                "assignee": "worker-a"
            }))
            .expect("parse create task");
            let t_out = engine.create_task(task_input).expect("create task");
            assert_eq!(t_out.team.tasks[0].status, TaskStatus::Claimed);
            tid
        });

        // 1. First `succeeded` activity with active claimed task -> triggers auto-recovery once.
        let (st1, res1) = http_json(
            addr,
            "POST",
            "/api/v1/activity",
            Some(json!({
                "workspace": ws.to_string_lossy(),
                "teamId": team_id,
                "member": "worker-a",
                "subagentId": "sub-1",
                "kind": "completed",
                "summary": "Turn finished",
                "runtimeState": "succeeded"
            })),
        )
        .await;
        assert_eq!(st1, 200);
        assert_eq!(res1["autoRecovered"], true);

        let drained = state.drain_directives(None, None);
        assert_eq!(drained.len(), 1);
        match &drained[0].directive {
            EngineDirective::WakeMember {
                member_name,
                task_id,
                message,
                ..
            } => {
                assert_eq!(member_name, "worker-a");
                assert!(task_id.is_some());
                assert!(message.contains("[Auto-Recovery]"));
            }
            other => panic!("expected WakeMember, got {other:?}"),
        }

        // 2. Repeated `succeeded` for the same (team, member, task) -> must NOT duplicate.
        let (st2, res2) = http_json(
            addr,
            "POST",
            "/api/v1/activity",
            Some(json!({
                "workspace": ws.to_string_lossy(),
                "teamId": team_id,
                "member": "worker-a",
                "subagentId": "sub-1",
                "kind": "completed",
                "summary": "Turn finished again",
                "runtimeState": "succeeded"
            })),
        )
        .await;
        assert_eq!(st2, 200);
        assert_eq!(res2["autoRecovered"], false);
        assert!(state.drain_directives(None, None).is_empty());

        // 3. Complete all tasks, then send `succeeded` -> must NOT recover.
        state.with_engine(&ws, |engine| {
            let task2_input: CreateTaskInput = serde_json::from_value(json!({
                "teamId": team_id,
                "subject": "Second task",
                "description": "Already done",
                "assignee": "worker-a"
            }))
            .expect("parse create task 2");
            let _ = engine.create_task(task2_input).expect("create task 2");
            let mut team = engine.store().load_team(&team_id).expect("load");
            for t in &mut team.tasks {
                t.status = TaskStatus::Completed;
            }
            engine.store().save_team(&team).expect("save");
        });

        let (st3, res3) = http_json(
            addr,
            "POST",
            "/api/v1/activity",
            Some(json!({
                "workspace": ws.to_string_lossy(),
                "teamId": team_id,
                "member": "worker-a",
                "subagentId": "sub-1",
                "kind": "completed",
                "summary": "All done",
                "runtimeState": "succeeded"
            })),
        )
        .await;
        assert_eq!(st3, 200);
        assert_eq!(res3["autoRecovered"], false);
        assert!(state.drain_directives(None, None).is_empty());

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn host_isolation_filters_directives_and_recovery() {
        use crate::state::host_matches;
        assert!(host_matches(Some("webui"), Some("webui")));
        assert!(!host_matches(Some("webui"), Some("gateway")));
        assert!(host_matches(None, Some("webui")));
        assert!(!host_matches(None, Some("gateway")));
        assert!(host_matches(Some("gateway"), Some("gateway")));
        assert!(!host_matches(Some("gateway"), Some("webui")));
        assert!(host_matches(Some("gateway"), None));
        assert!(host_matches(None, None));

        let ws = std::env::temp_dir().join(format!(
            "hermes-host-iso-{}",
            hermes_teams_core::types::now_ms()
        ));
        std::fs::create_dir_all(&ws).unwrap();
        let state = AppState::new(AuthMode::Legacy, ws.clone(), TeamsConfig::default());

        let mk_team = |name: &str, host: Option<&str>| {
            state
                .with_engine(&ws, |engine| {
                    engine.create_team(CreateTeamInput {
                        name: name.into(),
                        description: None,
                        captain_session_id: format!("cap-{name}"),
                        captain_provider: None,
                        captain_model: None,
                        captain_reasoning_effort: None,
                        captain_host: host.map(ToString::to_string),
                        approval: Some("automatic".into()),
                        members: vec![hermes_teams_core::operations::PlanMemberInput {
                            name: "w1".into(),
                            role: Some("dev".into()),
                            provider: None,
                            model: None,
                            reasoning_effort: None,
                            execution_prompt: None,
                            tool_policy: None,
                        }],
                        tasks: vec![hermes_teams_core::operations::PlanTaskInput {
                            id: Some("t1".into()),
                            subject: "Task".into(),
                            description: None,
                            assignee: Some("w1".into()),
                            dependencies: vec![],
                            kind: None,
                            objective: None,
                            in_scope: None,
                            out_of_scope: None,
                            acceptance: None,
                            verify: None,
                            reviewed_task_id: None,
                            coverage_of: None,
                        }],
                        review_policy: None,
                        profile: None,
                    })
                })
                .expect("create team")
        };

        let t_webui = mk_team("team-webui", Some("webui"));
        let t_legacy = mk_team("team-legacy", None);
        let t_gw = mk_team("team-gw", Some("gateway"));

        state.enqueue_directives(&ws, t_webui.directives);
        state.enqueue_directives(&ws, t_legacy.directives);
        state.enqueue_directives(&ws, t_gw.directives);

        let gw_dirs = state.drain_directives(None, Some("gateway"));
        assert_eq!(gw_dirs.len(), 1);
        assert_eq!(gw_dirs[0].target_host.as_deref(), Some("gateway"));

        let webui_dirs = state.drain_directives(None, Some("webui"));
        assert_eq!(webui_dirs.len(), 2);

        // Age task timestamps so recovery grace window treats them as stranded.
        for tid in [&t_webui.team.id, &t_legacy.team.id, &t_gw.team.id] {
            state.with_engine(&ws, |engine| {
                if let Ok(mut tm) = engine.store().load_team(tid) {
                    for task in &mut tm.tasks {
                        task.updated_at = 1;
                        task.active_since = Some(1);
                    }
                    let _ = engine.store().save_team(&tm);
                }
            });
        }

        let rec_gw = state.recover_workspaces(
            Some(&ws),
            &std::collections::HashSet::new(),
            None,
            Some("gateway"),
        );
        assert_eq!(rec_gw, 1);

        let all_dirs = state.drain_directives(None, None);
        assert_eq!(all_dirs.len(), 1);

        let _ = std::fs::remove_dir_all(&ws);
    }
}
