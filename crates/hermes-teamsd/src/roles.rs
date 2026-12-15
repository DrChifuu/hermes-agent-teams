//! Role templates store and CRUD API (PLAN.md r2 §3).
//!
//! The daemon owns `~/.hermes/agent-teams/roles.json` (or
//! `~/.hermes/profiles/<profile>/agent-teams/roles.json` when a profile is named).
//! Writes are atomic and `0600`; validation is fail-closed and never substitutes a
//! model, skill or policy.

use crate::auth::verify_request_auth;
use crate::state::AppState;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_ROLES: usize = 256;
const MAX_SKILLS: usize = 32;
const MAX_EXECUTION_PROMPT_CHARS: usize = 8_000;
const DEFAULT_STORE_VERSION: u32 = 1;

fn default_store_version() -> u32 {
    DEFAULT_STORE_VERSION
}

fn default_enabled() -> bool {
    true
}

fn default_base_role() -> String {
    "teammate".to_string()
}

/// One persistent role template (`RoleTemplate` in PLAN.md §3.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleTemplate {
    pub id: String,
    pub name: String,
    #[serde(default = "default_base_role")]
    pub base_role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_prompt: Option<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    pub tool_policy: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RolesDocument {
    #[serde(default = "default_store_version")]
    version: u32,
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    roles: Vec<RoleTemplate>,
}

impl Default for RolesDocument {
    fn default() -> Self {
        Self {
            version: DEFAULT_STORE_VERSION,
            revision: 0,
            roles: Vec::new(),
        }
    }
}

/// Structured API error envelope: `{ok:false,error:{code,message,details?}}`.
#[derive(Debug)]
pub struct RoleApiError {
    status: StatusCode,
    code: String,
    message: String,
    details: Option<Value>,
}

impl RoleApiError {
    fn new(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_string(),
            message: message.into(),
            details: None,
        }
    }

    fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    fn bad_request(code: &str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    fn unreadable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "roles_store_unreadable", message)
    }
}

impl IntoResponse for RoleApiError {
    fn into_response(self) -> Response {
        let mut err = serde_json::Map::new();
        err.insert("code".to_string(), json!(self.code));
        err.insert("message".to_string(), json!(self.message));
        if let Some(details) = self.details {
            err.insert("details".to_string(), details);
        }
        (
            self.status,
            Json(json!({ "ok": false, "error": Value::Object(err) })),
        )
            .into_response()
    }
}

impl From<StatusCode> for RoleApiError {
    fn from(status: StatusCode) -> Self {
        match status {
            StatusCode::UNAUTHORIZED => {
                Self::new(status, "unauthorized", "missing or invalid sidecar token")
            }
            StatusCode::SERVICE_UNAVAILABLE => Self::new(
                status,
                "auth_unavailable",
                "sidecar token file missing or unreadable",
            ),
            _ => Self::new(status, "request_failed", "request failed"),
        }
    }
}

pub fn role_router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/roles", get(list_roles_handler))
        .route("/api/v1/roles/validate", post(validate_role_handler))
        .route(
            "/api/v1/roles/{id}",
            put(put_role_handler).delete(delete_role_handler),
        )
        .route("/api/v1/team-templates", get(list_team_templates_handler))
        .route(
            "/api/v1/team-templates/validate",
            post(validate_team_template_handler),
        )
        .route(
            "/api/v1/team-templates/{id}",
            put(put_team_template_handler).delete(delete_team_template_handler),
        )
}

#[derive(Debug, Deserialize)]
struct ProfileQuery {
    #[serde(default)]
    profile: Option<String>,
}

fn roles_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Resolve `(profile_home, profile_label)` without ever silently falling back to another profile.
fn resolve_profile_home(
    state: &AppState,
    profile: Option<&str>,
) -> Result<(PathBuf, String), RoleApiError> {
    let Some(raw) = profile.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((state.hermes_home().to_path_buf(), "default".to_string()));
    };
    if raw == "default" {
        return Ok((state.hermes_home().to_path_buf(), "default".to_string()));
    }
    if !valid_profile_id(raw) {
        return Err(RoleApiError::bad_request(
            "invalid_profile",
            format!("invalid profile id '{raw}'"),
        ));
    }
    let home = state.hermes_home().join("profiles").join(raw);
    if !home.is_dir() {
        return Err(RoleApiError::new(
            StatusCode::NOT_FOUND,
            "profile_not_found",
            format!("profile '{raw}' does not exist under {}", state.hermes_home().display()),
        ));
    }
    Ok((home, raw.to_string()))
}

fn roles_file(home: &FsPath) -> PathBuf {
    home.join("agent-teams").join("roles.json")
}

fn load_document(path: &FsPath) -> Result<RolesDocument, RoleApiError> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RolesDocument::default())
        }
        Err(err) => {
            return Err(RoleApiError::unreadable(format!(
                "cannot read roles store {}: {err}",
                path.display()
            )))
        }
    };
    let doc: RolesDocument = serde_json::from_slice(&raw).map_err(|err| {
        RoleApiError::unreadable(format!(
            "roles store {} is not valid JSON: {err}",
            path.display()
        ))
    })?;
    let mut seen = BTreeSet::new();
    for role in &doc.roles {
        if !valid_role_id(&role.id) {
            return Err(RoleApiError::unreadable(format!(
                "roles store {} contains invalid role id '{}'",
                path.display(),
                role.id
            )));
        }
        if !seen.insert(role.id.clone()) {
            return Err(RoleApiError::unreadable(format!(
                "roles store {} has duplicate role id '{}'",
                path.display(),
                role.id
            )));
        }
        if role.name.trim().is_empty() || role.tool_policy.trim().is_empty() {
            return Err(RoleApiError::unreadable(format!(
                "roles store {} contains an incomplete template '{}'",
                path.display(),
                role.id
            )));
        }
    }
    Ok(doc)
}

fn save_document(path: &FsPath, doc: &RolesDocument) -> Result<(), RoleApiError> {
    let Some(dir) = path.parent() else {
        return Err(RoleApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "roles_store_write_failed",
            "roles store has no parent directory",
        ));
    };
    std::fs::create_dir_all(dir).map_err(|err| {
        RoleApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "roles_store_write_failed",
            format!("cannot create {}: {err}", dir.display()),
        )
    })?;
    let body = serde_json::to_vec_pretty(doc).map_err(|err| {
        RoleApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "roles_store_write_failed",
            format!("cannot serialize roles store: {err}"),
        )
    })?;
    let tmp = path.with_extension("json.tmp");
    let write_result = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&tmp)?;
        file.write_all(&body)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&tmp, path)?;
        let handle = std::fs::File::open(dir)?;
        handle.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(RoleApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "roles_store_write_failed",
            format!("cannot persist roles store {}: {err}", path.display()),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------- validation

#[derive(Debug, Clone, Serialize)]
pub struct ValidationIssue {
    pub field: String,
    pub code: String,
    pub message: String,
}

fn issue(field: &str, code: &str, message: impl Into<String>) -> ValidationIssue {
    ValidationIssue {
        field: field.to_string(),
        code: code.to_string(),
        message: message.into(),
    }
}

fn valid_role_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if !(2..=64).contains(&bytes.len()) {
        return false;
    }
    let first = bytes[0];
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_profile_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if !(1..=64).contains(&bytes.len()) {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_token(value: &str, max: usize) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > max {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
}

fn valid_effort(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 24 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

pub fn is_readonly_base_role(role: Option<&str>) -> bool {
    let Some(raw) = role else {
        return false;
    };
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "reviewer"
            | "revisor"
            | "architect"
            | "arquitecto"
            | "arquitecto-revisor"
            | "auditor"
            | "explorer"
            | "inspector"
    )
}

fn contains_secret(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if lower.contains("-----begin") && lower.contains("private key") {
        return true;
    }
    if lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("bearer ")
        || lower.contains("password=")
        || lower.contains("password:")
        || lower.contains("token=")
        || lower.contains("authorization:")
    {
        return true;
    }
    // Common provider key formats: sk-..., ghp_..., xoxb-...
    if lower.contains("sk-") {
        if let Some(idx) = lower.find("sk-") {
            let boundary = idx == 0
                || !lower.as_bytes()[idx - 1].is_ascii_alphanumeric();
            let tail = &lower[idx + 3..];
            if boundary
                && tail.len() >= 12
                && tail.chars().take(12).all(|c| c.is_ascii_alphanumeric())
            {
                return true;
            }
        }
    }
    for prefix in ["ghp_", "xoxb-", "xoxp-"] {
        if lower.contains(prefix) {
            return true;
        }
    }
    looks_like_email(value)
}

fn looks_like_email(value: &str) -> bool {
    for token in value.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| "()[]{}<>,;:\"'".contains(c));
        let Some((local, domain)) = cleaned.split_once('@') else {
            continue;
        };
        if local.is_empty() || !domain.contains('.') || domain.starts_with('.') || domain.ends_with('.') {
            continue;
        }
        if !local.chars().all(|c| c.is_ascii_alphanumeric() || "._%+-".contains(c)) {
            continue;
        }
        if domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
        {
            return true;
        }
    }
    false
}

fn as_optional_string(
    obj: &serde_json::Map<String, Value>,
    field: &str,
    errors: &mut Vec<ValidationIssue>,
) -> Option<String> {
    match obj.get(field) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(_) => {
            errors.push(issue(field, "invalid_type", format!("'{field}' must be a string")));
            None
        }
    }
}

/// Validate and normalize a candidate template. Pure with respect to disk.
fn validate_candidate(
    state: &AppState,
    raw: &Value,
    forced_id: Option<&str>,
) -> Result<RoleTemplate, Vec<ValidationIssue>> {
    let mut errors: Vec<ValidationIssue> = Vec::new();
    let Some(obj) = raw.as_object() else {
        errors.push(issue("", "invalid_body", "role template must be a JSON object"));
        return Err(errors);
    };

    // Reject sensitive keys outright.
    for key in obj.keys() {
        let lower = key.to_ascii_lowercase();
        if ["secret", "token", "password", "apikey", "api_key", "authorization", "cookie", "email"]
            .iter()
            .any(|bad| lower.contains(bad))
        {
            errors.push(issue(
                key,
                "secret_not_allowed",
                format!("field '{key}' is not allowed in a role template"),
            ));
        }
    }

    let id = match forced_id {
        Some(id) => {
            if let Some(Value::String(body_id)) = obj.get("id") {
                if !body_id.trim().is_empty() && body_id.trim() != id {
                    errors.push(issue(
                        "id",
                        "id_mismatch",
                        format!("body id '{}' does not match path id '{id}'", body_id.trim()),
                    ));
                }
            }
            id.to_string()
        }
        None => as_optional_string(obj, "id", &mut errors).unwrap_or_default(),
    };
    if id.is_empty() {
        errors.push(issue("id", "required", "id is required"));
    } else if !valid_role_id(&id) {
        errors.push(issue(
            "id",
            "invalid_id",
            "id must match [a-z0-9][a-z0-9._-]{1,63}",
        ));
    }
    if contains_secret(&id) {
        errors.push(issue("id", "secret_not_allowed", "id looks like a secret"));
    }

    let name = as_optional_string(obj, "name", &mut errors).unwrap_or_default();
    if name.is_empty() {
        errors.push(issue("name", "required", "name is required"));
    } else if name.chars().count() > 120 {
        errors.push(issue("name", "too_long", "name exceeds 120 characters"));
    }
    if contains_secret(&name) {
        errors.push(issue("name", "secret_not_allowed", "name looks like a secret or email"));
    }

    let base_role = as_optional_string(obj, "baseRole", &mut errors)
        .unwrap_or_else(|| default_base_role());
    if base_role.chars().count() > 64 {
        errors.push(issue("baseRole", "too_long", "baseRole exceeds 64 characters"));
    }
    if contains_secret(&base_role) {
        errors.push(issue("baseRole", "secret_not_allowed", "baseRole looks like a secret"));
    }

    let mut provider = as_optional_string(obj, "provider", &mut errors);
    let mut model = as_optional_string(obj, "model", &mut errors);
    if let Some(mod_id) = model.clone() {
        if mod_id.starts_with('@') && mod_id.contains(':') {
            if let Some((prefix, bare)) = mod_id[1..].rsplit_once(':') {
                let bare = bare.trim();
                if !bare.is_empty() {
                    if provider.is_none() && !prefix.trim().is_empty() {
                        provider = Some(prefix.trim().to_string());
                    }
                    model = Some(bare.to_string());
                }
            }
        }
    }
    match (&provider, &model) {
        (Some(prov), Some(mod_id)) => {
            if !valid_token(prov, 100) {
                errors.push(issue("provider", "invalid_token", "provider has invalid characters"));
            }
            if !valid_token(mod_id, 200) || mod_id.starts_with('@') {
                errors.push(issue("model", "invalid_token", "model has invalid characters"));
            }
            if contains_secret(prov) {
                errors.push(issue("provider", "secret_not_allowed", "provider looks like a secret"));
            }
            if contains_secret(mod_id) {
                errors.push(issue("model", "secret_not_allowed", "model looks like a secret"));
            }
        }
        (None, None) => {}
        _ => errors.push(issue(
            if provider.is_none() { "provider" } else { "model" },
            "route_incomplete",
            "provider and model must be set together (or both empty to inherit)",
        )),
    }

    let reasoning_effort = as_optional_string(obj, "reasoningEffort", &mut errors);
    if let Some(effort) = &reasoning_effort {
        if !valid_effort(effort) {
            errors.push(issue(
                "reasoningEffort",
                "invalid_reasoning_effort",
                "reasoningEffort must be empty or match [a-z][a-z0-9_-]{0,23}",
            ));
        }
        if contains_secret(effort) {
            errors.push(issue("reasoningEffort", "secret_not_allowed", "reasoningEffort looks invalid"));
        }
    }

    let execution_prompt = match obj.get("executionPrompt") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.chars().count() > MAX_EXECUTION_PROMPT_CHARS {
                errors.push(issue(
                    "executionPrompt",
                    "prompt_too_long",
                    format!("executionPrompt exceeds {MAX_EXECUTION_PROMPT_CHARS} characters"),
                ));
                None
            } else {
                if contains_secret(trimmed) {
                    errors.push(issue(
                        "executionPrompt",
                        "secret_not_allowed",
                        "executionPrompt looks like it contains a secret or email",
                    ));
                }
                Some(trimmed.to_string())
            }
        }
        Some(_) => {
            errors.push(issue("executionPrompt", "invalid_type", "executionPrompt must be a string"));
            None
        }
    };

    let mut skills: Vec<String> = Vec::new();
    match obj.get("skills") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for (idx, item) in items.iter().enumerate() {
                match item {
                    Value::String(raw_skill) => {
                        let skill = raw_skill.trim();
                        if skill.is_empty() {
                            errors.push(issue(
                                &format!("skills[{idx}]"),
                                "invalid_skill",
                                "skill name must be non-empty",
                            ));
                            continue;
                        }
                        if !valid_token(skill, 96) {
                            errors.push(issue(
                                &format!("skills[{idx}]"),
                                "invalid_skill",
                                format!("invalid skill name '{skill}'"),
                            ));
                            continue;
                        }
                        if contains_secret(skill) {
                            errors.push(issue(
                                &format!("skills[{idx}]"),
                                "secret_not_allowed",
                                "skill name looks like a secret",
                            ));
                            continue;
                        }
                        if !skills.iter().any(|s| s == skill) {
                            skills.push(skill.to_string());
                        }
                    }
                    _ => errors.push(issue(
                        &format!("skills[{idx}]"),
                        "invalid_type",
                        "skill names must be strings",
                    )),
                }
            }
            if skills.len() > MAX_SKILLS {
                errors.push(issue(
                    "skills",
                    "too_many_skills",
                    format!("at most {MAX_SKILLS} skills are allowed"),
                ));
                skills.truncate(MAX_SKILLS);
            }
        }
        Some(_) => errors.push(issue("skills", "invalid_type", "skills must be an array of strings")),
    }

    let raw_policy = as_optional_string(obj, "toolPolicy", &mut errors);
    let tool_policy = match raw_policy {
        Some(pid) => pid,
        None => {
            if is_readonly_base_role(Some(&base_role)) {
                if state.resolve_policy_id("strict-readonly").is_ok() {
                    "strict-readonly".to_string()
                } else if state.resolve_policy_id("readonly").is_ok() {
                    "readonly".to_string()
                } else {
                    errors.push(issue(
                        "toolPolicy",
                        "tool_policy_not_allowed",
                        "no readonly policy available for a readonly baseRole",
                    ));
                    String::new()
                }
            } else if state.resolve_policy_id("coding").is_ok() {
                "coding".to_string()
            } else {
                errors.push(issue(
                    "toolPolicy",
                    "tool_policy_not_allowed",
                    "no default coding policy available",
                ));
                String::new()
            }
        }
    };
    if !tool_policy.is_empty() && state.resolve_policy_id(&tool_policy).is_err() {
        let available = state.available_policy_ids().join(", ");
        errors.push(issue(
            "toolPolicy",
            "tool_policy_not_allowed",
            format!("unknown tool policy '{tool_policy}' (available: {available})"),
        ));
    }

    let enabled = match obj.get("enabled") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            errors.push(issue("enabled", "invalid_type", "enabled must be a boolean"));
            true
        }
    };

    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(RoleTemplate {
        id,
        name,
        base_role,
        provider,
        model,
        reasoning_effort,
        execution_prompt,
        skills,
        tool_policy,
        enabled,
        revision: 0,
        updated_at: String::new(),
    })
}

fn error_is_forbidden(issues: &[ValidationIssue]) -> bool {
    issues.iter().any(|i| i.code == "tool_policy_not_allowed")
}

// ---------------------------------------------------------------- handlers

async fn list_roles_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ProfileQuery>,
) -> Result<Json<Value>, RoleApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let (home, label) = resolve_profile_home(&state, q.profile.as_deref())?;
    let _guard = roles_lock().lock().map_err(|_| {
        RoleApiError::unreadable("roles store lock poisoned")
    })?;
    let doc = load_document(&roles_file(&home))?;
    Ok(Json(json!({
        "ok": true,
        "revision": doc.revision,
        "profile": label,
        "roles": doc.roles,
    })))
}

async fn put_role_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProfileQuery>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, RoleApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    if !valid_role_id(&id) {
        return Err(RoleApiError::bad_request(
            "invalid_id",
            format!("role id '{id}' must match [a-z0-9][a-z0-9._-]{{1,63}}"),
        ));
    }
    let expected = expected_revision(&headers, &body)?;
    let (home, label) = resolve_profile_home(&state, q.profile.as_deref())?;
    let _guard = roles_lock().lock().map_err(|_| {
        RoleApiError::unreadable("roles store lock poisoned")
    })?;
    let path = roles_file(&home);
    let mut doc = load_document(&path)?;
    let existing_idx = doc.roles.iter().position(|r| r.id == id);
    let current_revision = existing_idx.map_or(0, |idx| doc.roles[idx].revision);
    if let Some(expected) = expected {
        if expected != current_revision {
            return Err(RoleApiError::new(
                StatusCode::CONFLICT,
                "revision_conflict",
                format!(
                    "role '{id}' is at revision {current_revision}, expected {expected}"
                ),
            )
            .with_details(json!({ "currentRevision": current_revision, "expectedRevision": expected })));
        }
    }
    let mut normalized = validate_candidate(&state, &body, Some(&id)).map_err(|issues| {
        let status = if error_is_forbidden(&issues) {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::BAD_REQUEST
        };
        let code = issues
            .first()
            .map_or("validation_failed", |i| i.code.as_str());
        let message = issues
            .iter()
            .map(|i| format!("{}: {}", i.field, i.message))
            .collect::<Vec<_>>()
            .join("; ");
        RoleApiError::new(status, code, message)
            .with_details(json!({ "errors": issues, "profile": label }))
    })?;
    let new_revision = current_revision.saturating_add(1);
    normalized.revision = new_revision;
    normalized.updated_at = now_iso8601();
    if let Some(idx) = existing_idx {
        doc.roles[idx] = normalized.clone();
    } else {
        if doc.roles.len() >= MAX_ROLES {
            return Err(RoleApiError::bad_request(
                "too_many_roles",
                format!("at most {MAX_ROLES} role templates are allowed"),
            ));
        }
        doc.roles.push(normalized.clone());
    }
    doc.roles.sort_by(|a, b| a.id.cmp(&b.id));
    doc.version = DEFAULT_STORE_VERSION;
    doc.revision = doc.revision.saturating_add(1);
    save_document(&path, &doc)?;
    Ok(Json(json!({
        "ok": true,
        "revision": normalized.revision,
        "storeRevision": doc.revision,
        "profile": label,
        "role": normalized,
    })))
}

async fn delete_role_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProfileQuery>,
) -> Result<Json<Value>, RoleApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    if !valid_role_id(&id) {
        return Err(RoleApiError::bad_request(
            "invalid_id",
            format!("role id '{id}' must match [a-z0-9][a-z0-9._-]{{1,63}}"),
        ));
    }
    let (home, _label) = resolve_profile_home(&state, q.profile.as_deref())?;
    let _guard = roles_lock().lock().map_err(|_| {
        RoleApiError::unreadable("roles store lock poisoned")
    })?;
    let path = roles_file(&home);
    let mut doc = load_document(&path)?;
    let Some(idx) = doc.roles.iter().position(|r| r.id == id) else {
        return Err(RoleApiError::new(
            StatusCode::NOT_FOUND,
            "role_not_found",
            format!("role '{id}' not found"),
        ));
    };
    doc.roles.remove(idx);
    doc.revision = doc.revision.saturating_add(1);
    save_document(&path, &doc)?;
    Ok(Json(json!({ "ok": true })))
}

async fn validate_role_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ProfileQuery>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, RoleApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let (_home, label) = resolve_profile_home(&state, q.profile.as_deref())?;
    match validate_candidate(&state, &body, None) {
        Ok(role) => Ok(Json(json!({ "ok": true, "profile": label, "role": role }))),
        Err(errors) => Ok(Json(json!({ "ok": false, "profile": label, "errors": errors }))),
    }
}

fn expected_revision(headers: &HeaderMap, body: &Value) -> Result<Option<u64>, RoleApiError> {
    if let Some(value) = body.get("revision").or_else(|| body.get("expectedRevision")) {
        if !value.is_null() {
            let parsed = value.as_u64().ok_or_else(|| {
                RoleApiError::bad_request("invalid_revision", "revision must be a non-negative integer")
            })?;
            return Ok(Some(parsed));
        }
    }
    if let Some(value) = headers
        .get(axum::http::header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed == "*" {
            return Ok(None);
        }
        let cleaned = trimmed.trim_start_matches("W/").trim_matches('"');
        if let Ok(parsed) = cleaned.parse::<u64>() {
            return Ok(Some(parsed));
        }
        return Err(RoleApiError::bad_request(
            "invalid_revision",
            "If-Match must carry a numeric revision",
        ));
    }
    Ok(None)
}

// ---------------------------------------------------------------- clock

fn now_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}


const MAX_TEAM_TEMPLATES: usize = 64;
const MAX_TEAM_TEMPLATE_ROLES: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TeamTemplate {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub role_template_ids: Vec<String>,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TeamTemplatesDocument {
    #[serde(default = "default_store_version")]
    version: u32,
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    team_templates: Vec<TeamTemplate>,
}

impl Default for TeamTemplatesDocument {
    fn default() -> Self {
        Self {
            version: DEFAULT_STORE_VERSION,
            revision: 0,
            team_templates: Vec::new(),
        }
    }
}

fn team_templates_file(home: &FsPath) -> PathBuf {
    home.join("agent-teams").join("team-templates.json")
}

fn load_team_templates_document(path: &FsPath) -> Result<TeamTemplatesDocument, RoleApiError> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TeamTemplatesDocument::default())
        }
        Err(err) => {
            return Err(RoleApiError::unreadable(format!(
                "cannot read {}: {err}",
                path.display()
            )))
        }
    };
    serde_json::from_slice(&raw).map_err(|err| {
        RoleApiError::unreadable(format!(
            "corrupt team-templates store {}: {err}",
            path.display()
        ))
    })
}

fn save_team_templates_document(
    path: &FsPath,
    doc: &TeamTemplatesDocument,
) -> Result<(), RoleApiError> {
    let parent = path
        .parent()
        .ok_or_else(|| RoleApiError::unreadable("team-templates path has no parent directory"))?;
    std::fs::create_dir_all(parent).map_err(|err| {
        RoleApiError::unreadable(format!("cannot create {}: {err}", parent.display()))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let data = serde_json::to_vec_pretty(doc)
        .map_err(|err| RoleApiError::unreadable(format!("serialize team-templates: {err}")))?;
    let tmp = parent.join(format!(
        ".team-templates.json.tmp.{}.{}",
        std::process::id(),
        doc.revision
    ));
    std::fs::write(&tmp, &data)
        .map_err(|err| RoleApiError::unreadable(format!("write {}: {err}", tmp.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(|err| {
            let _ = std::fs::remove_file(&tmp);
            RoleApiError::unreadable(format!("chmod {}: {err}", tmp.display()))
        })?;
    }
    std::fs::rename(&tmp, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        RoleApiError::unreadable(format!(
            "rename {} -> {}: {err}",
            tmp.display(),
            path.display()
        ))
    })?;
    Ok(())
}

fn validate_team_template_candidate(
    roles_doc: &RolesDocument,
    body: &Value,
    path_id: Option<&str>,
) -> Result<TeamTemplate, (Vec<ValidationIssue>, Vec<String>)> {
    let mut issues = Vec::new();
    let mut missing_ids = Vec::new();
    let Some(obj) = body.as_object() else {
        issues.push(issue("body", "invalid_body", "request body must be a JSON object"));
        return Err((issues, missing_ids));
    };

    let body_id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let id = match path_id {
        Some(pid) => {
            if !body_id.is_empty() && body_id != pid {
                issues.push(issue(
                    "id",
                    "id_mismatch",
                    format!("body id {body_id} does not match path id {pid}"),
                ));
            }
            pid.to_string()
        }
        None => body_id.to_string(),
    };
    if !valid_role_id(&id) {
        issues.push(issue(
            "id",
            "invalid_id",
            format!("team template id {id} must match [a-z0-9][a-z0-9._-]{{1,63}}"),
        ));
    }

    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if name.is_empty() || name.chars().count() > 80 {
        issues.push(issue(
            "name",
            "invalid_name",
            "name must be 1..=80 characters",
        ));
    } else if contains_secret(&name) {
        issues.push(issue(
            "name",
            "secret_not_allowed",
            "name must not contain secrets or credentials",
        ));
    }

    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if description.chars().count() > 400 {
        issues.push(issue(
            "description",
            "invalid_description",
            "description must be at most 400 characters",
        ));
    } else if !description.is_empty() && contains_secret(&description) {
        issues.push(issue(
            "description",
            "secret_not_allowed",
            "description must not contain secrets or credentials",
        ));
    }

    let mut role_template_ids = Vec::new();
    match obj.get("roleTemplateIds").and_then(Value::as_array) {
        None => {
            issues.push(issue(
                "roleTemplateIds",
                "invalid_role_template_ids",
                "roleTemplateIds must be a non-empty array of role template IDs",
            ));
        }
        Some(arr) => {
            if arr.is_empty() || arr.len() > MAX_TEAM_TEMPLATE_ROLES {
                issues.push(issue(
                    "roleTemplateIds",
                    "invalid_role_template_ids",
                    format!("roleTemplateIds must contain 1..={MAX_TEAM_TEMPLATE_ROLES} entries"),
                ));
            }
            let mut seen = std::collections::BTreeSet::new();
            let enabled_roles: std::collections::BTreeSet<&str> = roles_doc
                .roles
                .iter()
                .filter(|r| r.enabled)
                .map(|r| r.id.as_str())
                .collect();
            for item in arr {
                let Some(raw_rid) = item.as_str() else {
                    issues.push(issue(
                        "roleTemplateIds",
                        "invalid_role_template_ids",
                        "each roleTemplateId must be a string",
                    ));
                    continue;
                };
                let rid = raw_rid.trim();
                if !valid_role_id(rid) {
                    issues.push(issue(
                        "roleTemplateIds",
                        "invalid_role_id",
                        format!("invalid roleTemplateId {rid}"),
                    ));
                    continue;
                }
                if !seen.insert(rid.to_string()) {
                    issues.push(issue(
                        "roleTemplateIds",
                        "duplicate_role_template_id",
                        format!("duplicate roleTemplateId {rid}"),
                    ));
                    continue;
                }
                if !enabled_roles.contains(rid) {
                    missing_ids.push(rid.to_string());
                    issues.push(issue(
                        "roleTemplateIds",
                        "role_template_not_found",
                        format!("role template {rid} does not exist or is disabled in roles.json"),
                    ));
                    continue;
                }
                role_template_ids.push(rid.to_string());
            }
        }
    }

    if !issues.is_empty() {
        return Err((issues, missing_ids));
    }

    Ok(TeamTemplate {
        id,
        name,
        description,
        role_template_ids,
        revision: 0,
        updated_at: String::new(),
    })
}

async fn list_team_templates_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ProfileQuery>,
) -> Result<Json<Value>, RoleApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let (home, label) = resolve_profile_home(&state, q.profile.as_deref())?;
    let _guard = roles_lock()
        .lock()
        .map_err(|_| RoleApiError::unreadable("roles store lock poisoned"))?;
    let doc = load_team_templates_document(&team_templates_file(&home))?;
    Ok(Json(json!({
        "ok": true,
        "profile": label,
        "revision": doc.revision,
        "teamTemplates": doc.team_templates,
    })))
}

async fn put_team_template_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProfileQuery>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, RoleApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    if !valid_role_id(&id) {
        return Err(RoleApiError::bad_request(
            "invalid_id",
            format!("team template id {id} must match [a-z0-9][a-z0-9._-]{{1,63}}"),
        ));
    }
    let expected = expected_revision(&headers, &body)?;
    let (home, label) = resolve_profile_home(&state, q.profile.as_deref())?;
    let _guard = roles_lock()
        .lock()
        .map_err(|_| RoleApiError::unreadable("roles store lock poisoned"))?;
    let roles_doc = load_document(&roles_file(&home))?;
    let path = team_templates_file(&home);
    let mut doc = load_team_templates_document(&path)?;
    let existing_idx = doc.team_templates.iter().position(|t| t.id == id);
    let current_revision = existing_idx.map_or(0, |idx| doc.team_templates[idx].revision);
    if let Some(expected) = expected {
        if expected != current_revision {
            return Err(RoleApiError::new(
                StatusCode::CONFLICT,
                "revision_conflict",
                format!(
                    "team template {id} is at revision {current_revision}, expected {expected}"
                ),
            )
            .with_details(
                json!({ "currentRevision": current_revision, "expectedRevision": expected }),
            ));
        }
    }
    let mut normalized = validate_team_template_candidate(&roles_doc, &body, Some(&id))
        .map_err(|(issues, missing_ids)| {
            let code = issues
                .first()
                .map_or("validation_failed", |i| i.code.as_str());
            let message = issues
                .iter()
                .map(|i| format!("{}: {}", i.field, i.message))
                .collect::<Vec<_>>()
                .join("; ");
            let mut details = json!({ "errors": issues, "profile": label });
            if !missing_ids.is_empty() {
                details["missingIds"] = json!(missing_ids);
            }
            RoleApiError::new(StatusCode::BAD_REQUEST, code, message).with_details(details)
        })?;
    let new_revision = current_revision.saturating_add(1);
    normalized.revision = new_revision;
    normalized.updated_at = now_iso8601();
    if let Some(idx) = existing_idx {
        doc.team_templates[idx] = normalized.clone();
    } else {
        if doc.team_templates.len() >= MAX_TEAM_TEMPLATES {
            return Err(RoleApiError::bad_request(
                "too_many_team_templates",
                format!("at most {MAX_TEAM_TEMPLATES} team templates are allowed"),
            ));
        }
        doc.team_templates.push(normalized.clone());
    }
    doc.team_templates.sort_by(|a, b| a.id.cmp(&b.id));
    doc.version = DEFAULT_STORE_VERSION;
    doc.revision = doc.revision.saturating_add(1);
    save_team_templates_document(&path, &doc)?;
    Ok(Json(json!({
        "ok": true,
        "revision": normalized.revision,
        "storeRevision": doc.revision,
        "profile": label,
        "teamTemplate": normalized,
    })))
}

async fn delete_team_template_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProfileQuery>,
) -> Result<Json<Value>, RoleApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    if !valid_role_id(&id) {
        return Err(RoleApiError::bad_request(
            "invalid_id",
            format!("team template id {id} must match [a-z0-9][a-z0-9._-]{{1,63}}"),
        ));
    }
    let (home, _label) = resolve_profile_home(&state, q.profile.as_deref())?;
    let _guard = roles_lock()
        .lock()
        .map_err(|_| RoleApiError::unreadable("roles store lock poisoned"))?;
    let path = team_templates_file(&home);
    let mut doc = load_team_templates_document(&path)?;
    let Some(idx) = doc.team_templates.iter().position(|t| t.id == id) else {
        return Err(RoleApiError::new(
            StatusCode::NOT_FOUND,
            "team_template_not_found",
            format!("team template {id} not found"),
        ));
    };
    doc.team_templates.remove(idx);
    doc.revision = doc.revision.saturating_add(1);
    save_team_templates_document(&path, &doc)?;
    Ok(Json(json!({ "ok": true })))
}

async fn validate_team_template_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ProfileQuery>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, RoleApiError> {
    verify_request_auth(state.auth_mode(), &headers)?;
    let (home, label) = resolve_profile_home(&state, q.profile.as_deref())?;
    let _guard = roles_lock()
        .lock()
        .map_err(|_| RoleApiError::unreadable("roles store lock poisoned"))?;
    let roles_doc = load_document(&roles_file(&home))?;
    match validate_team_template_candidate(&roles_doc, &body, None) {
        Ok(tpl) => Ok(Json(json!({
            "ok": true,
            "profile": label,
            "teamTemplate": tpl,
        }))),
        Err((errors, missing_ids)) => {
            let mut out = json!({
                "ok": false,
                "profile": label,
                "errors": errors,
            });
            if !missing_ids.is_empty() {
                out["missingIds"] = json!(missing_ids);
            }
            Ok(Json(out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_teams_core::TeamsConfig;

    fn temp_home() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hermes-roles-test-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("temp home");
        dir
    }

    fn state_with_home(home: &FsPath) -> AppState {
        let ws = home.join("ws");
        std::fs::create_dir_all(&ws).expect("ws");
        AppState::new_with_home(
            crate::auth::AuthMode::Legacy,
            ws,
            TeamsConfig::default(),
            home.to_path_buf(),
        )
    }

    fn valid_json() -> Value {
        json!({
            "id": "revisor-astra-low",
            "name": "Revisor Astra Low",
            "baseRole": "reviewer",
            "provider": "openai-codex",
            "model": "gpt-6.3-astra",
            "reasoningEffort": "low",
            "executionPrompt": "Carga bocetos; solo lectura.",
            "skills": ["bocetos", "impeccable", "bocetos"],
            "toolPolicy": "strict-readonly"
        })
    }

    #[test]
    fn validates_and_normalizes_template() {
        let home = temp_home();
        let state = state_with_home(&home);
        let role = validate_candidate(&state, &valid_json(), None).expect("valid");
        assert_eq!(role.id, "revisor-astra-low");
        assert_eq!(role.skills, vec!["bocetos", "impeccable"]);
        assert!(role.enabled);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn strips_model_prefix_and_derives_provider() {
        let home = temp_home();
        let state = state_with_home(&home);
        let mut body = valid_json();
        body["provider"] = json!(null);
        body["model"] = json!("@deepseek:deepseek-flash");
        let role = validate_candidate(&state, &body, None).expect("valid");
        assert_eq!(role.provider.as_deref(), Some("deepseek"));
        assert_eq!(role.model.as_deref(), Some("deepseek-flash"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn defaults_policy_by_base_role() {
        let home = temp_home();
        let state = state_with_home(&home);
        let mut body = valid_json();
        body.as_object_mut().expect("obj").remove("toolPolicy");
        let role = validate_candidate(&state, &body, None).expect("valid");
        assert_eq!(role.tool_policy, "strict-readonly");
        let mut body2 = valid_json();
        body2["baseRole"] = json!("engineer");
        body2.as_object_mut().expect("obj").remove("toolPolicy");
        let role2 = validate_candidate(&state, &body2, None).expect("valid");
        assert_eq!(role2.tool_policy, "coding");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rejects_unknown_policy_route_secrets_and_bad_id() {
        let home = temp_home();
        let state = state_with_home(&home);
        let mut body = valid_json();
        body["toolPolicy"] = json!("super-admin");
        let err = validate_candidate(&state, &body, None).expect_err("unknown policy");
        assert!(error_is_forbidden(&err));
        assert_eq!(err[0].code, "tool_policy_not_allowed");

        let mut one_sided = valid_json();
        one_sided["provider"] = json!(null);
        let err = validate_candidate(&state, &one_sided, None).expect_err("route incomplete");
        assert_eq!(err[0].code, "route_incomplete");

        let mut secret = valid_json();
        secret["executionPrompt"] = json!("use api_key=sk-abcdefghijklmnop");
        let err = validate_candidate(&state, &secret, None).expect_err("secret");
        assert_eq!(err[0].code, "secret_not_allowed");

        let mut bad_id = valid_json();
        bad_id["id"] = json!("Bad ID!");
        let err = validate_candidate(&state, &bad_id, None).expect_err("bad id");
        assert_eq!(err[0].code, "invalid_id");

        let mut email = valid_json();
        email["name"] = json!("persona@example.com");
        let err = validate_candidate(&state, &email, None).expect_err("email");
        assert_eq!(err[0].code, "secret_not_allowed");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn store_roundtrip_is_atomic_0600_and_profile_isolated() {
        let home = temp_home();
        let state = state_with_home(&home);
        let doc = RolesDocument {
            version: 1,
            revision: 3,
            roles: vec![validate_candidate(&state, &valid_json(), None).expect("valid")],
        };
        let path = roles_file(&home);
        save_document(&path, &doc).expect("save");
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "roles store must be 0600");
        }
        let loaded = load_document(&path).expect("load");
        assert_eq!(loaded.revision, 3);
        assert_eq!(loaded.roles.len(), 1);
        assert_eq!(loaded.roles[0].id, "revisor-astra-low");

        // Profile isolation: a named profile has its own store and does not see the default one.
        let profile_home = home.join("profiles").join("alpha");
        std::fs::create_dir_all(&profile_home).expect("profile dir");
        let (resolved_home, label) = resolve_profile_home(&state, Some("alpha")).expect("profile");
        assert_eq!(label, "alpha");
        assert_eq!(resolved_home, profile_home);
        assert!(load_document(&roles_file(&resolved_home)).expect("empty").roles.is_empty());
        assert!(resolve_profile_home(&state, Some("beta")).is_err());
        assert!(resolve_profile_home(&state, Some("../alpha")).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn corrupt_store_is_reported_not_replaced() {
        let home = temp_home();
        let state = state_with_home(&home);
        let path = roles_file(&home);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, b"{not-json").expect("write corrupt");
        let err = load_document(&path).expect_err("must fail closed");
        assert_eq!(err.code, "roles_store_unreadable");
        let raw = std::fs::read_to_string(&path).expect("still there");
        assert_eq!(raw, "{not-json");
        let _ = std::fs::remove_dir_all(&home);
        let _ = state;
    }

    #[test]
    fn iso_clock_is_utc_zulu() {
        let ts = now_iso8601();
        assert!(ts.ends_with('Z'));
        assert_eq!(ts.len(), 20);
    }

    #[test]
    fn team_template_validation_and_crud_fail_closed() {
        let dir = std::env::temp_dir().join(format!("hermes-tt-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let roles_doc = RolesDocument {
            version: DEFAULT_STORE_VERSION,
            revision: 1,
            roles: vec![
                RoleTemplate {
                    id: "role-a".to_string(),
                    name: "Role A".to_string(),
                    base_role: "capitan".to_string(),
                    provider: Some("openai-codex".to_string()),
                    model: Some("gpt-6.3-astra".to_string()),
                    reasoning_effort: None,
                    tool_policy: "coding".to_string(),
                    skills: vec![],
                    execution_prompt: None,
                    enabled: true,
                    revision: 1,
                    updated_at: String::new(),
                },
                RoleTemplate {
                    id: "role-disabled".to_string(),
                    name: "Disabled".to_string(),
                    base_role: "revisor".to_string(),
                    provider: None,
                    model: None,
                    reasoning_effort: None,
                    tool_policy: "readonly".to_string(),
                    skills: vec![],
                    execution_prompt: None,
                    enabled: false,
                    revision: 1,
                    updated_at: String::new(),
                },
            ],
        };

        // 1. Valid candidate
        let ok = validate_team_template_candidate(
            &roles_doc,
            &json!({
                "id": "general-nube",
                "name": "General Nube",
                "description": "Equipo base",
                "roleTemplateIds": ["role-a"]
            }),
            Some("general-nube"),
        );
        assert!(ok.is_ok(), "expected valid team template: {ok:?}");

        // 2. Missing / disabled role fails closed with missingIds
        let err = validate_team_template_candidate(
            &roles_doc,
            &json!({
                "id": "general-nube",
                "name": "General Nube",
                "roleTemplateIds": ["role-a", "missing-role", "role-disabled"]
            }),
            Some("general-nube"),
        )
        .unwrap_err();
        assert_eq!(err.1, vec!["missing-role".to_string(), "role-disabled".to_string()]);
        assert!(err.0.iter().any(|i| i.code == "role_template_not_found"));

        // 3. Duplicate roleTemplateIds rejected
        let dup = validate_team_template_candidate(
            &roles_doc,
            &json!({
                "id": "general-nube",
                "name": "General Nube",
                "roleTemplateIds": ["role-a", "role-a"]
            }),
            Some("general-nube"),
        )
        .unwrap_err();
        assert!(dup.0.iter().any(|i| i.code == "duplicate_role_template_id"));

        // 4. Secret rejected
        let sec = validate_team_template_candidate(
            &roles_doc,
            &json!({
                "id": "general-nube",
                "name": "General Nube",
                "description": "sk-1234567890abcdefghijklmnop",
                "roleTemplateIds": ["role-a"]
            }),
            Some("general-nube"),
        )
        .unwrap_err();
        assert!(sec.0.iter().any(|i| i.code == "secret_not_allowed"));

        // 5. Atomic save + reload
        let path = team_templates_file(&dir);
        let mut doc = load_team_templates_document(&path).unwrap();
        assert!(doc.team_templates.is_empty());
        doc.team_templates.push(ok.unwrap());
        doc.revision = 1;
        save_team_templates_document(&path, &doc).unwrap();
        let reloaded = load_team_templates_document(&path).unwrap();
        assert_eq!(reloaded.revision, 1);
        assert_eq!(reloaded.team_templates.len(), 1);
        assert_eq!(reloaded.team_templates[0].id, "general-nube");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
