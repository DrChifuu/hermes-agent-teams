"""Role template resolution engine for the Hermes Agent Teams plugin (PLAN.md r2).

Precedence per field is strict: explicit prompt/turn override > role template > Captain
session route. Empty fields fall through; an explicit invalid value never falls back and
never gets silently substituted. All failures raise :class:`RoleResolutionError` with a
stable machine code so callers can block the dispatch and report it.

The engine is pure (catalog/catalogs are injected) so it can be tested without Hermes,
while ``resolve_captain_route`` performs live loopback reads against Hermes WebUI when
available.
"""

from __future__ import annotations

import json
import os
import re
import sqlite3
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

DEFAULT_MAX_SKILLS = 16
DEFAULT_MAX_EXECUTION_PROMPT_CHARS = 12000
DEFAULT_WEBUI_URL = "http://127.0.0.1:8787"

READONLY_BASE_ROLES = {
    "reviewer",
    "revisor",
    "architect",
    "arquitecto",
    "arquitecto-revisor",
    "auditor",
    "explorer",
    "inspector",
}


class RoleResolutionError(Exception):
    """Fail-closed role/route resolution error with a stable code."""

    def __init__(
        self,
        code: str,
        message: str | None = None,
        details: Mapping[str, Any] | None = None,
    ) -> None:
        self.code = code
        self.message = message or code
        self.details = dict(details or {})
        super().__init__(self.message)

    def legacy_error(self) -> str:
        """String stored in ``spawn_error`` / surfaced to the Captain."""
        if self.code and not self.message.startswith(self.code):
            return f"{self.code}: {self.message}"
        return self.message

    def as_dict(self) -> dict[str, Any]:
        return {"code": self.code, "message": self.message, "details": self.details}


def now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _clean(value: Any) -> str | None:
    if isinstance(value, str):
        trimmed = value.strip()
        if trimmed:
            return trimmed
    return None


def _first(*values: Any) -> tuple[str | None, str | None]:
    """Return ``(value, source_label)`` for the first non-empty candidate."""
    for label, value in values:
        cleaned = _clean(value)
        if cleaned:
            return cleaned, label
    return None, None


def _get(mapping: Mapping[str, Any] | None, *keys: str) -> Any:
    if not isinstance(mapping, Mapping):
        return None
    for key in keys:
        if key in mapping and mapping[key] is not None:
            return mapping[key]
    return None


# ------------------------------------------------------------------ catalogs


def _model_entry_ids(raw_model: Any) -> tuple[str | None, str | None, dict[str, Any] | None]:
    """Normalize one catalog model row into ``(provider_hint, clean_model_id, entry)``."""
    if isinstance(raw_model, str):
        raw_id = raw_model
        entry: dict[str, Any] | None = None
    elif isinstance(raw_model, Mapping):
        if raw_model.get("hidden") is True or raw_model.get("disabled") is True or raw_model.get("enabled") is False:
            return (None, None, None)
        raw_id = _clean(_get(raw_model, "id", "model", "name"))
        entry = dict(raw_model)
    else:
        return (None, None, None)
    if not raw_id:
        return (None, None, None)
    provider_hint = None
    model_id = raw_id
    if raw_id.startswith("@") and ":" in raw_id:
        prefix, bare = raw_id[1:].rsplit(":", 1)
        if bare.strip():
            provider_hint = prefix.strip() or None
            model_id = bare.strip()
    return (provider_hint, model_id, entry)


def normalize_model_catalog(catalog: Any) -> dict[tuple[str, str], dict[str, Any]]:
    """Build ``{(provider, model): entry}`` from Hermes ``/api/models`` or test shapes."""
    if catalog is None:
        raise RoleResolutionError("catalog_unavailable", "model catalog is unavailable")
    pairs: dict[tuple[str, str], dict[str, Any]] = {}
    groups: list[Any] = []
    if isinstance(catalog, Mapping):
        if isinstance(catalog.get("groups"), list):
            groups = list(catalog["groups"])
        elif isinstance(catalog.get("models"), list) and not any(
            isinstance(v, list) for v in catalog.values()
        ):
            groups = [catalog]
        else:
            for prov, models in catalog.items():
                if prov in {"active_provider", "default_model", "aliases"}:
                    continue
                if isinstance(models, list):
                    groups.append({"provider_id": prov, "models": models})
    elif isinstance(catalog, (list, tuple)):
        groups = list(catalog)
    elif hasattr(catalog, "__iter__"):
        groups = list(catalog)
    for group in groups:
        if not isinstance(group, Mapping):
            continue
        group_provider = _clean(_get(group, "provider_id", "providerId", "id", "provider", "name"))
        models = group.get("models")
        if not isinstance(models, list):
            models = group.get("extra_models") if isinstance(group.get("extra_models"), list) else []
        for raw_model in models:
            hint, model_id, entry = _model_entry_ids(raw_model)
            if not model_id:
                continue
            provider = group_provider or hint
            if not provider:
                # A model id carrying `@provider:` is self-describing even without group metadata.
                if hint:
                    provider = hint
                else:
                    continue
            pairs[(provider, model_id)] = entry or {}
    if not pairs and isinstance(catalog, Mapping) and "groups" in catalog:
        # An explicitly empty catalog is valid (zero available models).
        return pairs
    return pairs


def _supported_efforts(entry: Mapping[str, Any] | None) -> list[str] | None:
    if not isinstance(entry, Mapping):
        return None
    for key in (
        "reasoning_efforts",
        "reasoningEfforts",
        "supported_reasoning_efforts",
        "supportedReasoningEfforts",
        "efforts",
        "effort_levels",
    ):
        raw = entry.get(key)
        if isinstance(raw, list):
            values = [str(v).strip() for v in raw if str(v).strip()]
            if values:
                return values
    return None


def normalize_skills_catalog(catalog: Any) -> tuple[set[str], set[str]]:
    """Return ``(enabled_names, disabled_names)`` from live ``/api/skills`` or test shapes."""
    if catalog is None:
        raise RoleResolutionError("skills_catalog_unavailable", "skills catalog is unavailable")
    enabled: set[str] = set()
    disabled: set[str] = set()
    items: list[Any] = []
    if isinstance(catalog, Mapping):
        if isinstance(catalog.get("skills"), list):
            items = list(catalog["skills"])
        else:
            for name, meta in catalog.items():
                if isinstance(meta, Mapping):
                    entry = dict(meta)
                    entry.setdefault("name", name)
                    items.append(entry)
                elif meta is False:
                    disabled.add(str(name))
                elif meta is True or meta is None:
                    enabled.add(str(name))
                elif isinstance(meta, str):
                    (disabled if meta.strip().lower() in {"disabled", "off"} else enabled).add(str(name))
    elif isinstance(catalog, (set, frozenset, list, tuple)):
        items = list(catalog)
    for item in items:
        if isinstance(item, str):
            name = item.strip()
            if name:
                enabled.add(name)
            continue
        if not isinstance(item, Mapping):
            continue
        name = _clean(_get(item, "name", "id"))
        if not name:
            continue
        is_disabled = (
            item.get("disabled") is True
            or item.get("enabled") is False
            or str(item.get("status") or "").strip().lower() in {"disabled", "missing"}
        )
        if is_disabled:
            disabled.add(name)
            enabled.discard(name)
        elif name not in disabled:
            enabled.add(name)
    return enabled, disabled


# ---------------------------------------------------------------- policy utils


def normalize_policy_filter(raw: Any) -> dict[str, Any]:
    if not isinstance(raw, Mapping):
        raise RoleResolutionError("tool_policy_invalid", "policy filter must be an object")
    allow = raw.get("allow")
    deny = raw.get("deny")
    if allow is not None and not (
        isinstance(allow, list) and all(isinstance(x, str) for x in allow)
    ):
        raise RoleResolutionError("tool_policy_invalid", "allow must be a list of tool names")
    if deny is not None and not (
        isinstance(deny, list) and all(isinstance(x, str) for x in deny)
    ):
        raise RoleResolutionError("tool_policy_invalid", "deny must be a list of tool names")
    policy: dict[str, Any] = {
        "allow": sorted({x.strip() for x in allow if x.strip()}) if allow is not None else None,
        "deny": sorted({x.strip() for x in (deny or []) if x.strip()}),
    }
    if raw.get("closed") is True or (policy["allow"] == [] and not policy["deny"]):
        policy["closed"] = True
    return policy


def resolve_policy(policy_id: str, policy_filters: Mapping[str, Any] | None) -> dict[str, Any]:
    pid = policy_id.strip()
    if not pid:
        raise RoleResolutionError("tool_policy_invalid", "empty tool policy id")
    if not isinstance(policy_filters, Mapping):
        raise RoleResolutionError(
            "tool_policy_unavailable",
            f"cannot resolve tool policy '{pid}': policy catalog unavailable",
        )
    raw = policy_filters.get(pid)
    if raw is None:
        available = ", ".join(sorted(str(k) for k in policy_filters.keys()))
        raise RoleResolutionError(
            "tool_policy_invalid",
            f"unknown tool policy '{pid}' (available: {available})",
        )
    return normalize_policy_filter(raw)


def intersect_policy_filters(
    first: Mapping[str, Any] | None, second: Mapping[str, Any] | None
) -> dict[str, Any] | None:
    """Restrictive intersection: denies accumulate; an allow list can only shrink."""
    if first is None and second is None:
        return None
    filters = [normalize_policy_filter(f) for f in (first, second) if f is not None]
    deny = sorted({tool for f in filters for tool in f.get("deny", [])})
    allows = [set(f["allow"]) for f in filters if f.get("allow") is not None]
    allow: list[str] | None = None
    if allows:
        common = set.intersection(*allows) if allows else set()
        allow = sorted(common)
    result: dict[str, Any] = {"allow": allow, "deny": deny}
    if any(f.get("closed") for f in filters):
        result["closed"] = True
    if (allow is not None and not allow and not deny) or result.get("closed"):
        result["closed"] = True
    return result


def policy_allows(filter_obj: Mapping[str, Any] | None, tool_name: str) -> bool:
    """Fail-closed check used to assert that a prompt never expanded a role policy."""
    if filter_obj is None:
        return True
    normalized = normalize_policy_filter(filter_obj)
    if normalized.get("closed"):
        return False
    if tool_name in set(normalized.get("deny", [])):
        return False
    allow = normalized.get("allow")
    if allow is not None and tool_name not in set(allow):
        return False
    return True


# ---------------------------------------------------------------- main resolver


def resolve_effective_member_route(
    *,
    prompt: Mapping[str, Any] | None = None,
    role_template: Mapping[str, Any] | None = None,
    role_template_id: str | None = None,
    session_route: Mapping[str, Any] | None = None,
    model_catalog: Any = None,
    skills_catalog: Any = None,
    policy_filters: Mapping[str, Any] | None = None,
    max_skills: int = DEFAULT_MAX_SKILLS,
    max_prompt_chars: int = DEFAULT_MAX_EXECUTION_PROMPT_CHARS,
    strict_catalog: bool | None = None,
    require_session_route: bool = False,
) -> dict[str, Any]:
    """Resolve one member's effective route with ``prompt > rol > sesión`` precedence.

    ``strict_catalog`` defaults to True when a role template or skills are involved, and
    False for legacy members that never engaged the role engine.
    """
    prompt = dict(prompt or {})
    role = dict(role_template or {})
    session = dict(session_route or {}) if isinstance(session_route, Mapping) else {}
    role_id = _clean(role_template_id) or _clean(_get(role, "id"))
    session_available = bool(
        session
        and session.get("resolved", True) is not False
        and (_clean(session.get("provider")) or _clean(session.get("model")))
    )
    if strict_catalog is None:
        strict_catalog = bool(role_template is not None or prompt.get("skills"))

    role_label = f"role:{role_id}" if role_id else "role"

    # --- route pair (provider/model) ---
    p_prov = _clean(_get(prompt, "provider"))
    p_model = _clean(_get(prompt, "model"))
    r_prov = _clean(_get(role, "provider"))
    r_model = _clean(_get(role, "model"))
    s_prov = _clean(session.get("provider")) if session_available else None
    s_model = _clean(session.get("model")) if session_available else None

    provider, provider_source = _first(
        ("prompt", p_prov), (role_label, r_prov), ("session", s_prov)
    )
    model, model_source = _first(("prompt", p_model), (role_label, r_model), ("session", s_model))

    # Normalize `@provider:model` ids and derive a missing provider from the prefix.
    if model and model.startswith("@") and ":" in model:
        prefix, bare = model[1:].rsplit(":", 1)
        bare = bare.strip()
        if bare:
            if not provider and model_source in {"prompt", role_label}:
                provider = prefix.strip() or provider
                provider_source = model_source
            elif not provider and prefix.strip():
                provider = prefix.strip()
                provider_source = model_source
            model = bare

    needs_route = bool(role_template is not None or strict_catalog or require_session_route)
    if not provider and not model:
        if needs_route:
            if not session_available:
                raise RoleResolutionError(
                    "captain_route_unresolved",
                    "cannot resolve a route from prompt/role and the Captain session route is unavailable",
                    {"sessionId": _get(session, "sessionId", "session_id")},
                )
            raise RoleResolutionError(
                "route_incomplete",
                "no provider/model could be resolved (session route incomplete)",
                {"sessionId": _get(session, "sessionId", "session_id")},
            )
        # Legacy members with no role and no explicit route keep delegating inheritance.
        provider, model = None, None
    elif not provider or not model:
        raise RoleResolutionError(
            "route_incomplete",
            f"provider/model pair is incomplete (provider={provider!r}, model={model!r})",
            {"provider": provider, "model": model},
        )

    # --- model catalog validation (fail closed, never substitute) ---
    catalog_entries: dict[tuple[str, str], dict[str, Any]] = {}
    if model:
        if model_catalog is None:
            if strict_catalog:
                raise RoleResolutionError(
                    "catalog_unavailable",
                    "model catalog is unavailable; cannot validate the resolved route",
                )
        else:
            catalog_entries = normalize_model_catalog(model_catalog)
            key = (provider or "", model)
            if key not in catalog_entries:
                raise RoleResolutionError(
                    "model_unavailable",
                    f"model_unavailable: {provider}/{model}",
                    {"provider": provider, "model": model},
                )

    # --- reasoning effort (per-field precedence) ---
    p_effort = _clean(_get(prompt, "reasoningEffort", "reasoning_effort"))
    r_effort = _clean(_get(role, "reasoningEffort", "reasoning_effort"))
    s_effort = _clean(session.get("reasoningEffort", "reasoning_effort")) if session_available else None
    effort, effort_source = _first(
        ("prompt", p_effort), (role_label, r_effort), ("session", s_effort)
    )
    if effort == "default":
        effort, effort_source = None, None
    if effort and model and catalog_entries:
        entry = catalog_entries.get((provider or "", model)) or {}
        supported = _supported_efforts(entry)
        if supported is not None and effort not in supported:
            raise RoleResolutionError(
                "reasoning_effort_unavailable",
                f"reasoningEffort '{effort}' is not supported by {provider}/{model} "
                f"(supported: {', '.join(supported)})",
                {"provider": provider, "model": model, "supported": supported},
            )

    # --- execution prompt: role mandate first, specific prompt appended after ---
    role_prompt = _clean(_get(role, "executionPrompt", "execution_prompt")) if role else None
    prompt_prompt = _clean(_get(prompt, "executionPrompt", "execution_prompt"))
    if role_prompt and prompt_prompt:
        execution_prompt = role_prompt if prompt_prompt == role_prompt else f"{role_prompt}\n\n{prompt_prompt}"
    else:
        execution_prompt = role_prompt or prompt_prompt
    if execution_prompt and len(execution_prompt) > max_prompt_chars:
        raise RoleResolutionError(
            "prompt_too_long",
            f"executionPrompt is {len(execution_prompt)} chars > {max_prompt_chars}",
            {"length": len(execution_prompt), "limit": max_prompt_chars},
        )

    # --- skills union + live catalog revalidation (fail closed) ---
    raw_role_skills = role.get("skills") or []
    raw_prompt_skills = _get(prompt, "skills") or []
    if isinstance(raw_role_skills, str):
        raw_role_skills = [raw_role_skills]
    if isinstance(raw_prompt_skills, str):
        raw_prompt_skills = [raw_prompt_skills]
    requested_skills: list[str] = []
    for item in list(raw_role_skills) + list(raw_prompt_skills):
        name = _clean(item)
        if name and name not in requested_skills:
            requested_skills.append(name)
    if len(requested_skills) > max_skills:
        raise RoleResolutionError(
            "skills_limit_exceeded",
            f"{len(requested_skills)} skills requested > limit {max_skills}",
            {"skills": requested_skills, "limit": max_skills},
        )
    resolved_skills: list[str] = []
    if requested_skills:
        enabled, disabled = normalize_skills_catalog(skills_catalog)
        missing = [name for name in requested_skills if name not in enabled]
        if missing:
            details: dict[str, Any] = {"missing": missing}
            disabled_hits = [n for n in missing if n in disabled]
            if disabled_hits:
                details["disabled"] = disabled_hits
            raise RoleResolutionError(
                "skills_missing",
                f"skills_missing: {', '.join(missing)}",
                details,
            )
        resolved_skills = requested_skills

    # --- permissions: restrictive intersection, prompt cannot expand role policy ---
    role_policy_id = _clean(_get(role, "toolPolicy", "tool_policy")) if role else None
    prompt_policy_id = _clean(_get(prompt, "toolPolicy", "tool_policy"))
    prompt_filter_raw = _get(prompt, "toolFilter", "tool_filter")
    role_filter: dict[str, Any] | None = None
    prompt_filter: dict[str, Any] | None = None
    if role_template is not None:
        if not role_policy_id:
            raise RoleResolutionError(
                "tool_policy_invalid",
                f"role template '{role_id or '?'}' has no toolPolicy",
            )
        role_filter = resolve_policy(role_policy_id, policy_filters)
    if prompt_policy_id:
        if isinstance(policy_filters, Mapping) and prompt_policy_id in policy_filters:
            prompt_filter = resolve_policy(prompt_policy_id, policy_filters)
        elif prompt_filter_raw is not None:
            prompt_filter = normalize_policy_filter(prompt_filter_raw)
        else:
            # Unknown prompt policy is an explicit invalid value: block, never fall through.
            resolve_policy(prompt_policy_id, policy_filters)  # raises
    elif prompt_filter_raw is not None:
        prompt_filter = normalize_policy_filter(prompt_filter_raw)
    effective_filter = intersect_policy_filters(role_filter, prompt_filter)
    if role_template is not None:
        effective_policy_id = role_policy_id
        if prompt_policy_id and prompt_policy_id != role_policy_id:
            effective_policy_id = f"{role_policy_id}+{prompt_policy_id}"
    else:
        effective_policy_id = prompt_policy_id

    def _summarize(sources: Sequence[str | None]) -> str:
        distinct = {s for s in sources if s}
        if not distinct:
            return "inherit"
        if len(distinct) == 1:
            return next(iter(distinct))
        return "mixed"

    route_source = _summarize([provider_source, model_source, effort_source])
    template_revision = role.get("revision") if role_template is not None else None
    resolved_at = now_iso()
    return {
        "provider": provider,
        "model": model,
        "reasoningEffort": effort,
        "executionPrompt": execution_prompt,
        "skills": resolved_skills,
        "toolPolicy": effective_policy_id,
        "toolPolicyBase": role_policy_id,
        "toolPolicyPrompt": prompt_policy_id,
        "toolFilter": effective_filter,
        "roleTemplateId": role_id,
        "templateRevision": template_revision,
        "resolvedAt": resolved_at,
        "routeSource": route_source,
        "fieldSources": {
            "provider": provider_source or "inherit",
            "model": model_source or "inherit",
            "reasoningEffort": effort_source or "inherit",
            "executionPrompt": (
                "role+prompt"
                if role_prompt and prompt_prompt and role_prompt != prompt_prompt
                else ("role" if role_prompt else ("prompt" if prompt_prompt else "inherit"))
            ),
            "skills": "role+prompt" if raw_role_skills and raw_prompt_skills else ("role" if raw_role_skills else ("prompt" if raw_prompt_skills else "inherit")),
            "toolPolicy": "role+prompt" if role_template is not None and prompt_filter is not None else ("role" if role_template is not None else ("prompt" if prompt_filter is not None else "inherit")),
        },
        "skillsResolved": resolved_skills,
        "sessionId": _get(session, "sessionId", "session_id") if session_available else None,
    }


# ------------------------------------------------------------------ Captain


def fetch_webui_session(
    session_id: str,
    base_url: str | None = None,
    timeout: float = 1.5,
) -> dict[str, Any] | None:
    """Read the Captain's live session route from Hermes WebUI (read-only, no cookies/tokens)."""
    sid = (session_id or "").strip()
    if not sid:
        return None
    base = (base_url or os.environ.get("HERMES_WEBUI_URL") or DEFAULT_WEBUI_URL).rstrip("/")
    query = urllib.parse.urlencode(
        {"session_id": sid, "messages": "0", "resolve_model": "1"}
    )
    req = urllib.request.Request(f"{base}/api/session?{query}", method="GET")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            if not (200 <= getattr(resp, "status", 200) < 300):
                return None
            payload = json.loads(resp.read().decode("utf-8", errors="replace"))
    except Exception:  # noqa: BLE001
        return None
    if not isinstance(payload, dict):
        return None
    session = payload.get("session") if isinstance(payload.get("session"), dict) else payload
    return session if isinstance(session, dict) else None


def lookup_session_model_from_db(
    session_id: str,
    hermes_home: str | Path | None = None,
) -> tuple[str | None, str | None]:
    """Best-effort `(provider, model)` from Hermes SQLite state.db (no effort column)."""
    sid = (session_id or "").strip()
    if not sid:
        return (None, None)
    home = hermes_home or os.environ.get("HERMES_HOME") or os.path.expanduser("~/.hermes")
    db_path = Path(home) / "state.db"
    if not db_path.is_file():
        return (None, None)
    try:
        con = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=1.0)
        try:
            row = con.execute(
                "SELECT billing_provider, model FROM sessions WHERE id = ? LIMIT 1",
                (sid,),
            ).fetchone()
        finally:
            con.close()
        if row:
            return (_clean(row[0]), _clean(row[1]))
    except Exception:  # noqa: BLE001
        pass
    return (None, None)


def resolve_captain_route(
    *,
    session_id: str = "",
    parent_agent: Any = None,
    webui_base_url: str | None = None,
    timeout: float = 1.5,
    session_fetcher: Callable[[str], Mapping[str, Any] | None] | None = None,
    db_lookup: Callable[[str], tuple[str | None, str | None]] | None = None,
    hermes_home: str | Path | None = None,
) -> dict[str, Any]:
    """Resolve the Captain route immediately before a turn.

    Sources in order: live WebUI session -> in-memory parent agent -> state.db
    (provider/model only; effort is never invented and stays ``None`` when unknown).
    Never raises for an unavailable source; callers decide whether inheritance is needed.
    """
    sid = (session_id or "").strip()
    sources: dict[str, str] = {}
    errors: list[str] = []

    webui_session: Mapping[str, Any] | None = None
    if sid:
        if session_fetcher is not None:
            try:
                webui_session = session_fetcher(sid)
            except Exception as exc:  # noqa: BLE001
                errors.append(f"webui_session: {exc}")
        else:
            webui_session = fetch_webui_session(sid, webui_base_url, timeout)

    parent_provider = parent_model = parent_effort = None
    if parent_agent is not None:
        parent_provider = _clean(
            getattr(parent_agent, "provider", None)
            or getattr(parent_agent, "api_provider", None)
        )
        parent_model = _clean(getattr(parent_agent, "model", None))
        parent_effort = _clean(getattr(parent_agent, "reasoning_effort", None))

    db_provider = db_model = None
    if not (webui_session and _get(webui_session, "model", "model_id")):
        try:
            if db_lookup is not None:
                pair = db_lookup(sid) if sid else (None, None)
            else:
                pair = lookup_session_model_from_db(sid, hermes_home)
            if isinstance(pair, (tuple, list)) and len(pair) >= 2:
                db_provider, db_model = _clean(pair[0]), _clean(pair[1])
        except Exception as exc:  # noqa: BLE001
            errors.append(f"state_db: {exc}")

    w_provider = _clean(_get(webui_session, "model_provider", "modelProvider", "provider", "billing_provider"))
    w_model = _clean(_get(webui_session, "model", "model_id"))
    w_effort = _clean(_get(webui_session, "reasoning_effort", "reasoningEffort", "effort"))

    provider, sources["provider"] = _first(
        ("webui_session", w_provider), ("parent_agent", parent_provider), ("state_db", db_provider)
    )
    model, sources["model"] = _first(
        ("webui_session", w_model), ("parent_agent", parent_model), ("state_db", db_model)
    )
    effort, sources["reasoningEffort"] = _first(
        ("webui_session", w_effort), ("parent_agent", parent_effort)
    )

    distinct = {s for s in sources.values() if s}
    resolved = bool(provider and model)
    if not resolved:
        source = "unresolved"
    elif len(distinct) == 1:
        source = next(iter(distinct))
    else:
        source = "mixed"
    missing = [field for field in ("provider", "model") if not sources.get(field)]
    return {
        "provider": provider,
        "model": model,
        "reasoningEffort": effort,
        "source": source,
        "sources": sources,
        "sessionId": sid or None,
        "resolvedAt": now_iso(),
        "resolved": resolved,
        "missing": missing,
        "errors": errors,
    }


def require_captain_route(route: Mapping[str, Any] | None, *, needed_for: str = "member route") -> dict[str, Any]:
    route = dict(route or {})
    if not (route.get("provider") and route.get("model")):
        raise RoleResolutionError(
            "captain_route_unresolved",
            f"captain_route_unresolved: cannot resolve Captain session route needed for {needed_for}",
            {"sessionId": route.get("sessionId"), "missing": route.get("missing") or ["provider", "model"]},
        )
    return route


# -------------------------------------------------------------- live catalogs


import threading as _threading
import time as _time

_LIVE_CATALOG_CACHE_LOCK = _threading.Lock()
_LIVE_MODELS_CACHE: dict[tuple[str, int], tuple[float, dict[str, Any]]] = {}
_LIVE_SKILLS_CACHE: dict[tuple[str, int], tuple[float, dict[str, Any]]] = {}
_LIVE_CATALOG_CACHE_TTL = 30.0


def clear_live_catalog_caches() -> None:
    with _LIVE_CATALOG_CACHE_LOCK:
        _LIVE_MODELS_CACHE.clear()
        _LIVE_SKILLS_CACHE.clear()


def fetch_live_models(
    base_url: str | None = None,
    timeout: float = 10.0,
    *,
    force_refresh: bool = False,
) -> dict[str, Any]:
    base = (base_url or os.environ.get("HERMES_WEBUI_URL") or DEFAULT_WEBUI_URL).rstrip("/")
    cache_key = (base, id(urllib.request.urlopen))
    now = _time.monotonic()
    if not force_refresh:
        with _LIVE_CATALOG_CACHE_LOCK:
            cached = _LIVE_MODELS_CACHE.get(cache_key)
            if cached is not None and (now - cached[0]) < _LIVE_CATALOG_CACHE_TTL:
                return cached[1]
    req = urllib.request.Request(
        f"{base}/api/models?freshness=session_visit&include_hidden=1", method="GET"
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            payload = json.loads(resp.read().decode("utf-8", errors="replace"))
    except Exception as exc:  # noqa: BLE001
        raise RoleResolutionError(
            "catalog_unavailable", f"cannot load live model catalog: {exc}"
        ) from exc
    if not isinstance(payload, dict):
        raise RoleResolutionError("catalog_unavailable", "model catalog response is not an object")
    with _LIVE_CATALOG_CACHE_LOCK:
        _LIVE_MODELS_CACHE[cache_key] = (_time.monotonic(), payload)
    return payload


def fetch_live_skills(
    base_url: str | None = None,
    timeout: float = 10.0,
    *,
    force_refresh: bool = False,
) -> dict[str, Any]:
    base = (base_url or os.environ.get("HERMES_WEBUI_URL") or DEFAULT_WEBUI_URL).rstrip("/")
    cache_key = (base, id(urllib.request.urlopen))
    now = _time.monotonic()
    if not force_refresh:
        with _LIVE_CATALOG_CACHE_LOCK:
            cached = _LIVE_SKILLS_CACHE.get(cache_key)
            if cached is not None and (now - cached[0]) < _LIVE_CATALOG_CACHE_TTL:
                return cached[1]
    req = urllib.request.Request(f"{base}/api/skills", method="GET")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            payload = json.loads(resp.read().decode("utf-8", errors="replace"))
    except Exception as exc:  # noqa: BLE001
        raise RoleResolutionError(
            "skills_catalog_unavailable", f"cannot load live skills catalog: {exc}"
        ) from exc
    if not isinstance(payload, (dict, list)):
        raise RoleResolutionError("skills_catalog_unavailable", "skills catalog response is invalid")
    result = payload if isinstance(payload, dict) else {"skills": payload}
    with _LIVE_CATALOG_CACHE_LOCK:
        _LIVE_SKILLS_CACHE[cache_key] = (_time.monotonic(), result)
    return result


# ------------------------------------------------------------------ profiles


def profile_id_for_home(
    profile_home: str | Path | None,
    hermes_home: str | Path | None = None,
) -> str | None:
    """Map a resolved profile home to the daemon `profile` query value."""
    if not profile_home:
        return None
    home = Path(hermes_home or os.environ.get("HERMES_HOME") or os.path.expanduser("~/.hermes"))
    target = Path(profile_home)
    try:
        resolved_target = target.resolve()
        resolved_home = home.resolve()
    except OSError:
        resolved_target, resolved_home = target, home
    if resolved_target == resolved_home:
        return "default"
    try:
        rel = resolved_target.relative_to(resolved_home / "profiles")
    except ValueError:
        return None
    if len(rel.parts) == 1 and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}", rel.parts[0]):
        return rel.parts[0]
    return None


def role_template_error_from_response(payload: Mapping[str, Any], role_id: str) -> RoleResolutionError:
    err = payload.get("error")
    if isinstance(err, Mapping):
        code = str(err.get("code") or "role_template_error")
        message = str(err.get("message") or code)
    else:
        code, message = "role_template_error", str(err or "role template store error")
    if code == "roles_store_unreadable":
        return RoleResolutionError("roles_store_unavailable", message, {"roleTemplateId": role_id})
    if code == "profile_not_found":
        return RoleResolutionError("profile_not_found", message, {"profile": payload.get("profile")})
    if code == "role_not_found":
        return RoleResolutionError(
            "role_template_not_found", f"role_template_not_found: {role_id}", {"roleTemplateId": role_id}
        )
    return RoleResolutionError(code, message, {"roleTemplateId": role_id})


def resolve_team_template(
    client: Any,
    team_template_id: str,
    *,
    profile: str | None = None,
) -> dict[str, Any]:
    """Resolve a saved team template fail-closed against /api/v1/team-templates and /api/v1/roles."""
    tid = _clean(team_template_id)
    if not tid:
        raise RoleResolutionError(
            "invalid_team_template_id",
            "teamTemplateId must be a non-empty string",
        )
    tt_res = client.list_team_templates(profile=profile)
    if not isinstance(tt_res, Mapping) or tt_res.get("ok") is False:
        raise RoleResolutionError(
            str((tt_res or {}).get("code") or "team_templates_unavailable"),
            str((tt_res or {}).get("error") or "failed to fetch /api/v1/team-templates"),
        )
    templates = tt_res.get("teamTemplates") or []
    tpl = next((t for t in templates if isinstance(t, Mapping) and t.get("id") == tid), None)
    if tpl is None:
        raise RoleResolutionError(
            "team_template_not_found",
            f"team template '{tid}' not found in /api/v1/team-templates",
        )
    roles_res = client.list_roles(profile=profile)
    if not isinstance(roles_res, Mapping) or roles_res.get("ok") is False:
        raise RoleResolutionError(
            str((roles_res or {}).get("code") or "roles_unavailable"),
            str((roles_res or {}).get("error") or "failed to fetch /api/v1/roles"),
        )
    roles_by_id = {
        str(r.get("id")): r
        for r in (roles_res.get("roles") or [])
        if isinstance(r, Mapping) and r.get("id") and r.get("enabled", True) is not False
    }
    role_ids = list(tpl.get("roleTemplateIds") or [])
    if not role_ids:
        raise RoleResolutionError(
            "empty_team_template",
            f"team template '{tid}' has no roleTemplateIds",
        )
    missing = [rid for rid in role_ids if rid not in roles_by_id]
    if missing:
        raise RoleResolutionError(
            "role_template_not_found",
            f"team template '{tid}' references missing or disabled roles: {missing}",
            details={"teamTemplateId": tid, "missingIds": missing},
        )
    resolved_roles = [roles_by_id[rid] for rid in role_ids]
    members = [
        {
            "name": str(r["id"]),
            "role": str(r.get("baseRole") or "worker"),
            "roleTemplateId": str(r["id"]),
        }
        for r in resolved_roles
    ]
    return {"teamTemplate": dict(tpl), "roles": resolved_roles, "members": members}
