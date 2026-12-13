//! `writeScopes` normalization / conflict rules and prompt-size guardrails.
//!
//! Contract (`CONTRATO.md` §2, `AUDITORIA.md` §7 Fase 1/2):
//! - Concrete, workspace-relative paths only: no `.`, no `..`, no absolute paths,
//!   no globs, no trailing slash, `/` separators.
//! - Conflicts are decided by path **segments**, not textual prefixes:
//!   `src/a` and `src/ab` do not overlap; `src/a` and `src/a/b.rs` do.
//! - `inScope` is declarative model guidance, never a write lease: only
//!   `writeScopes` reserves writing.

use crate::error::{Result, TeamsError};
use crate::types::{TaskStatus, TeamTask};
use std::fs;
use std::path::Path;

/// Maximum characters accepted in a task objective before dispatch (`goal <= 16000`).
pub const MAX_OBJECTIVE_CHARS: usize = 16_000;
/// Maximum characters accepted in the full dispatch prompt (`prompt <= 32000`).
pub const MAX_PROMPT_CHARS: usize = 32_000;

/// Normalize one declared write path, rejecting anything that is not a concrete path.
pub fn normalize_write_scope(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(TeamsError::InvalidInput(
            "writeScopes entry cannot be empty".to_string(),
        ));
    }
    let reject = |why: &str| {
        Err(TeamsError::InvalidInput(format!(
            "invalid writeScopes entry '{raw}': {why}"
        )))
    };
    if trimmed.contains('\0') {
        return reject("contains NUL");
    }
    if trimmed.contains('*') || trimmed.contains('?') {
        return reject("globs are not allowed (use concrete paths)");
    }
    if trimmed.contains('\\') {
        return reject("use '/' as separator");
    }
    if trimmed.starts_with('/') || trimmed.starts_with("\\\\") {
        return reject("absolute paths are not allowed");
    }
    if trimmed.len() > 1 && trimmed.as_bytes().get(1) == Some(&b':') {
        return reject("absolute paths are not allowed");
    }

    let mut parts: Vec<&str> = Vec::new();
    for part in trimmed.split('/') {
        match part {
            "" | "." => continue,
            ".." => return reject("path escapes the workspace ('..')"),
            seg => parts.push(seg),
        }
    }
    if parts.is_empty() {
        return reject("'.' does not reserve any concrete resource");
    }
    Ok(parts.join("/"))
}

/// Normalize a declared list, de-duplicating while preserving declared order.
pub fn normalize_write_scopes(raw: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(raw.len());
    for entry in raw {
        let norm = normalize_write_scope(entry)?;
        if !out.contains(&norm) {
            out.push(norm);
        }
    }
    Ok(out)
}

/// Normalize the optional `writeScopes` input (`None` = not declared, `[]` = declared empty).
pub fn normalize_optional_write_scopes(raw: Option<Vec<String>>) -> Result<Option<Vec<String>>> {
    match raw {
        None => Ok(None),
        Some(list) => Ok(Some(normalize_write_scopes(&list)?)),
    }
}

/// Reject scopes whose *existing* prefix resolves outside `workspace` through a symlink.
///
/// Lexical normalization alone cannot see `ln -> /etc`; a scope such as `ln/passwd` is
/// lexically inside the workspace but writes outside it (t21/SCOPES). The deepest existing
/// ancestor of every scope must canonicalize under the canonical workspace root, so a link
/// that points outside is refused while a brand-new leaf under an in-tree directory is fine.
pub fn validate_scopes_under_workspace(workspace: &Path, scopes: &[String]) -> Result<()> {
    let root = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    for scope in scopes {
        let mut current = root.clone();
        for segment in scope.split('/').filter(|s| !s.is_empty()) {
            let next = current.join(segment);
            let Ok(meta) = fs::symlink_metadata(&next) else {
                // Nothing below a missing component can exist yet: the rest is a new leaf.
                break;
            };
            if meta.file_type().is_symlink() {
                let resolved = fs::canonicalize(&next).map_err(|_| {
                    TeamsError::InvalidInput(format!(
                        "writeScopes entry '{scope}' has a dangling link at '{}'",
                        next.display()
                    ))
                })?;
                if !resolved.starts_with(&root) {
                    return Err(TeamsError::InvalidInput(format!(
                        "writeScopes entry '{scope}' escapes the workspace through link '{}' -> '{}'",
                        next.display(),
                        resolved.display()
                    )));
                }
                current = resolved;
            } else {
                current = next;
            }
        }
        let resolved = fs::canonicalize(&current).unwrap_or(current);
        if !resolved.starts_with(&root) {
            return Err(TeamsError::InvalidInput(format!(
                "writeScopes entry '{scope}' resolves outside the workspace ('{}')",
                resolved.display()
            )));
        }
    }
    Ok(())
}

fn segments(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|s| !s.is_empty())
}

/// Segment-wise overlap: equal paths or one nesting inside the other.
#[must_use]
pub fn scopes_overlap(a: &str, b: &str) -> bool {
    let a_segs: Vec<&str> = segments(a).collect();
    let b_segs: Vec<&str> = segments(b).collect();
    let shared = a_segs.len().min(b_segs.len());
    a_segs[..shared] == b_segs[..shared]
}

/// Active tasks whose declared `writeScopes` overlap `candidate`, excluding `candidate_id`.
#[must_use]
pub fn conflicting_active_tasks(
    tasks: &[TeamTask],
    candidate_id: &str,
    candidate: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    for task in tasks {
        if task.id == candidate_id || !task.status.is_active() {
            continue;
        }
        let Some(owned) = task.write_scopes.as_deref() else {
            continue;
        };
        let clash = candidate
            .iter()
            .any(|mine| owned.iter().any(|theirs| scopes_overlap(mine, theirs)));
        if clash {
            out.push(task.id.clone());
        }
    }
    out
}

/// Reject oversized objectives before any directive is emitted (`Pending` stays untouched).
pub fn validate_objective(task_id: &str, objective: Option<&str>) -> Result<()> {
    if let Some(obj) = objective {
        let chars = obj.chars().count();
        if chars > MAX_OBJECTIVE_CHARS {
            return Err(TeamsError::InvalidInput(format!(
                "task '{task_id}': el objetivo excede el limite de prompt de {MAX_OBJECTIVE_CHARS} caracteres (recibidos {chars}); divídelo o resume el contexto antes de reclamar"
            )));
        }
    }
    Ok(())
}

/// Reject an assembled dispatch prompt that exceeds the model window budget.
pub fn validate_prompt(task_id: &str, prompt: &str) -> Result<()> {
    let chars = prompt.chars().count();
    if chars > MAX_PROMPT_CHARS {
        return Err(TeamsError::InvalidInput(format!(
            "task '{task_id}': el prompt de despacho excede {MAX_PROMPT_CHARS} caracteres (recibidos {chars}); el claim se rechaza antes de emitir la directiva"
        )));
    }
    Ok(())
}

/// True when the member may write: an explicit read-only policy cannot own a `repair`.
#[must_use]
pub fn policy_is_readonly(policy: Option<&str>) -> bool {
    policy
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|p| p.to_ascii_lowercase().contains("readonly"))
}

/// Statuses that hold a write reservation.
#[must_use]
pub fn holds_write_lease(status: TaskStatus) -> bool {
    status.is_active()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_rejects() {
        assert_eq!(normalize_write_scope("./src/b.rs").unwrap(), "src/b.rs");
        assert_eq!(normalize_write_scope("src/c/").unwrap(), "src/c");
        assert_eq!(normalize_write_scope("src//a").unwrap(), "src/a");
        for bad in [".", "..", "src/*.rs", "/etc/passwd", "../fuera", "", "a\\b"] {
            assert!(normalize_write_scope(bad).is_err(), "{bad} debe fallar");
        }
    }

    #[test]
    fn conflicts_are_segment_based() {
        assert!(!scopes_overlap("src/a", "src/ab"));
        assert!(scopes_overlap("src/a", "src/a/b.rs"));
        assert!(scopes_overlap("src/a/b.rs", "src/a"));
        assert!(scopes_overlap("src/a", "src/a"));
        assert!(!scopes_overlap("src/a", "src/b"));
    }

    #[test]
    fn prompt_guards() {
        assert!(validate_objective("t1", Some(&"x".repeat(MAX_OBJECTIVE_CHARS))).is_ok());
        assert!(validate_objective("t1", Some(&"x".repeat(MAX_OBJECTIVE_CHARS + 1))).is_err());
        assert!(validate_prompt("t1", &"x".repeat(MAX_PROMPT_CHARS + 1)).is_err());
    }
}
