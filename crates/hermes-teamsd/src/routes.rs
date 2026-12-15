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
use hermes_teams_core::types::EngineDirective;
use hermes_teams_core::{TeamsError, WorkspaceActivityPayload};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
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
        .route("/api/v1/team/detail", get(team_detail_handler))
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
        .route("/api/v1/team/captain-route", post(team_captain_route_handler))
        .route("/api/v1/member/effective-route", post(member_effective_route_handler))
        .route("/api/v1/directives/ack", post(ack_directives_handler))
        .route("/api/v1/recover", post(recover_handler))
        .merge(crate::roles::role_router())
        .with_state(state)
}

async fn health_handler(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": "hermes-teamsd",
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeSecs": state.uptime_secs(),
        "instanceId": state.instance_id(),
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
    /// `etag=0` disables the conditional 304 path (pure query flag, no side effects).
    #[serde(default)]
    etag: Option<String>,
}

async fn state_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<StateQuery>,
) -> Result<Response, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;

    // Polling never ships archives unless explicitly requested (CONTRATO §6 / A §7 F4).
    let include_archived = matches!(
        q.include_archived.as_deref().map(str::trim),
        Some("1" | "true" | "yes")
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

    // Compact JSON + strong ETag so a 2 req/s poll costs 304 instead of 2 KB.
    let body = serde_json::to_vec(&combined)?;
    let etag = format!("\"{:x}\"", Sha256::digest(&body));
    let etag_enabled = !matches!(q.etag.as_deref().map(str::trim), Some("0" | "false" | "no"));
    if etag_enabled {
        let not_modified = headers
            .get(axum::http::header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|inm| {
                inm.split(',')
                    .any(|candidate| candidate.trim().trim_start_matches("W/") == etag)
            });
        if not_modified {
            return Ok(
                (StatusCode::NOT_MODIFIED, [(axum::http::header::ETAG, etag)]).into_response(),
            );
        }
    }

    Ok((
        [
            (axum::http::header::ETAG, etag),
            (
                axum::http::header::CONTENT_TYPE,
                "application/json".to_string(),
            ),
            (axum::http::header::CACHE_CONTROL, "no-cache".to_string()),
        ],
        body,
    )
        .into_response())
}

#[derive(Debug, Deserialize)]
struct TeamDetailQuery {
    #[serde(default)]
    workspace: Option<String>,
    team_id: String,
    #[serde(default)]
    archived: Option<String>,
    /// Session that must own the team (t28/B3). Detail ships full task outputs, so it is
    /// fenced exactly like `/state` instead of being readable by any session that guesses
    /// a team id.
    #[serde(default)]
    session_id: Option<String>,
}

/// Full detail of one team, active or archived (t24/B3).
///
/// `GET /api/v1/state?include_archived=1` ships archive **summaries** (metadata + stats) so the
/// archive list stays inside A §8 (≤100 KB / ≤5 ms) instead of serializing every task output.
/// This read-only endpoint returns the complete snapshot on demand for the selected team.
async fn team_detail_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<TeamDetailQuery>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let is_archived = matches!(
        q.archived.as_deref().map(str::trim),
        Some("1" | "true" | "yes")
    );
    // Fence by session + workspace before reading (t28/B3); `assert_team_session` also
    // covers archived teams.
    let ws = require_web_scope(
        &state,
        q.workspace.as_deref(),
        q.session_id.as_deref(),
        &q.team_id,
    )?;
    let snap = state.with_engine(&ws, |engine| {
        let store = engine.store();
        let path = if is_archived {
            store.archive_dir(&q.team_id).join("team.json")
        } else {
            store.team_file(&q.team_id)
        };
        let raw = std::fs::read(&path).map_err(|_| {
            TeamsError::TeamNotFound(format!("{} (archived={is_archived})", q.team_id))
        })?;
        let mut team: hermes_teams_core::types::TeamState = serde_json::from_slice(&raw)?;
        for task in &mut team.tasks {
            task.run_id = team.runs.get(&task.id).cloned();
        }
        Ok::<_, TeamsError>(hermes_teams_core::snapshot::build_team_snapshot(
            store,
            &team,
            is_archived,
        ))
    })?;
    Ok(Json(json!({ "ok": true, "team": snap })))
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
    let should_try_recovery =
        (is_succeeded || body.truncated) && !body.member.is_empty() && body.member != "system";
    if should_try_recovery {
        let (fired, directives) = state.with_write_engine(&ws, |engine| {
            let sid = subagent_id_for_recovery.as_deref().map(str::trim);
            let Some((task, attempt, directive)) = engine.build_stalled_member_recovery_opts(
                &body.team_id,
                &body.member,
                sid,
                body.truncated,
            ) else {
                return Ok((false, Vec::new()));
            };
            let mut team = engine.store().load_team(&body.team_id)?;
            // The applied continuation is recorded in the durable ledger, not in `bind_orders`
            // (t44/CONTINUATION-EXHAUSTION): that map is a bounded history and an applied
            // continuation stops counting as pending once it binds, so under pressure from
            // other members it disappeared and a second exit started a third turn (T36).
            if let Some(record) = team.continuation_for(&task, &attempt).cloned() {
                if record.exhausted {
                    // Nothing left to grant: idempotently confirm the exhausted attempt.
                    let out = engine.fail_exhausted_attempt(
                        &body.team_id,
                        &task,
                        &attempt,
                        &body.member,
                        sid.unwrap_or_default(),
                        "turn exited repeatedly without closing task",
                    )?;
                    return Ok((false, out.directives));
                }
                if record.subagent_id.as_deref() == sid {
                    let Some((_, _, mut directive)) = engine.build_stalled_member_recovery_opts(
                        &body.team_id,
                        &body.member,
                        sid,
                        body.truncated,
                    ) else {
                        return Ok((false, Vec::new()));
                    };
                    if let EngineDirective::WakeMember { directive_id, .. } = &mut directive {
                        *directive_id = record.directive_id.clone();
                    }
                    return Ok((false, vec![directive]));
                }
                // Second turn of this attempt already ran and did not close the task: persist
                // exhaustion and fail the task terminally before releasing anything, so neither
                // a restart nor the removal of the launch order can grant a third turn.
                team.mark_continuation_exhausted(&task, &attempt);
                engine.store().save_team(&team)?;
                let out = engine.fail_exhausted_attempt(
                    &body.team_id,
                    &task,
                    &attempt,
                    &body.member,
                    sid.unwrap_or_default(),
                    "turn exited repeatedly without closing task",
                )?;
                return Ok((false, out.directives));
            }
            team.note_bind_orders(std::slice::from_ref(&directive));
            let EngineDirective::WakeMember { directive_id, .. } = &directive else {
                return Err(TeamsError::InvalidInput("expected continuation".into()));
            };
            let directive_id = directive_id.clone();
            if let Some(order) = team.bind_orders.get_mut(&directive_id) {
                order.kind = "continuation".into();
            }
            let run_id = team.run_of(&task).map(ToString::to_string);
            team.record_continuation(
                &task,
                &attempt,
                &body.member,
                &directive_id,
                run_id.as_deref(),
                sid,
                2,
            );
            team.record_effect(&directive);
            engine.store().save_team(&team)?;
            Ok((true, vec![directive]))
        })?;
        if !directives.is_empty() {
            // No success response and no ACK before the effect is durably queued; the order
            // persisted above is the retry point if this write fails.
            let ids: Vec<_> = directives
                .iter()
                .map(|d| d.directive_id().to_owned())
                .collect();
            state.enqueue_directives(&ws, directives)?;
            state.ack_team_effects(&ws, &body.team_id, &ids)?;
        }
        auto_recovered = fired;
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
    /// Optional lease window. Poll is always leased; omitting it uses the default window.
    #[serde(default)]
    lease_ms: Option<u64>,
}

/// Default directive lease when the client does not ask for a specific window.
const DEFAULT_POLL_LEASE_MS: u64 = 30_000;

async fn poll_directives_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<PollQuery>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    // An unreadable queue is not an empty queue (t44/RECOVER-FALSE-SUCCESS): never lease
    // "nothing" while pending effects exist that this daemon cannot see.
    if let Some(err) = state.queue_error() {
        return Err(ApiError::service_unavailable(format!(
            "directive queue unavailable: {err}"
        )));
    }
    // CONTRATO §5: poll is always lease-based. Draining on GET deleted the effect before the
    // bridge could apply it, so a crash between poll and effect lost the directive
    // (t18/LEASE). `lease_ms` only tunes the window; a missing value no longer means "drain".
    let lease_ms = q
        .lease_ms
        .unwrap_or(DEFAULT_POLL_LEASE_MS)
        .clamp(1_000, 600_000);
    let items = state.lease_directives(q.workspace.as_deref(), q.host.as_deref(), lease_ms);
    Ok(Json(json!({
        "ok": true,
        "leased": true,
        "leaseMs": lease_ms,
        "directives": items,
    })))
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
    let acked = state.ack_directives(&body.ids)?;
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
    let (recovered, retry_after_ms) = match state.recover_with_retry(
        ws_opt.as_deref(),
        &live,
        body.team_id.as_deref(),
        body.host.as_deref(),
    ) {
        Ok(result) => result,
        Err(err) => {
            // t44/RECOVER-FALSE-SUCCESS: never answer ok when a cancellation or recovery
            // effect could not be made durable. The bridge retries until it succeeds.
            tracing::warn!(%err, "recovery could not persist every effect");
            return Err(ApiError::service_unavailable(format!(
                "recovery incomplete, retry: {err}"
            )));
        }
    };
    if let Some(ws) = ws_opt {
        state.publish_event(&ws, body.team_id, "team_recovered");
    }
    Ok(Json(
        json!({ "ok": true, "recovered": recovered,"retryAfterMs":retry_after_ms }),
    ))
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
            let items =
                state.lease_directives(ws_filter.as_deref(), host_filter.as_deref(), 60_000);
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
    #[serde(default)]
    captain_session_id: Option<String>,
    member_name: String,
    subagent_id: String,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    attempt_id: Option<String>,
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    directive_id: Option<String>,
    /// CAS token: the SID the member carried when the order was issued (t28/B1).
    #[serde(default)]
    previous_subagent_id: Option<String>,
    #[serde(default)]
    spawn_error: Option<String>,
    #[serde(default)]
    terminal: bool,
}

async fn bind_member_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<BindMemberBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    // No implicit workspace or legacy registration on the external callback route.
    let missing = |s: &Option<String>| s.as_deref().is_none_or(|v| v.trim().is_empty());
    if missing(&body.workspace) || missing(&body.captain_session_id) || missing(&body.directive_id)
    {
        return Ok(Json(
            json!({"ok": true, "ignored": true, "reason": "incomplete_tuple"}),
        ));
    }
    let ws = PathBuf::from(body.workspace.as_deref().unwrap_or_default());
    let out = state.with_write_engine(&ws, |engine| {
        if body.terminal {
            return engine.confirm_terminal(
                &body.team_id,
                body.captain_session_id.as_deref().unwrap_or_default(),
                hermes_teams_core::types::BindEvidence {
                    member: body.member_name.clone(),
                    subagent_id: body.subagent_id.clone(),
                    directive_id: body.directive_id.clone(),
                    task_id: body.task_id.clone(),
                    run_id: body.run_id.clone(),
                    attempt_id: body.attempt_id.clone(),
                    bound_at: 0,
                    generation: 0,
                    previous_subagent_id: None,
                },
                body.spawn_error.as_deref().unwrap_or_default(),
            );
        }
        engine.bind_member_run_with_directive(
            &body.team_id,
            &body.member_name,
            &body.subagent_id,
            body.run_id.as_deref(),
            body.captain_session_id.as_deref(),
            body.task_id.as_deref(),
            body.attempt_id.as_deref(),
            body.directive_id.as_deref(),
            body.previous_subagent_id.as_deref(),
            body.spawn_error.clone(),
        )
    })?;
    let ignored = out
        .extra
        .get("ignored")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !ignored {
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
    }
    enqueue_operation_effects(&state, &ws, &out)?;

    state.publish_event(&ws, Some(out.team.id.clone()), "member_bound");
    Ok(Json(json!({
        "ok": true,
        "ignored": ignored,
        "terminalApplied": out.extra.get("terminalApplied").and_then(Value::as_bool).unwrap_or(false),
        "reason": out.extra.get("reason"),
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
    /// Panel mutations carry the captain session; it must match the team's session.
    #[serde(default)]
    captain_session_id: Option<String>,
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

    // Session scoping for panel mutations: a session can only mutate its own teams.
    // The WebUI posts `sessionId` inside the arguments envelope, so accept both places.
    let caller_session = env
        .captain_session_id
        .as_deref()
        .or_else(|| env.args.get("sessionId").and_then(Value::as_str))
        .or_else(|| env.args.get("captainSessionId").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(session) = caller_session {
        let tid = env
            .args
            .get("teamId")
            .or_else(|| env.args.get("team_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if let Some(tid) = tid {
            let mismatch = state.with_engine(&ws, |engine| {
                engine
                    .store()
                    .load_team(&tid)
                    .ok()
                    .is_some_and(|t| t.captain_session_id != session)
            });
            if mismatch {
                return Err(ApiError::from(
                    hermes_teams_core::TeamsError::PermissionDenied(format!(
                        "session does not own team '{tid}'"
                    )),
                ));
            }
        }
    }

    if actor != "captain" && hermes_teams_core::CAPTAIN_TOOL_NAMES.contains(&tool_name.as_str()) {
        return Err(ApiError::from(
            hermes_teams_core::TeamsError::PermissionDenied(format!(
                "tool '{tool_name}' is restricted to captain (actor='{actor}')"
            )),
        ));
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
            let mut out = state.with_write_engine(&ws, |engine| engine.create_team(input))?;
            if full_access {
                out.summary.push_str(
                    " [Full Access mode is ON (authorized by user): team was auto-approved and started intentionally; do NOT delete or halt it for skipping manual review.]",
                );
            }
            enqueue_operation_effects(&state, &ws, &out)?;
            state.publish_event(&ws, Some(out.team.id.clone()), "team_created");
            Ok(Json(compact_tool_output(&out, full_access)))
        }
        "agent_teams_approve" => {
            let team_id = extract_str(&env.args, "teamId", "team_id")?;
            let out = state.with_write_engine(&ws, |engine| engine.approve_team(&team_id))?;
            enqueue_operation_effects(&state, &ws, &out)?;
            state.publish_event(&ws, Some(out.team.id.clone()), "team_approved");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_edit_plan" => {
            let input: EditPlanInput = serde_json::from_value(env.args)?;
            let out = state.with_write_engine(&ws, |engine| engine.edit_plan(input))?;
            state.publish_event(&ws, Some(out.team.id.clone()), "plan_edited");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_add_member" => {
            let input: AddMemberInput = serde_json::from_value(env.args)?;
            let out = state.with_write_engine(&ws, |engine| engine.add_member(input))?;
            enqueue_operation_effects(&state, &ws, &out)?;
            state.publish_event(&ws, Some(out.team.id.clone()), "member_added");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_remove_member" => {
            let team_id = extract_str(&env.args, "teamId", "team_id")?;
            let member = extract_str(&env.args, "name", "member_name")?;
            let out =
                state.with_write_engine(&ws, |engine| engine.remove_member(&team_id, &member))?;
            enqueue_operation_effects(&state, &ws, &out)?;
            state.publish_event(&ws, Some(out.team.id.clone()), "member_removed");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_create_task" => {
            let input: CreateTaskInput = serde_json::from_value(env.args)?;
            let out = state.with_write_engine(&ws, |engine| engine.create_task(input))?;
            enqueue_operation_effects(&state, &ws, &out)?;
            state.publish_event(&ws, Some(out.team.id.clone()), "task_created");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_reassign_task" => {
            let input: ReassignTaskInput = serde_json::from_value(env.args)?;
            let gate = state.clone();
            let (gate_team, gate_task) = (input.team_id.clone(), input.task_id.clone());
            let out = state.with_write_engine(&ws, |engine| {
                engine.reassign_task_with_guard(&input, |team| {
                    // t43/HANDOFF-ORDER-RACE: an order for this task that is queued and still
                    // live may be executed by the current owner; persisting `reassigning` now
                    // would let A claim the same turn after B starts.
                    if gate.pending_order_blocks_handoff(team, &gate_team, &gate_task) {
                        return Err(hermes_teams_core::TeamsError::InvalidInput(format!(
                            "handoff for task '{gate_task}' blocked: an effect for this task is queued and not acknowledged yet; retry after the bridge consumes it"
                        )));
                    }
                    Ok(())
                })
            })?;
            enqueue_operation_effects(&state, &ws, &out)?;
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
            let out = state.with_write_engine(&ws, |engine| {
                engine.claim_task_op(&team_id, &task_id, &claimer)
            })?;
            enqueue_operation_effects(&state, &ws, &out)?;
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
            let out =
                state.with_write_engine(&ws, |engine| engine.update_task(input, Some(&ws)))?;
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
            enqueue_operation_effects(&state, &ws, &out)?;
            state.publish_event(&ws, Some(out.team.id.clone()), "task_updated");
            Ok(Json(compact_tool_output(&out, state.is_full_access())))
        }
        "agent_teams_amend_task" => {
            let input: AmendTaskInput = serde_json::from_value(env.args)?;
            let out = state.with_write_engine(&ws, |engine| engine.amend_task(input))?;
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
                state.with_write_engine(&ws, |engine| engine.send_message_op(input))?;
            state.enqueue_directives(&ws, directives.clone())?;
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
            let out =
                state.with_write_engine(&ws, |engine| engine.resume_team(&team_id, &reason))?;
            enqueue_operation_effects(&state, &ws, &out)?;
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
            let out = state.with_write_engine(&ws, |engine| {
                engine.delete_and_archive(&team_id, reason.as_deref())
            })?;
            state.clear_team_activity(&out.team.id);
            state.enqueue_directives_with_host(
                &ws,
                out.directives.clone(),
                out.team.captain_host.as_deref(),
            )?;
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
    /// WebUI captain session that must own the team (CONTRATO §6, t18/SESSION).
    #[serde(default, alias = "sessionId")]
    captain_session_id: Option<String>,
}

/// Enqueue one operation's effects and drop them from the durable outbox only afterwards
/// (t50).
///
/// Every mutation that persists effects in `TeamState.effect_outbox` (assigns, cancels,
/// relaunches) must go through here: the outbox entry is the retry point when this enqueue
/// fails, and dropping it before the queue accepted the effect would make a delivered-but-
/// unqueued order unrecoverable.
fn enqueue_operation_effects(
    state: &AppState,
    ws: &std::path::Path,
    out: &hermes_teams_core::operations::OperationOutput,
) -> Result<(), ApiError> {
    if out.directives.is_empty() {
        return Ok(());
    }
    state.enqueue_directives(ws, out.directives.clone())?;
    let ids: Vec<String> = out
        .directives
        .iter()
        .map(|d| d.directive_id().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    state.ack_team_effects(ws, &out.team.id, &ids)?;
    Ok(())
}

/// Enforce an explicit `sessionId` + `workspace` on every WebUI mutation.
///
/// The panel always sends both. A missing or empty value used to mean "no check" plus an
/// inferred workspace, so any caller could mutate another session's team (t21/SESSION).
/// CLI compatibility is served by the tool endpoint (`/api/v1/tools/{tool}`), never here.
fn require_web_scope(
    state: &AppState,
    workspace: Option<&str>,
    session: Option<&str>,
    team_id: &str,
) -> Result<std::path::PathBuf, ApiError> {
    let session = session
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::bad_request("sessionId is required for WebUI mutations".to_string())
        })?;
    let workspace = workspace
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::bad_request("workspace is required for WebUI mutations".to_string())
        })?;
    let ws = state.resolve_workspace(Some(workspace));
    assert_team_session(state, &ws, team_id, Some(session))?;
    Ok(ws)
}

/// Reject a WebUI mutation when the caller declared a session that does not own the team.
///
/// The panel always sends `sessionId`; without this check any session could halt, delete,
/// edit the plan of, or update a member of another session's team (t18/SESSION).
fn assert_team_session(
    state: &AppState,
    ws: &std::path::Path,
    team_id: &str,
    session: Option<&str>,
) -> Result<(), ApiError> {
    let Some(session) = session.map(str::trim).filter(|s| !s.is_empty()) else {
        // CLI / tool callers carry no WebUI session; the captain path is unchanged.
        return Ok(());
    };
    let owner = state.with_engine(ws, |engine| {
        let store = engine.store();
        store
            .load_team(team_id)
            .ok()
            .map(|t| t.captain_session_id)
            .or_else(|| {
                store
                    .list_archived_teams()
                    .ok()
                    .and_then(|teams| teams.into_iter().find(|t| t.id == team_id))
                    .map(|t| t.captain_session_id)
            })
    });
    if owner.is_some_and(|owner| owner != session) {
        return Err(ApiError::from(
            hermes_teams_core::TeamsError::PermissionDenied(format!(
                "session does not own team '{team_id}'"
            )),
        ));
    }
    Ok(())
}

async fn plan_approve_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamActionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = require_web_scope(
        &state,
        body.workspace.as_deref(),
        body.captain_session_id.as_deref(),
        &body.team_id,
    )?;
    let out = state.with_write_engine(&ws, |engine| engine.approve_team(&body.team_id))?;
    enqueue_operation_effects(&state, &ws, &out)?;
    state.publish_event(&ws, Some(out.team.id.clone()), "team_approved");
    Ok(Json(serde_json::to_value(out)?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebEditPlanBody {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default, alias = "sessionId")]
    captain_session_id: Option<String>,
    #[serde(flatten)]
    input: EditPlanInput,
}

async fn plan_edit_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<WebEditPlanBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = require_web_scope(
        &state,
        body.workspace.as_deref(),
        body.captain_session_id.as_deref(),
        &body.input.team_id,
    )?;
    let out = state.with_write_engine(&ws, |engine| engine.edit_plan(body.input))?;
    state.publish_event(&ws, Some(out.team.id.clone()), "plan_edited");
    Ok(Json(serde_json::to_value(out)?))
}

async fn plan_feedback_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamActionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = require_web_scope(
        &state,
        body.workspace.as_deref(),
        body.captain_session_id.as_deref(),
        &body.team_id,
    )?;
    let out = state.with_write_engine(&ws, |engine| engine.request_plan_feedback(&body.team_id))?;
    enqueue_operation_effects(&state, &ws, &out)?;
    state.publish_event(&ws, Some(out.team.id.clone()), "plan_feedback");
    Ok(Json(serde_json::to_value(out)?))
}

async fn plan_discard_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamActionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = require_web_scope(
        &state,
        body.workspace.as_deref(),
        body.captain_session_id.as_deref(),
        &body.team_id,
    )?;
    let out = state.with_write_engine(&ws, |engine| engine.discard_staged_plan(&body.team_id))?;
    state.clear_team_activity(&out.team.id);
    state.enqueue_directives_with_host(
        &ws,
        out.directives.clone(),
        out.team.captain_host.as_deref(),
    )?;
    state.publish_event(&ws, Some(out.team.id.clone()), "plan_discarded");
    Ok(Json(serde_json::to_value(out)?))
}

async fn team_halt_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamActionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = require_web_scope(
        &state,
        body.workspace.as_deref(),
        body.captain_session_id.as_deref(),
        &body.team_id,
    )?;
    let out = state.with_write_engine(&ws, |engine| {
        engine.halt_team(&body.team_id, body.reason.as_deref())
    })?;
    state.mark_team_halted_activity(&body.team_id);
    enqueue_operation_effects(&state, &ws, &out)?;

    state.publish_event(&ws, Some(out.team.id.clone()), "team_halted");
    Ok(Json(serde_json::to_value(out)?))
}

async fn team_resume_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamActionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = require_web_scope(
        &state,
        body.workspace.as_deref(),
        body.captain_session_id.as_deref(),
        &body.team_id,
    )?;
    let reason = body.reason.as_deref().unwrap_or("resumed from WebUI");
    let out = state.with_write_engine(&ws, |engine| engine.resume_team(&body.team_id, reason))?;
    enqueue_operation_effects(&state, &ws, &out)?;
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
    #[serde(default, alias = "sessionId")]
    captain_session_id: Option<String>,
}

async fn team_delete_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamDeleteBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = require_web_scope(
        &state,
        body.workspace.as_deref(),
        body.captain_session_id.as_deref(),
        &body.team_id,
    )?;
    let (captain_host, directives) = state.with_write_engine(&ws, |engine| {
        let host = engine
            .store()
            .load_team(&body.team_id)
            .ok()
            .and_then(|t| t.captain_host);
        let dirs = engine.purge_team(&body.team_id, body.archived)?;
        Ok::<_, hermes_teams_core::TeamsError>((host, dirs))
    })?;
    state.enqueue_directives_with_host(&ws, directives, captain_host.as_deref())?;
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
    #[serde(default, alias = "sessionId")]
    captain_session_id: Option<String>,
    #[serde(flatten)]
    input: UpdateMemberInput,
}

async fn member_update_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<WebUpdateMemberBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = require_web_scope(
        &state,
        body.workspace.as_deref(),
        body.captain_session_id.as_deref(),
        &body.input.team_id,
    )?;
    let out = state.with_write_engine(&ws, |engine| engine.update_member(body.input))?;
    enqueue_operation_effects(&state, &ws, &out)?;

    state.publish_event(&ws, Some(out.team.id.clone()), "member_updated");
    Ok(Json(serde_json::to_value(out)?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaptainRouteBody {
    #[serde(default)]
    workspace: Option<String>,
    team_id: String,
    #[serde(default, alias = "sessionId")]
    captain_session_id: Option<String>,
    provider: String,
    model: String,
    #[serde(default)]
    reasoning_effort: Option<String>,
}

/// Update the team's Captain route reference before a turn (PLAN.md §6.3).
/// Only touches `captain_*` fields: member overrides are never rewritten.
async fn team_captain_route_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CaptainRouteBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let provider = body.provider.trim();
    let model = body.model.trim();
    let effort = body
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if provider.is_empty() || model.is_empty() {
        return Err(ApiError::bad_request(
            "captain route requires non-empty provider and model".to_string(),
        ));
    }
    let ws = require_web_scope(
        &state,
        body.workspace.as_deref(),
        body.captain_session_id.as_deref(),
        &body.team_id,
    )?;
    let session = body.captain_session_id.as_deref().unwrap_or("").trim();
    let updated = state.with_write_engine(&ws, |engine| {
        let mut team = engine.store().load_team(&body.team_id)?;
        if !session.is_empty() && team.captain_session_id != session {
            return Err(hermes_teams_core::TeamsError::PermissionDenied(format!(
                "session does not own team '{}'",
                body.team_id
            )));
        }
        let mut changed = false;
        if team.captain_provider.as_deref() != Some(provider) {
            team.captain_provider = Some(provider.to_string());
            changed = true;
        }
        if team.captain_model.as_deref() != Some(model) {
            team.captain_model = Some(model.to_string());
            changed = true;
        }
        if let Some(effort) = effort {
            if team.captain_reasoning_effort.as_deref() != Some(effort) {
                team.captain_reasoning_effort = Some(effort.to_string());
                changed = true;
            }
        }
        if changed {
            team.updated_at = Some(hermes_teams_core::types::now_ms());
            engine.store().save_team(&team)?;
        }
        Ok::<_, hermes_teams_core::TeamsError>(team)
    })?;
    state.publish_event(&ws, Some(updated.id.clone()), "captain_route_updated");
    Ok(Json(json!({
        "ok": true,
        "teamId": updated.id,
        "captainProvider": updated.captain_provider,
        "captainModel": updated.captain_model,
        "captainReasoningEffort": updated.captain_reasoning_effort,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemberEffectiveRouteBody {
    #[serde(default)]
    workspace: Option<String>,
    team_id: String,
    member_name: String,
    #[serde(default, alias = "sessionId")]
    captain_session_id: Option<String>,
    effective_route: Value,
}

/// Persist the effective route resolved by the plugin for one member (audit/panel).
/// Append-only metadata: never mutates the member's configured overrides.
async fn member_effective_route_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MemberEffectiveRouteBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    if !body.effective_route.is_object() {
        return Err(ApiError::bad_request(
            "effectiveRoute must be a JSON object".to_string(),
        ));
    }
    let ws = require_web_scope(
        &state,
        body.workspace.as_deref(),
        body.captain_session_id.as_deref(),
        &body.team_id,
    )?;
    let session = body.captain_session_id.as_deref().unwrap_or("").trim();
    let member_name = body.member_name.trim();
    let updated = state.with_write_engine(&ws, |engine| {
        let mut team = engine.store().load_team(&body.team_id)?;
        if !session.is_empty() && team.captain_session_id != session {
            return Err(hermes_teams_core::TeamsError::PermissionDenied(format!(
                "session does not own team '{}'",
                body.team_id
            )));
        }
        let member = team
            .find_member_mut(member_name)
            .ok_or_else(|| hermes_teams_core::TeamsError::MemberNotFound(member_name.to_string()))?;
        member.effective_route = Some(body.effective_route.clone());
        team.updated_at = Some(hermes_teams_core::types::now_ms());
        engine.store().save_team(&team)?;
        Ok::<_, hermes_teams_core::TeamsError>(team)
    })?;
    state.publish_event(&ws, Some(updated.id.clone()), "member_effective_route");
    Ok(Json(json!({
        "ok": true,
        "teamId": updated.id,
        "member": member_name,
        "effectiveRoute": body.effective_route,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TeamResolutionBody {
    #[serde(default)]
    workspace: Option<String>,
    team_id: String,
    #[serde(default)]
    resolution: String,
    #[serde(default, alias = "sessionId")]
    captain_session_id: Option<String>,
}

async fn team_resolution_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TeamResolutionBody>,
) -> Result<Json<Value>, ApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let ws = require_web_scope(
        &state,
        body.workspace.as_deref(),
        body.captain_session_id.as_deref(),
        &body.team_id,
    )?;
    let out = state.with_write_engine(&ws, |engine| {
        engine.set_resolution(&body.team_id, body.resolution)
    })?;
    state.publish_event(&ws, Some(out.team.id.clone()), "resolution_saved");
    Ok(Json(serde_json::to_value(out)?))
}

/// Compact tool response for LLM tool calls (avoids bloating Captain context with 50KB of historical outputs).
/// Tool responses are fed back into the Captain's context; a 500-task team must not return
/// ~80 KB on every update (B3/t18 §8: ≤8 KB). When the projection exceeds the budget the
/// task list is collapsed to the task the operation touched (or none) plus counters.
const MAX_TOOL_RESPONSE_BYTES: usize = 8 * 1024;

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
                "roleTemplateId": m.role_template_id,
                "skills": m.skills,
                "effectiveRoute": m.effective_route,
            })
        })
        .collect();
    let touched_task = out
        .extra
        .get("taskId")
        .and_then(Value::as_str)
        .map(str::to_string);
    // Large teams are summarized up-front: projecting 500 tasks only to discard them cost
    // ~65 ms on the Pi (B3/t18). Small teams keep the full list.
    let summarize_tasks = out.team.tasks.len() > 40;
    let tasks: Vec<Value> = out
        .team
        .tasks
        .iter()
        .filter(|t| !summarize_tasks || touched_task.as_deref() == Some(t.id.as_str()))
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
                "runId": t.run_id,
                "writeScopes": t.write_scopes,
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
    let too_big = serde_json::to_vec(&obj)
        .map(|bytes| bytes.len() > MAX_TOOL_RESPONSE_BYTES)
        .unwrap_or(false);
    if summarize_tasks || too_big {
        let kept: Vec<Value> = if summarize_tasks {
            tasks
        } else {
            tasks
                .into_iter()
                .filter(|t| touched_task.as_deref() == t.get("id").and_then(Value::as_str))
                .collect()
        };
        if let Some(map) = obj.as_object_mut() {
            map.insert(
                "taskCount".to_string(),
                serde_json::json!(out.team.tasks.len()),
            );
            map.insert("tasksOmitted".to_string(), serde_json::json!(true));
            map.insert("tasks".to_string(), Value::Array(kept));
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
#[derive(Debug)]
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

    fn service_unavailable(message: String) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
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

impl From<std::io::Error> for ApiError {
    fn from(err: std::io::Error) -> Self {
        // Durability failures are server-side: the effect was not persisted, so the client must
        // retry instead of believing it was accepted (t40/LEASE-PERSIST-FAILURE).
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("durable state write failed: {err}"),
        }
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

    include!("core40.rs");
    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_workspace() -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("hermes-teamsd-test-{}-{n}", std::process::id()));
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
        state
            .enqueue_directives(
                &ws,
                vec![EngineDirective::WakeCaptain {
                    directive_id: String::new(),
                    team_id: "t-sse".to_string(),
                    captain_session_id: "cap-1".to_string(),
                    message: "hello-sse".to_string(),
                }],
            )
            .expect("enqueue");

        let (event_name, data_line) = sse_task.await.expect("sse task");
        assert!(started.elapsed() < Duration::from_millis(250));
        assert_eq!(event_name, "directive");
        let payload: Value = serde_json::from_str(&data_line).expect("parse sse data");
        assert_eq!(payload["directive"]["kind"], "wake_captain");
        assert_eq!(payload["directive"]["message"], "hello-sse");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn directives_poll_leases_by_default_and_ack_requires_delivery() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;

        state
            .enqueue_directives(
                &ws,
                vec![EngineDirective::WakeCaptain {
                    directive_id: String::new(),
                    team_id: "t-poll".to_string(),
                    captain_session_id: "cap-2".to_string(),
                    message: "hello-poll".to_string(),
                }],
            )
            .expect("enqueue");

        // An ACK for an id that was never leased must not delete the pending effect.
        let (s0, b0) = http_json(
            addr,
            "POST",
            "/api/v1/directives/ack",
            Some(json!({ "ids": [1] })),
        )
        .await;
        assert_eq!(s0, 200);
        assert_eq!(b0["acked"], 0, "ACK sin entrega no puede drenar la cola");

        let (status, body) = http_json(addr, "GET", "/api/v1/directives/poll", None).await;
        assert_eq!(status, 200);
        assert_eq!(body["ok"], true);
        assert_eq!(body["leased"], true, "poll sin lease_ms también arrienda");
        let dirs = body["directives"].as_array().expect("directives array");
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0]["directive"]["kind"], "wake_captain");
        assert_eq!(dirs[0]["directive"]["message"], "hello-poll");
        let id = dirs[0]["id"].as_u64().expect("queue id");

        // Leased, not drained: an immediate second poll sees nothing.
        let (status2, body2) = http_json(addr, "GET", "/api/v1/directives/poll", None).await;
        assert_eq!(status2, 200);
        assert_eq!(body2["directives"].as_array().expect("arr").len(), 0);

        // ACK after the effect removes it; the queue stays empty afterwards.
        let (sa, acked) = http_json(
            addr,
            "POST",
            "/api/v1/directives/ack",
            Some(json!({ "ids": [id] })),
        )
        .await;
        assert_eq!(sa, 200);
        assert_eq!(acked["acked"], 1);
        let (_, body3) = http_json(addr, "GET", "/api/v1/directives/poll", None).await;
        assert!(body3["directives"].as_array().expect("arr").is_empty());

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn panel_mutations_are_fenced_by_session() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;
        let team_id = state.with_engine(&ws, |engine| {
            let input: CreateTeamInput = serde_json::from_value(json!({
                "name": "session-fence",
                "captainSessionId": "sess-owner",
                "approval": "automatic",
                "members": [{ "name": "w1", "role": "engineer" }]
            }))
            .expect("parse create");
            engine.create_team(input).expect("create").team.id
        });

        let ws_s = ws.to_string_lossy().to_string();
        // t21/SESSION: el panel envía sesión y workspace; una sesión ajena no muta nada.
        let (status, _) = http_json(
            addr,
            "POST",
            "/api/v1/team/halt",
            Some(json!({
                "workspace": ws_s,
                "teamId": team_id,
                "sessionId": "sess-other",
                "reason": "nope"
            })),
        )
        .await;
        assert_eq!(status, 403, "otra sesión no puede detener el equipo");

        let (status, _) = http_json(
            addr,
            "POST",
            "/api/v1/team/halt",
            Some(json!({
                "workspace": ws_s,
                "teamId": team_id,
                "sessionId": "sess-owner",
                "reason": "ok"
            })),
        )
        .await;
        assert_eq!(status, 200);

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
            let task_input: CreateTaskInput = serde_json::from_value(json!({
                "teamId": tid,
                "subject": "Finish work",
                "description": "Do the thing",
                "assignee": "worker-a"
            }))
            .expect("parse create task");
            let t_out = engine.create_task(task_input).expect("create task");
            let task = &t_out.team.tasks[0];
            assert_eq!(task.status, TaskStatus::Claimed);
            assert!(engine
                .build_stalled_member_recovery(&tid, "worker-a", Some("sub-1"))
                .is_none());
            let order = t_out
                .team
                .bind_orders
                .values()
                .find(|order| order.task_id.as_ref() == Some(&task.id))
                .expect("assignment");
            let out = engine
                .bind_member_run_with_directive(
                    &tid,
                    "worker-a",
                    "sub-1",
                    task.run_id.as_deref(),
                    Some("cap-rec"),
                    Some(&task.id),
                    task.attempt_id.as_deref(),
                    Some(&order.directive_id),
                    None,
                    None,
                )
                .expect("bind");
            assert_eq!(out.team.bind_evidence.len(), 1);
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

        let drained = state.lease_directives(None, None, 60_000);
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
        assert!(state.lease_directives(None, None, 60_000).is_empty());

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
        assert!(state.lease_directives(None, None, 60_000).is_empty());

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
                            role_template_id: None,
                            skills: Vec::new(),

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
                            write_scopes: None,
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

        let teams = [&t_webui, &t_legacy, &t_gw];
        for out in teams {
            enqueue_operation_effects(&state, &ws, out).unwrap();
        }
        let bind_ack = |item: &crate::state::QueuedDirective| {
            let out = teams
                .iter()
                .find(|o| o.directives[0].directive_id() == item.directive.directive_id())
                .unwrap();
            let tid = &out.team.id;
            let order = out
                .team
                .bind_orders
                .values()
                .find(|o| o.directive_id == item.directive.directive_id())
                .unwrap();
            state.with_engine(&ws, |engine| {
                let sid = format!("sid-{tid}");
                let bound = engine
                    .bind_member_run_with_directive(
                        tid,
                        "w1",
                        &sid,
                        order.run_id.as_deref(),
                        Some(&out.team.captain_session_id),
                        order.task_id.as_deref(),
                        order.attempt_id.as_deref(),
                        Some(&order.directive_id),
                        None,
                        None,
                    )
                    .expect("bind leased order");
                assert_eq!(bound.team.bind_evidence.len(), 1);
                assert_eq!(bound.team.bind_evidence[0].subagent_id, sid);
                assert!(bound.team.effect_outbox.is_empty());
            });
            assert_eq!(state.ack_directives(&[item.id]).unwrap(), 1);
        };

        // Leased delivery + ACK replaces the removed destructive drain.
        let gw_dirs = state.lease_directives(None, Some("gateway"), 60_000);
        assert_eq!(gw_dirs.len(), 1);
        assert_eq!(gw_dirs[0].target_host.as_deref(), Some("gateway"));
        gw_dirs.iter().for_each(&bind_ack);

        let webui_dirs = state.lease_directives(None, Some("webui"), 60_000);
        assert_eq!(webui_dirs.len(), 2);
        webui_dirs.iter().for_each(&bind_ack);

        // Age task timestamps so recovery grace window treats them as stranded.
        for tid in [&t_webui.team.id, &t_legacy.team.id, &t_gw.team.id] {
            state.with_engine(&ws, |engine| {
                let mut tm = engine.store().load_team(tid).unwrap();
                for task in &mut tm.tasks {
                    task.updated_at = 1;
                    task.active_since = Some(1);
                }
                engine.store().save_team(&tm).unwrap();
            });
        }
        let snapshot = |tid: &str| {
            state.with_engine(&ws, |e| {
                serde_json::to_value(e.store().load_team(tid).unwrap()).unwrap()
            })
        };
        let web = snapshot(&t_webui.team.id);
        let legacy = snapshot(&t_legacy.team.id);
        let rec_gw = state.recover_workspaces(
            Some(&ws),
            &std::collections::HashSet::new(),
            None,
            Some("gateway"),
        );
        assert_eq!(rec_gw, 1);
        assert_eq!(snapshot(&t_webui.team.id), web);
        assert_eq!(snapshot(&t_legacy.team.id), legacy);
        let all_dirs = state.lease_directives(None, None, 60_000);
        assert_eq!(all_dirs.len(), 1);
        assert_eq!(all_dirs[0].target_host.as_deref(), Some("gateway"));
        assert!(
            matches!(&all_dirs[0].directive, EngineDirective::SpawnMember{team_id,..} | EngineDirective::WakeMember{team_id,..} if team_id == &t_gw.team.id)
        );
        assert_eq!(state.ack_directives(&[all_dirs[0].id]).unwrap(), 1);
        let gateway = snapshot(&t_gw.team.id);
        assert_eq!(
            state.recover_workspaces(
                Some(&ws),
                &std::collections::HashSet::new(),
                None,
                Some("webui")
            ),
            2
        );
        assert_eq!(snapshot(&t_gw.team.id), gateway);
        let inverse = state.lease_directives(None, None, 60_000);
        assert_eq!(inverse.len(), 2);
        for out in [&t_webui, &t_legacy] {
            assert!(inverse.iter().any(|d| d.target_host == out.team.captain_host && matches!(&d.directive, EngineDirective::SpawnMember{team_id,..} | EngineDirective::WakeMember{team_id,..} if team_id == &out.team.id)));
        }
        assert_eq!(
            state
                .ack_directives(&inverse.iter().map(|d| d.id).collect::<Vec<_>>())
                .unwrap(),
            2
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Raw HTTP helper that also returns the response headers (ETag / 304 checks).
    async fn http_raw(addr: std::net::SocketAddr, request: String) -> (u16, String, String) {
        tokio::task::spawn_blocking(move || {
            let mut stream = StdTcpStream::connect(addr).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set timeout");
            stream.write_all(request.as_bytes()).expect("write head");
            let mut resp = Vec::new();
            stream.read_to_end(&mut resp).expect("read resp");
            let text = String::from_utf8_lossy(&resp).to_string();
            let (head, body) = text.split_once("\r\n\r\n").expect("http split");
            let status: u16 = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse().ok())
                .expect("status code");
            (status, head.to_string(), body.to_string())
        })
        .await
        .expect("join http_raw")
    }

    #[tokio::test]
    async fn directives_poll_lease_requires_ack_and_dedupes_by_directive_id() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;

        let mk = |id: &str| EngineDirective::WakeCaptain {
            directive_id: id.to_string(),
            team_id: "t-lease".to_string(),
            captain_session_id: "cap-lease".to_string(),
            message: "lease-me".to_string(),
        };
        // Same effect queued twice -> a single delivery (durable dedup key).
        state
            .enqueue_directives(&ws, vec![mk("dir-fixed"), mk("dir-fixed")])
            .expect("enqueue");

        let (status, body) =
            http_json(addr, "GET", "/api/v1/directives/poll?lease_ms=1000", None).await;
        assert_eq!(status, 200);
        let first = body["directives"].as_array().expect("array").clone();
        assert_eq!(first.len(), 1, "dedup por directive_id");
        assert_eq!(body["leased"], true);
        let id = first[0]["id"].as_u64().expect("queue id");

        // Leased, not drained: another poll inside the window is served nothing (no double delivery).
        let (_s, body2) =
            http_json(addr, "GET", "/api/v1/directives/poll?lease_ms=1000", None).await;
        assert!(body2["directives"].as_array().expect("arr").is_empty());

        // Expired lease without ACK -> the same effect reappears (at-least-once, never lost).
        tokio::time::sleep(Duration::from_millis(1_150)).await;
        let (_s2, body2b) =
            http_json(addr, "GET", "/api/v1/directives/poll?lease_ms=1000", None).await;
        let recovered = body2b["directives"].as_array().expect("arr").clone();
        assert_eq!(
            recovered.len(),
            1,
            "lease vencido sin ACK no pierde el efecto"
        );
        assert_eq!(recovered[0]["directive"]["directive_id"], "dir-fixed");

        let (ack_status, acked) = http_json(
            addr,
            "POST",
            "/api/v1/directives/ack",
            Some(json!({ "ids": [id] })),
        )
        .await;
        assert_eq!(ack_status, 200);
        assert_eq!(acked["acked"], 1);

        let (_s3, body3) =
            http_json(addr, "GET", "/api/v1/directives/poll?lease_ms=1000", None).await;
        assert!(body3["directives"].as_array().expect("arr").is_empty());

        // An applied effect is never re-queued (dedup window survives the ACK).
        state
            .enqueue_directives(&ws, vec![mk("dir-fixed")])
            .expect("enqueue");
        let (_s4, body4) =
            http_json(addr, "GET", "/api/v1/directives/poll?lease_ms=1000", None).await;
        assert!(body4["directives"].as_array().expect("arr").is_empty());

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn bind_callback_without_or_with_stale_run_never_mutates() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;

        let (team_id, order, run, attempt) = state.with_engine(&ws, |engine| {
            let created = engine
                .create_team(
                    serde_json::from_value(json!({
                        "name": "bind-fence",
                        "captainSessionId": "cap-bind",
                        "approval": "automatic",
                        "members": [{ "name": "w1", "role": "engineer" }],
                        "tasks": [{ "subject": "work", "assignee": "w1" }]
                    }))
                    .expect("create"),
                )
                .expect("team");
            let task = created.team.find_task("t1").expect("task");
            (
                created.team.id.clone(),
                created.team.bind_orders.keys().next().unwrap().clone(),
                task.run_id.clone().expect("run persistido en el claim"),
                task.attempt_id.clone().expect("attempt"),
            )
        });

        // 1. No runId -> ignored, subagent not registered.
        let (st, body) = http_json(
            addr,
            "POST",
            "/api/v1/members/bind",
            Some(json!({
                "workspace": ws.to_string_lossy(),
                "teamId": team_id,
                "directiveId": order,
                "memberName": "w1",
                "captainSessionId": "cap-bind",
                "subagentId": "sub-evil"
            })),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(body["ignored"], true);
        assert_eq!(body["reason"], "missing_run_id");
        let untouched = state.with_engine(&ws, |engine| {
            engine.store().load_team(&team_id).expect("load").members[0]
                .id
                .clone()
        });
        assert_eq!(untouched, "", "un bind sin runId no debe registrar el SID");

        // 2. Superseded run -> ignored as well.
        let (_, body2) = http_json(
            addr,
            "POST",
            "/api/v1/members/bind",
            Some(json!({
                "workspace": ws.to_string_lossy(),
                "teamId": team_id,
                "directiveId": order,
                "captainSessionId": "cap-bind",
                "memberName": "w1",
                "subagentId": "sub-evil",
                "taskId": "t1",
                "attemptId": attempt,
                "runId": "00000000-0000-4000-8000-000000000000"
            })),
        )
        .await;
        assert_eq!(body2["ignored"], true);
        assert_eq!(body2["reason"], "stale_run");

        // 3. Matching tuple -> bound.
        let (_, body3) = http_json(
            addr,
            "POST",
            "/api/v1/members/bind",
            Some(json!({
                "workspace": ws.to_string_lossy(),
                "teamId": team_id,
                "directiveId": order,
                "captainSessionId": "cap-bind",
                "memberName": "w1",
                "subagentId": "sub-good",
                "taskId": "t1",
                "attemptId": attempt,
                "runId": run
            })),
        )
        .await;
        assert_eq!(body3["ignored"], false);
        let bound = state.with_engine(&ws, |engine| {
            engine.store().load_team(&team_id).expect("load").members[0]
                .id
                .clone()
        });
        assert_eq!(bound, "sub-good");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn state_is_scoped_by_session_and_serves_etag_304() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;

        state.with_engine(&ws, |engine| {
            for (name, sid) in [("scope-a", "sess-a"), ("scope-b", "sess-b")] {
                let created = engine
                    .create_team(
                        serde_json::from_value(json!({
                            "name": name,
                            "captainSessionId": sid,
                            "approval": "automatic",
                            "members": [{ "name": "w1", "role": "engineer" }],
                            "tasks": [{ "subject": "work", "assignee": "w1" }]
                        }))
                        .expect("create"),
                    )
                    .expect("team");
                engine
                    .delete_and_archive(&created.team.id, Some("test archive"))
                    .expect("archive");
            }
        });

        let req = |extra: &str| {
            format!(
                "GET /api/v1/state?session_id=sess-a{extra} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
            )
        };
        let (status, head, body) = http_raw(addr, req("")).await;
        assert_eq!(status, 200);
        let payload: Value = serde_json::from_str(&body).expect("json");
        assert!(payload["teams"].as_array().expect("teams").is_empty());
        assert!(
            payload["archived"].as_array().expect("archived").is_empty(),
            "el sondeo normal no transporta archivados"
        );
        assert_eq!(
            payload["archivedCount"], 1,
            "el contador solo cuenta archivados de la propia sesión"
        );
        let etag = head
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("etag:"))
            .map(|l| l["etag:".len()..].trim().to_string())
            .expect("etag header");
        assert!(etag.starts_with('"'), "ETag fuerte entre comillas: {etag}");

        let conditional = format!(
            "GET /api/v1/state?session_id=sess-a HTTP/1.1\r\nHost: 127.0.0.1\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
        );
        let (status304, _head304, body304) = http_raw(addr, conditional).await;
        assert_eq!(status304, 304, "segundo sondeo idéntico debe ser 304");
        assert!(body304.is_empty());

        let (_, _, body_all) = http_raw(addr, req("&include_archived=1")).await;
        let payload_all: Value = serde_json::from_str(&body_all).expect("json");
        let archived_all = payload_all["archived"].as_array().expect("archived");
        assert_eq!(archived_all.len(), 1);
        assert_eq!(archived_all[0]["captainSessionId"], "sess-a");

        let _ = std::fs::remove_dir_all(&ws);
    }

    // t21/SESSION — una mutación WebUI sin sesión y workspace explícitos no puede pasar.
    #[tokio::test]
    async fn webui_mutations_require_explicit_session_and_workspace() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;
        let tid = state.with_engine(&ws, |engine| {
            engine
                .create_team(
                    serde_json::from_value(json!({
                        "name": "web-scope",
                        "captainSessionId": "web-a",
                        "approval": "manual",
                        "members": [{ "name": "w1", "role": "engineer" }],
                        "tasks": [{ "subject": "s", "assignee": "w1" }]
                    }))
                    .expect("create"),
                )
                .expect("team")
                .team
                .id
        });
        let ws_s = ws.to_string_lossy().to_string();
        let phase = |state: &AppState, ws: &std::path::Path, tid: &str| {
            state.with_engine(ws, |engine| {
                engine.store().load_team(tid).expect("load").phase
            })
        };

        // Sesión ausente / vacía: 400 y sin efecto.
        let (st, _) = http_json(
            addr,
            "POST",
            "/api/v1/plan/approve",
            Some(json!({ "workspace": ws_s, "teamId": tid })),
        )
        .await;
        assert_eq!(st, 400, "sin sessionId debe rechazarse");
        let (st, _) = http_json(
            addr,
            "POST",
            "/api/v1/plan/approve",
            Some(json!({ "workspace": ws_s, "teamId": tid, "sessionId": "   " })),
        )
        .await;
        assert_eq!(st, 400, "una sesión vacía debe rechazarse");

        // Workspace ausente: ya no se infiere.
        let (st, _) = http_json(
            addr,
            "POST",
            "/api/v1/plan/approve",
            Some(json!({ "teamId": tid, "sessionId": "web-a" })),
        )
        .await;
        assert_eq!(st, 400, "sin workspace debe rechazarse");

        // Sesión ajena: 403 y el plan sigue en staging.
        let (st, _) = http_json(
            addr,
            "POST",
            "/api/v1/plan/approve",
            Some(json!({ "workspace": ws_s, "teamId": tid, "sessionId": "web-b" })),
        )
        .await;
        assert_eq!(st, 403, "una sesión ajena no puede aprobar el plan");
        assert_eq!(
            phase(&state, &ws, &tid),
            Some(hermes_teams_core::TeamPhase::Staged),
            "las peticiones denegadas no mutan el equipo"
        );

        // Sesión y workspace válidos: 200.
        let (st, _) = http_json(
            addr,
            "POST",
            "/api/v1/plan/approve",
            Some(json!({ "workspace": ws_s, "teamId": tid, "sessionId": "web-a" })),
        )
        .await;
        assert_eq!(st, 200, "la sesión dueña sí puede aprobar");

        let _ = std::fs::remove_dir_all(&ws);
    }

    // t21/B2 — un segundo daemon no puede escribir un store que ya tiene dueño.
    #[tokio::test]
    async fn second_daemon_refuses_a_shared_store() {
        let ws_a = temp_workspace();
        let ws_b = temp_workspace();
        let shared = temp_workspace();
        let state_a = AppState::new(AuthMode::Legacy, ws_a.clone(), TeamsConfig::default());
        let state_b = AppState::new(AuthMode::Legacy, ws_b.clone(), TeamsConfig::default());
        // Cada daemon posee su propio default y el mismo proceso puede reclamarlo dos veces
        // (la caché evita un segundo flock que se bloquearía a sí mismo).
        state_a.claim_store(&ws_a).expect("A owns ws_a");
        state_a.claim_store(&ws_a).expect("reclaim is cached");
        state_b.claim_store(&ws_b).expect("B owns ws_b");

        let create = |state: &AppState, name: &str| {
            state.with_write_engine(&shared, |engine| {
                engine.create_team(
                    serde_json::from_value(json!({
                        "name": name,
                        "captainSessionId": format!("sess-{name}"),
                        "approval": "automatic",
                        "members": [{ "name": "w1", "role": "engineer" }],
                        "tasks": []
                    }))
                    .expect("create"),
                )
            })
        };
        create(&state_a, "own-a").expect("A escribe el store compartido");

        let err = create(&state_b, "own-b").expect_err("B debe ser rechazado");
        let msg = format!("{err}");
        assert!(
            msg.contains("already owned"),
            "la causa del rechazo debe ser el lock del store: {msg}"
        );

        // Estado intacto: solo el equipo del dueño, sin escritura parcial ajena.
        let names = state_a.with_engine(&shared, |engine| {
            engine
                .store()
                .list_active_teams()
                .expect("list")
                .into_iter()
                .map(|t| t.name)
                .collect::<Vec<_>>()
        });
        assert_eq!(names, vec!["own-a".to_string()]);

        let _ = std::fs::remove_dir_all(&ws_a);
        let _ = std::fs::remove_dir_all(&ws_b);
        let _ = std::fs::remove_dir_all(&shared);
    }

    // t24/B1 — a replayed launch order never rebinds a newer execution; the accepted bind is
    // durable evidence exposed flat by `agent_teams_status`.
    #[tokio::test]
    async fn explicit_claim_terminal_handoff_and_grace() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;
        let id = state.with_engine(&ws, |e| {
            let mut t=e.create_team(serde_json::from_value(json!({"name":"handoff","captainSessionId":"s","approval":"automatic","members":[{"name":"a"},{"name":"b"}],"tasks":[{"id":"t1","subject":"work","assignee":"a"}]})).unwrap()).unwrap().team;
            t.tasks[0].status=hermes_teams_core::types::TaskStatus::Pending;
            t.members[0].status=hermes_teams_core::types::MemberStatus::Idle;
            t.members[0].id="prev".into();
            t.bind_orders.clear(); e.store().save_team(&t).unwrap(); t.id
        });
        let load = || state.with_engine(&ws, |e| e.store().load_team(&id).unwrap());
        let (code, res) = http_json(
            addr,
            "POST",
            "/api/v1/tools/agent_teams_claim_task",
            Some(json!({"workspace":ws,"actor":"a","args":{"teamId":id,"taskId":"t1"}})),
        )
        .await;
        assert_eq!(code, 200, "{res}");
        let t = load();
        let order = t
            .bind_orders
            .values()
            .next()
            .expect("claim must persist order");
        let mut body = json!({"workspace":ws,"teamId":id,"captainSessionId":"s","memberName":"a","subagentId":"sid","taskId":"t1","attemptId":order.attempt_id,"runId":order.run_id,"directiveId":order.directive_id,"previousSubagentId":"wrong"});
        let bind = |b| http_json(addr, "POST", "/api/v1/members/bind", Some(b));
        assert_eq!(bind(body.clone()).await.1["ignored"], true);
        assert_eq!(load(), t);
        let mut unchanged = body.clone();
        unchanged["subagentId"] = json!("prev");
        assert_eq!(bind(unchanged).await.1["ignored"], true);
        assert_eq!(load(), t);
        body["previousSubagentId"] = json!("prev");
        assert_eq!(bind(body.clone()).await.1["ignored"], false);
        assert_eq!(bind(body.clone()).await.1["ignored"], true);
        let recover = || {
            http_json(
                addr,
                "POST",
                "/api/v1/recover",
                Some(json!({"workspace":ws,"activeSubagentIds":[]})),
            )
        };
        assert!(recover().await.1["retryAfterMs"].as_u64().unwrap() > 0);
        let (code, out) = http_json(
            addr,
            "POST",
            "/api/v1/tools/agent_teams_reassign_task",
            Some(json!({"workspace":ws,"args":{"teamId":id,"taskId":"t1","assignee":"b"}})),
        )
        .await;
        assert_eq!(code, 200, "{out}");
        recover().await;
        let pending = load();
        assert_eq!(pending.tasks[0].assignee.as_deref(), Some("a"));
        assert_eq!(pending.tasks[0].reassigning, Some(true));
        body["terminal"] = json!(true);
        body["spawnError"] = json!("timeout");
        for key in [
            "taskId",
            "attemptId",
            "runId",
            "directiveId",
            "subagentId",
            "captainSessionId",
            "memberName",
        ] {
            let mut bad = body.clone();
            bad[key] = json!("stale");
            assert_ne!(bind(bad).await.1["terminalApplied"], true);
            assert_eq!(load(), pending);
        }
        let out = bind(body.clone()).await.1;
        assert_eq!(out["terminalApplied"], true, "{out}");
        let done = load();
        assert_eq!(done.tasks[0].assignee.as_deref(), Some("b"));
        assert_eq!(
            done.bind_orders
                .values()
                .filter(|o| o.member == "b")
                .count(),
            1
        );
        let replay = bind(body.clone()).await.1;
        assert_eq!(replay["terminalApplied"], true);
        assert_eq!(replay["directives"], json!([]));
        assert_eq!(load(), done);
        let mut changed = body.clone();
        changed["spawnError"] = json!("changed");
        assert_ne!(bind(changed).await.1["terminalApplied"], true);
        // Normal watchdog exit, without a requested handoff, blocks automatic redispatch.
        let next = done.bind_orders.values().find(|o| o.member == "b").unwrap();
        let mut b = json!({"workspace":ws,"teamId":id,"captainSessionId":"s","memberName":"b","subagentId":"sid-b","taskId":"t1","attemptId":next.attempt_id,"runId":next.run_id,"directiveId":next.directive_id});
        assert_eq!(bind(b.clone()).await.1["ignored"], false);
        b["terminal"] = json!(true);
        b["spawnError"] = json!("failed");
        assert_eq!(bind(b.clone()).await.1["terminalApplied"], true);
        let released = load();
        assert_eq!(released.terminal_evidence.len(), 2);
        assert_eq!(
            released.tasks[0].status,
            hermes_teams_core::types::TaskStatus::Pending
        );
        assert_eq!(released.members[1].spawn_error.as_deref(), Some("failed"));
        assert_eq!(bind(b).await.1["terminalApplied"], true);
        assert_eq!(load(), released);
        // A newer generation invalidates a previously valid receipt, even if the SID is reused.
        state.with_engine(&ws, |e| {
            e.bind_member_session(&id, "a", "sid", None).unwrap()
        });
        let newer = load();
        assert_ne!(bind(body).await.1["terminalApplied"], true);
        assert_eq!(load(), newer);
    }

    #[tokio::test]
    async fn bind_replay_is_fenced_and_status_exposes_durable_evidence() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;
        let team_id = state.with_engine(&ws, |engine| {
            let input: CreateTeamInput = serde_json::from_value(json!({
                "name": "bind-replay",
                "captainSessionId": "sess-bind",
                "approval": "automatic",
                "members": [{ "name": "w1", "role": "engineer" }],
                "tasks": [{ "id": "t1", "subject": "uno", "assignee": "w1" }]
            }))
            .expect("parse create");
            engine.create_team(input).expect("create").team.id
        });
        let (run1, att1) = state.with_engine(&ws, |engine| {
            let team = engine.store().load_team(&team_id).expect("load");
            let t = team.find_task("t1").expect("t1");
            (
                t.run_id.clone().expect("run"),
                t.attempt_id.clone().expect("attempt"),
            )
        });
        // The daemon issued `dir-1` for this execution (t28/B1): only issued orders bind.
        state.with_engine(&ws, |engine| {
            let mut team = engine.store().load_team(&team_id).expect("load");
            team.bind_orders.insert(
                "dir-1".to_string(),
                hermes_teams_core::types::BindOrder {
                    directive_id: "dir-1".to_string(),
                    kind: "spawn_member".to_string(),
                    member: "w1".to_string(),
                    run_id: Some(run1.clone()),
                    task_id: Some("t1".to_string()),
                    attempt_id: Some(att1.clone()),
                    previous_subagent_id: None,
                    issued_at: 1,
                },
            );
            engine.store().save_team(&team).expect("save order");
        });
        let body = |sid: &str, dir: &str| {
            json!({
                "workspace": ws.to_string_lossy(),
                "teamId": team_id,
                "captainSessionId": "sess-bind",
                "memberName": "w1",
                "subagentId": sid,
                "taskId": "t1",
                "attemptId": att1,
                "runId": run1,
                "directiveId": dir,
            })
        };

        let (s1, b1) = http_json(
            addr,
            "POST",
            "/api/v1/members/bind",
            Some(body("sa-1", "dir-1")),
        )
        .await;
        assert_eq!(s1, 200);
        assert_ne!(
            b1["ignored"],
            json!(true),
            "primer bind debe aplicarse: {b1}"
        );

        // Evidencia durable y plana en el status.
        let status = state.with_engine(&ws, |engine| engine.team_status(&team_id).expect("status"));
        let bindings = status["bindings"].as_array().expect("bindings");
        assert_eq!(bindings.len(), 1, "{status}");
        assert_eq!(bindings[0]["directiveId"], "dir-1");
        assert_eq!(bindings[0]["subagentId"], "sa-1");
        assert_eq!(bindings[0]["attemptId"], att1);
        assert_eq!(bindings[0]["runId"], run1);

        // Reenvío idéntico: idempotente, sin mutación.
        let (s2, b2) = http_json(
            addr,
            "POST",
            "/api/v1/members/bind",
            Some(body("sa-1", "dir-1")),
        )
        .await;
        assert_eq!(s2, 200);
        assert_eq!(b2["ignored"], json!(true));
        assert_eq!(b2["reason"], "already_bound");

        // Misma orden con otro SID: replay, nunca rebindea la ejecución viva.
        let (s3, b3) = http_json(
            addr,
            "POST",
            "/api/v1/members/bind",
            Some(body("sa-2", "dir-1")),
        )
        .await;
        assert_eq!(s3, 200);
        assert_eq!(b3["ignored"], json!(true));
        assert_eq!(b3["reason"], "replayed_directive");
        let team = state.with_engine(&ws, |engine| {
            engine.store().load_team(&team_id).expect("load")
        });
        assert_eq!(
            team.members[0].id, "sa-1",
            "un replay no puede mover el SID vigente"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    // t24/B2+B3 — `GET /state` is pure (no metadata backfill) and archived detail stays on demand.
    #[tokio::test]
    async fn state_get_never_writes_archive_metadata_and_detail_is_on_demand() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;
        state.with_engine(&ws, |engine| {
            let input: CreateTeamInput = serde_json::from_value(json!({
                "name": "arch-a",
                "captainSessionId": "sess-a",
                "approval": "automatic",
                "members": [{ "name": "w1", "role": "engineer" }],
                "tasks": [{ "id": "t1", "subject": "uno", "assignee": "w1" }]
            }))
            .expect("parse create");
            let id = engine.create_team(input).expect("create").team.id;
            engine
                .delete_and_archive(&id, Some("t24"))
                .expect("archive");
        });

        let index = ws.join(".agent-teams").join("archive-index.json");
        let meta = ws
            .join(".agent-teams")
            .join("archive")
            .join("arch-a")
            .join("archive-meta.json");
        let _ = std::fs::remove_file(&index);
        let _ = std::fs::remove_file(&meta);

        let (s1, b1) = http_json(
            addr,
            "GET",
            "/api/v1/state?include_archived=1&session_id=sess-a",
            None,
        )
        .await;
        assert_eq!(s1, 200);
        assert!(!index.exists(), "el GET no puede crear el índice");
        assert!(!meta.exists(), "el GET no puede rellenar archive-meta");
        assert_eq!(b1["archivedCount"], 1);
        assert_eq!(
            b1["archived"][0]["tasks"].as_array().expect("tasks").len(),
            1,
            "sin índice el archivo legado conserva el detalle"
        );

        // Write path (startup recovery) rebuilds the index once.
        let rec = state.recover_workspaces_with(
            Some(&ws),
            &std::collections::HashSet::new(),
            None,
            None,
            crate::state::RecoveryInventory::Known,
        );
        assert_eq!(rec.unwrap(), 0);
        assert!(
            index.is_file(),
            "el índice se rellena en el camino de escritura"
        );
        assert!(
            meta.is_file(),
            "el meta legado se rellena en el camino de escritura"
        );

        // Lista ligera: stats completas, sin tareas.
        let (s2, b2) = http_json(
            addr,
            "GET",
            "/api/v1/state?include_archived=1&session_id=sess-a",
            None,
        )
        .await;
        assert_eq!(s2, 200);
        assert!(b2["archived"][0]["tasks"]
            .as_array()
            .expect("tasks")
            .is_empty());
        assert_eq!(b2["archived"][0]["stats"]["total"], 1);
        assert_eq!(b2["archivedCount"], 1);

        // Detalle bajo demanda intacto.
        let (s3, b3) = http_json(
            addr,
            "GET",
            &format!(
                "/api/v1/team/detail?team_id=arch-a&archived=1&workspace={}&session_id=sess-a",
                ws.to_string_lossy()
            ),
            None,
        )
        .await;
        assert_eq!(s3, 200);
        assert_eq!(
            b3["team"]["tasks"].as_array().expect("tasks").len(),
            1,
            "el detalle completo sigue disponible bajo demanda"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    // t24/B2 — startup recovery without a bridge inventory never reassigns a bound execution.
    #[tokio::test]
    async fn startup_recovery_without_inventory_never_reassigns_a_bound_child() {
        let ws = temp_workspace();
        let state = AppState::new(AuthMode::Legacy, ws.clone(), TeamsConfig::default());
        let team_id = state.with_engine(&ws, |engine| {
            let input: CreateTeamInput = serde_json::from_value(json!({
                "name": "startup-recovery",
                "captainSessionId": "sess-rec",
                "approval": "automatic",
                "members": [{ "name": "w1", "role": "engineer" }],
                "tasks": [{ "id": "t1", "subject": "uno", "assignee": "w1" }]
            }))
            .expect("parse create");
            engine.create_team(input).expect("create").team.id
        });
        let (run1, att1, dir1) = state.with_engine(&ws, |engine| {
            let team = engine.store().load_team(&team_id).expect("load");
            let t = team.find_task("t1").expect("t1");
            (
                t.run_id.clone().expect("run"),
                t.attempt_id.clone().expect("attempt"),
                team.bind_orders.keys().next().cloned().expect("order"),
            )
        });
        state.with_engine(&ws, |engine| {
            engine
                .bind_member_run_with_directive(
                    &team_id,
                    "w1",
                    "sa-live",
                    Some(&run1),
                    Some("sess-rec"),
                    Some("t1"),
                    Some(&att1),
                    Some(&dir1),
                    None,
                    None,
                )
                .expect("bind");
        });

        // Edad: la ventana de gracia de recuperación ya no protege la tarea.
        state.with_engine(&ws, |engine| {
            let mut tm = engine.store().load_team(&team_id).expect("load");
            for task in &mut tm.tasks {
                task.updated_at = 1;
                task.active_since = Some(1);
            }
            engine.store().save_team(&tm).expect("save");
        });

        let rec_unknown = state.recover_workspaces_with(
            Some(&ws),
            &std::collections::HashSet::new(),
            None,
            None,
            crate::state::RecoveryInventory::Unknown,
        );
        assert_eq!(
            rec_unknown.unwrap(),
            0,
            "sin inventario no se reasigna un hijo con SID"
        );
        let team = state.with_engine(&ws, |engine| {
            engine.store().load_team(&team_id).expect("load")
        });
        assert_eq!(
            team.find_task("t1").expect("t1").attempt_id.as_deref(),
            Some(att1.as_str())
        );
        assert_eq!(team.members[0].id, "sa-live");

        let rec_known = state.recover_workspaces_with(
            Some(&ws),
            &std::collections::HashSet::new(),
            None,
            None,
            crate::state::RecoveryInventory::Known,
        );
        assert_eq!(
            rec_known.unwrap(),
            1,
            "con inventario real la recuperación es autoritativa"
        );
        let team = state.with_engine(&ws, |engine| {
            engine.store().load_team(&team_id).expect("load")
        });
        // t48/RECOVER-FALSE-SUCCESS: una ejecución que *sí* llegó a bindear y murió se
        // relanza como intento nuevo (el anterior vivió); solo la ventana sin bind reintenta
        // la misma identidad y no fabrica una generación por pasada.
        assert_ne!(
            team.find_task("t1").expect("t1").attempt_id.as_deref(),
            Some(att1.as_str()),
            "la ejecución huérfana ligada recibe un intento nuevo"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    // t28/B1 + B3 — a rotation without an issued order/CAS never mutates; detail is fenced
    // by session and workspace exactly like `/state`.
    #[tokio::test]
    async fn bind_rotation_requires_order_and_detail_is_session_fenced() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;
        let team_id = state.with_engine(&ws, |engine| {
            let input: CreateTeamInput = serde_json::from_value(json!({
                "name": "bind-t28",
                "captainSessionId": "sess-a",
                "approval": "automatic",
                "members": [{ "name": "w1", "role": "engineer" }],
                "tasks": [{ "id": "t1", "subject": "uno", "assignee": "w1" }]
            }))
            .expect("parse create");
            engine.create_team(input).expect("create").team.id
        });
        let (run1, att1, dir1) = state.with_engine(&ws, |engine| {
            let team = engine.store().load_team(&team_id).expect("load");
            let t = team.find_task("t1").expect("t1");
            (
                t.run_id.clone().expect("run"),
                t.attempt_id.clone().expect("attempt"),
                team.bind_orders.keys().next().cloned().expect("order"),
            )
        });
        let bind_body = |sid: &str, dir: Option<&str>, prev: Option<&str>| {
            let mut body = json!({
                "workspace": ws.to_string_lossy(),
                "teamId": team_id,
                "captainSessionId": "sess-a",
                "memberName": "w1",
                "subagentId": sid,
                "taskId": "t1",
                "attemptId": att1,
                "runId": run1,
            });
            if let Some(dir) = dir {
                body["directiveId"] = json!(dir);
            }
            if let Some(prev) = prev {
                body["previousSubagentId"] = json!(prev);
            }
            body
        };
        let (s1, b1) = http_json(
            addr,
            "POST",
            "/api/v1/members/bind",
            Some(bind_body("sa-1", Some(&dir1), None)),
        )
        .await;
        assert_eq!(s1, 200);
        assert_ne!(b1["ignored"], json!(true), "{b1}");

        // Rotation without any order: rejected, live SID untouched.
        let (s2, b2) = http_json(
            addr,
            "POST",
            "/api/v1/members/bind",
            Some(bind_body("sa-2", None, Some("sa-1"))),
        )
        .await;
        assert_eq!(s2, 200);
        assert_eq!(b2["ignored"], json!(true));
        assert_eq!(b2["reason"], "incomplete_tuple", "{b2}");
        let sid = state.with_engine(&ws, |engine| {
            engine.store().load_team(&team_id).expect("load").members[0]
                .id
                .clone()
        });
        assert_eq!(sid, "sa-1", "un callback sin orden emitida no rota el SID");

        // Detail: session/workspace are mandatory, and the session must own the team.
        let (s3, _) = http_json(
            addr,
            "GET",
            &format!("/api/v1/team/detail?team_id={team_id}&archived=0"),
            None,
        )
        .await;
        assert_eq!(s3, 400, "sin sessionId el detalle no se sirve");
        let (s4, _) = http_json(
            addr,
            "GET",
            &format!(
                "/api/v1/team/detail?team_id={team_id}&archived=0&workspace={}&session_id=sess-b",
                ws.to_string_lossy()
            ),
            None,
        )
        .await;
        assert_eq!(s4, 403, "otra sesión no puede leer el detalle");
        let (s5, b5) = http_json(
            addr,
            "GET",
            &format!(
                "/api/v1/team/detail?team_id={team_id}&archived=0&workspace={}&session_id=sess-a",
                ws.to_string_lossy()
            ),
            None,
        )
        .await;
        assert_eq!(s5, 200);
        assert_eq!(b5["team"]["tasks"].as_array().expect("tasks").len(), 1);

        let _ = std::fs::remove_dir_all(&ws);
    }

    // t43/HANDOFF-ORDER-RACE — a handoff may not overtake an order for the same task that is
    // still queued and live: the bridge could replay that retained turn for the old owner after
    // B starts. The refusal mutates nothing; once the order is consumed the handoff proceeds.
    #[tokio::test]
    async fn t43_handoff_waits_for_the_queued_order() {
        let ws = temp_workspace();
        let (state, addr) = spawn_test_server(ws.clone()).await;
        // Created through the tool route so the daemon enqueues the spawn order exactly as in
        // production (the engine call alone never touches the queue).
        let (code, created) = http_json(
            addr,
            "POST",
            "/api/v1/tools/agent_teams_create",
            Some(json!({
                "workspace": ws,
                "args": {
                    "name": "order-race",
                    "captainSessionId": "s",
                    "approval": "automatic",
                    "members": [{"name": "a"}, {"name": "b"}],
                    "tasks": [{"id": "t1", "subject": "work", "assignee": "a"}]
                }
            })),
        )
        .await;
        assert_eq!(code, 200, "{created}");
        let id = created["team"]["id"]
            .as_str()
            .or_else(|| created["teamId"].as_str())
            .expect("team id")
            .to_string();
        let poll = || http_json(addr, "GET", "/api/v1/directives/poll", None);
        let first = |body: &Value, kind: &str| {
            body["directives"]
                .as_array()
                .expect("directives")
                .iter()
                .find(|it| it["directive"]["team_id"] == id && it["directive"]["kind"] == kind)
                .cloned()
        };
        let (code, polled) = poll().await;
        assert_eq!(code, 200);
        let spawn = first(&polled, "spawn_member").expect("spawn order queued");
        let dir = spawn["directive"].clone();
        let (code, bound) = http_json(
            addr,
            "POST",
            "/api/v1/members/bind",
            Some(json!({
                "workspace": ws,
                "teamId": id,
                "captainSessionId": "s",
                "memberName": "a",
                "subagentId": "sa-a",
                "taskId": dir["task_id"],
                "attemptId": dir["attempt_id"],
                "runId": dir["run_id"],
                "directiveId": dir["directive_id"]
            })),
        )
        .await;
        assert_eq!(code, 200, "{bound}");
        // The scheduler's retained assign turn for the same attempt: queued and still live
        // (no bind proof for its own directive id), exactly the window this gate covers.
        let assign_dir = hermes_teams_core::EngineDirective::WakeMember {
            directive_id: "dir-t43-assign".into(),
            team_id: id.clone(),
            captain_session_id: "s".into(),
            member_name: "a".into(),
            role: "engineer".into(),
            provider: None,
            model: None,
            reasoning_effort: None,
            execution_prompt: None,
            role_template_id: None,
                    skills: Vec::new(),
                    route_explicit: None,
                                tool_filter: None,
            subagent_id: "sa-a".into(),
            task_id: Some("t1".into()),
            attempt_id: dir["attempt_id"].as_str().map(str::to_string),
            run_id: dir["run_id"].as_str().map(str::to_string),
            delivery: hermes_teams_core::types::Delivery::Assign,
            message: "go".into(),
        };
        state
            .enqueue_directives(&ws, vec![assign_dir.clone()])
            .expect("enqueue assign");
        state
            .with_write_engine(&ws, |engine| {
                let mut team = engine.store().load_team(&id).unwrap();
                team.note_bind_orders(std::slice::from_ref(&assign_dir));
                engine.store().save_team(&team)
            })
            .expect("record order");
        let (_, polled) = poll().await;
        let assign = first(&polled, "wake_member").expect("assign order queued");

        let before = state.with_engine(&ws, |e| e.store().load_team(&id).unwrap());
        let (code, out) = http_json(
            addr,
            "POST",
            "/api/v1/tools/agent_teams_reassign_task",
            Some(json!({
                "workspace": ws,
                "args": {"teamId": id, "taskId": "t1", "assignee": "b"}
            })),
        )
        .await;
        assert_eq!(code, 400, "{out}");
        assert!(
            out["error"]
                .as_str()
                .unwrap_or_default()
                .contains("queued and not acknowledged"),
            "{out}"
        );
        let after = state.with_engine(&ws, |e| e.store().load_team(&id).unwrap());
        assert_eq!(after, before, "a refused handoff must not mutate the team");

        assert_eq!(
            state
                .ack_directives(&[assign["id"].as_u64().expect("queue id")])
                .expect("ack"),
            1
        );
        let (code, out) = http_json(
            addr,
            "POST",
            "/api/v1/tools/agent_teams_reassign_task",
            Some(json!({
                "workspace": ws,
                "args": {"teamId": id, "taskId": "t1", "assignee": "b"}
            })),
        )
        .await;
        assert_eq!(code, 200, "{out}");
        let pending = state.with_engine(&ws, |e| e.store().load_team(&id).unwrap());
        assert_eq!(
            pending.pending_handoffs.get("t1").map(String::as_str),
            Some("b")
        );
        let _ = std::fs::remove_dir_all(&ws);
    }
}
