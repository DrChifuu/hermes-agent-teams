"""Bridge between Rust hermes-teamsd EngineDirectives and native Hermes subagents."""

from __future__ import annotations

import contextlib
import inspect
import json
import logging
import os
import queue
import sqlite3
import sys
import threading
import time
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

from . import roles as role_engine
from .bridge_state import BridgeState
from .client import StreamConnectionError, StreamUnsupportedError, TeamsDaemonClient
from .prompts import MEMBER_INSTRUCTIONS

_log = logging.getLogger(__name__)

_CAPTAIN_PROFILE_HOME_ATTR = "_agent_teams_profile_home"

# Hermes hard-rejects prompts above this size with an opaque provider error; the bridge
# pre-checks so the task stays `Pending` with a visible `spawn_error` (CONTRATO §7/P1-4).
_MAX_GOAL_PROMPT_CHARS = int(os.environ.get("HERMES_TEAMS_MAX_PROMPT_CHARS", "16000"))

_TERMINAL_STATES = {"SUCCEEDED", "FAILED", "CANCELLED", "INTERRUPTED", "COMPLETED", "ERROR"}


def _detect_host_runtime() -> str:
    """Detect which Hermes host process owns this plugin instance (webui / gateway / cli)."""
    explicit = (os.environ.get("HERMES_TEAMS_HOST_ID") or "").strip().lower()
    if explicit:
        return explicit
    if (
        os.environ.get("HERMES_WEBUI_PORT")
        or os.environ.get("HERMES_WEBUI_HOST")
        or "api.chat" in sys.modules
        or "api.profiles" in sys.modules
    ):
        return "webui"
    if (
        os.environ.get("HERMES_SUPERVISED_CHILD")
        or "gateway.run" in sys.modules
        or "gateway" in sys.argv[1:3]
    ):
        return "gateway"
    return "cli"


def _active_profile_home() -> str | None:
    try:
        from hermes_constants import get_hermes_home

        val = str(get_hermes_home() or "").strip()
        if val:
            return val
    except Exception:  # noqa: BLE001
        pass
    env_home = (os.environ.get("HERMES_HOME") or "").strip()
    return env_home or None


def _stamp_agent_profile_home(agent: Any, home: str | None = None) -> str | None:
    resolved = (home or _active_profile_home() or "").strip()
    if resolved and agent is not None:
        try:
            setattr(agent, _CAPTAIN_PROFILE_HOME_ATTR, resolved)
        except Exception:  # noqa: BLE001
            pass
    return resolved or None


def _multiplex_active() -> bool:
    try:
        from agent.secret_scope import is_multiplex_active

        return bool(is_multiplex_active())
    except Exception:  # noqa: BLE001
        return False


def _served_profile_homes() -> list[str]:
    try:
        from hermes_cli.profiles import profiles_to_serve  # type: ignore[import-not-found]

        homes: list[str] = []
        for _name, home in profiles_to_serve(True) or []:
            s = str(home).strip()
            if s and s not in homes:
                homes.append(s)
        return homes
    except Exception:  # noqa: BLE001
        pass
    cur = _active_profile_home()
    return [cur] if cur else []


def _session_owner_home(session_id: str) -> str | None:
    sid = (session_id or "").strip()
    if not sid:
        return None
    matches: list[str] = []
    for home in _served_profile_homes():
        home_str = str(home)
        root = Path(home_str)
        found = False
        db_path = root / "state.db"
        if db_path.is_file():
            try:
                conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=0.5)
                try:
                    row = conn.execute(
                        "SELECT 1 FROM sessions WHERE id = ? LIMIT 1", (sid,)
                    ).fetchone()
                    if row is not None:
                        found = True
                finally:
                    conn.close()
            except Exception:  # noqa: BLE001
                pass
        if not found:
            sess_json = root / "webui" / "sessions" / f"{sid}.json"
            if sess_json.is_file():
                found = True
        if found:
            matches.append(home_str)
    # Fail-closed if 0 or >1 profiles claim this session.
    return matches[0] if len(matches) == 1 else None


@contextlib.contextmanager
def _captain_profile_scope(home: str | None):
    bind_fn = None
    if home and _multiplex_active():
        try:
            from agent.runtime_scope import bind_profile_scope

            bind_fn = bind_profile_scope
        except Exception as exc:  # noqa: BLE001
            _log.warning("bind_profile_scope import failed: %s", exc)
    if bind_fn is not None and home:
        with bind_fn(home):
            yield
    else:
        yield


@contextlib.contextmanager
def _maybe_bind_parent(parent: Any):
    """Unconditionally bind the root Captain `parent` for the duration of a subagent lifecycle call.

    Must NOT skip binding when called from inside a delegated `leaf` child turn — otherwise Hermes
    would treat the leaf child as the parent and refuse to spawn the next teammate.
    """
    if parent is None:
        yield
        return
    try:
        from agent.subagent_lifecycle import bind_subagent_parent
    except Exception:  # noqa: BLE001
        yield
        return

    with bind_subagent_parent(parent):
        yield


@contextlib.contextmanager
def _override_parent_reasoning(parent: Any, reasoning_effort: str | None):
    """Temporarily override `parent.reasoning_config` during synchronous `lifecycle.launch(req)`.

    Hermes's `SubagentLaunchRequest` does not expose a `reasoning_effort` field; `_child_reasoning`
    reads `parent.reasoning_config` while building the child `AIAgent` synchronously on the calling
    thread before submitting to the executor. Restoring immediately in `finally` keeps the Captain's
    own reasoning effort untouched while giving each teammate its chosen effort level.
    """
    effort = (reasoning_effort or "").strip() if isinstance(reasoning_effort, str) else ""
    if parent is None or not effort:
        yield
        return
    try:
        from hermes_constants import parse_reasoning_effort

        parsed = parse_reasoning_effort(effort)
    except Exception:  # noqa: BLE001
        parsed = None
    if parsed is None:
        yield
        return

    sentinel = object()
    prev = getattr(parent, "reasoning_config", sentinel)
    try:
        setattr(parent, "reasoning_config", parsed)
        yield
    finally:
        try:
            if prev is sentinel:
                delattr(parent, "reasoning_config")
            else:
                setattr(parent, "reasoning_config", prev)
        except Exception:  # noqa: BLE001
            pass


_FALLBACK_PARENT_TOOLSETS: tuple[str, ...] = (
    "terminal",
    "file",
    "web",
    "skills",
    "vision",
    "code_execution",
    "agent_teams",
)

_MEMBER_REQUIRED_TOOLS: tuple[str, ...] = (
    "agent_teams_claim_task",
    "agent_teams_update_task",
    "agent_teams_send_message",
    "agent_teams_status",
)


def _ensure_parent_has_agent_teams(parent: Any) -> None:
    """Guarantee that Hermes's `_resolve_child_toolsets(parent, ...)` inherits `agent_teams`.

    When `AIAgent` is created with default `enabled_toolsets=None` (e.g. fallback parent after
    a server restart), its `valid_tool_names` omits plugin toolsets unless explicitly present,
    causing child subagents to fail with `'agent_teams_update_task' is not available`.
    """
    if parent is None:
        return
    try:
        enabled = getattr(parent, "enabled_toolsets", None)
        if enabled is not None:
            if isinstance(enabled, list):
                if "agent_teams" not in enabled:
                    enabled.append("agent_teams")
            elif isinstance(enabled, (tuple, set)):
                if "agent_teams" not in enabled:
                    setattr(parent, "enabled_toolsets", list(enabled) + ["agent_teams"])
        else:
            valid = getattr(parent, "valid_tool_names", None)
            if isinstance(valid, list):
                for tname in _MEMBER_REQUIRED_TOOLS:
                    if tname not in valid:
                        valid.append(tname)
            elif isinstance(valid, set):
                valid.update(_MEMBER_REQUIRED_TOOLS)
    except Exception as exc:  # noqa: BLE001
        _log.debug("Could not augment parent agent toolsets: %s", exc)


def _summarize_tool_args(tool_name: str, args: Any) -> str:
    if not isinstance(args, dict) or not args:
        return ""
    for key in ("command", "path", "file_path", "target", "query", "url", "taskId", "task_id", "to", "skill"):
        val = args.get(key)
        if isinstance(val, str) and val.strip():
            clean = " ".join(val.strip().split())
            return clean[:160]
    parts = []
    for k, v in list(args.items())[:3]:
        if isinstance(v, (str, int, float, bool)):
            parts.append(f"{k}={str(v)[:60]}")
    return ", ".join(parts)[:160]


def _build_fallback_parent_agent(captain_session_id: str, workspace: str) -> Any | None:
    """Build a headless fallback parent AIAgent when no active Captain session is in memory.

    Guarantees subagent spawning never fails with 'No active Hermes parent session is available'
    after a WebUI idle eviction, page reload, or server restart.
    """
    sid = captain_session_id or "hermes-agent-teams-captain"
    db_provider: str | None = None
    db_model: str | None = None
    try:
        from . import _lookup_session_model_from_db

        db_provider, db_model = _lookup_session_model_from_db(sid)
    except Exception:  # noqa: BLE001
        pass
    if db_model and db_model.startswith("@") and ":" in db_model:
        db_model = db_model.split(":", 1)[1]
    try:
        from run_agent import AIAgent

        kwargs: dict[str, Any] = {
            "session_id": sid,
            "quiet_mode": True,
            "enabled_toolsets": list(_FALLBACK_PARENT_TOOLSETS),
        }
        try:
            sig = inspect.signature(AIAgent.__init__)
            if db_model and "model" in sig.parameters:
                kwargs["model"] = db_model
            if db_provider and "provider" in sig.parameters:
                kwargs["provider"] = db_provider
        except Exception:  # noqa: BLE001
            pass
        agent = AIAgent(**kwargs)
        if db_model and not getattr(agent, "model", None):
            setattr(agent, "model", db_model)
        if db_provider and not getattr(agent, "provider", None):
            setattr(agent, "provider", db_provider)
        _ensure_parent_has_agent_teams(agent)
        _stamp_agent_profile_home(agent)
        if workspace:
            setattr(agent, "_working_directory", workspace)
        return agent
    except Exception as exc:  # noqa: BLE001
        _log.warning("Fallback AIAgent(default) failed (%s); trying minimal config", exc)

    try:
        from types import SimpleNamespace

        stub = SimpleNamespace(
            session_id=sid,
            _delegate_depth=0,
            enabled_toolsets=list(_FALLBACK_PARENT_TOOLSETS),
            valid_tool_names=None,
            _working_directory=workspace or os.getcwd(),
            reasoning_config=None,
            quiet_mode=True,
            model=db_model,
            provider=db_provider,
            api_provider=db_provider,
            api_key=None,
            base_url=None,
        )
        _ensure_parent_has_agent_teams(stub)
        _stamp_agent_profile_home(stub)
        return stub
    except Exception as exc:  # noqa: BLE001
        _log.warning("Fallback parent stub creation failed: %s", exc)
        return None


_BOOT_SYNC_LOCK = threading.Lock()
_PROCESS_BOOT_SYNCED = False


class SubagentBridge:
    """Executes Rust core directives against native Hermes `ctx.subagent_lifecycle` and `delegate_task`."""

    # How long an `inflight` journal row is trusted before a later poller may retake it
    # (process died mid-effect). Overridable per instance for tests (t21/LEASE).
    DIRECTIVE_LEASE_SECS: float = 300.0

    # Durable reconciliation outcomes for an expired lease (t23/LEASE). Repeating a turn is
    # only safe when the daemon answered coherently and proved the bind never landed.
    EVIDENCE_APPLIED = "applied"  # bind/turn persisted: settle + ACK, never repeat
    EVIDENCE_MISSING = "missing"  # coherent answer, no bind for this execution: safe retake
    EVIDENCE_SUPERSEDED = "superseded"  # newer run/attempt owns it: settle + ACK, no repeat
    EVIDENCE_UNKNOWN = "unknown"  # query failed/ambiguous: neither ACK nor repeat

    def __init__(
        self,
        ctx: Any,
        client: TeamsDaemonClient,
        *,
        host_kind: str | None = None,
        state: BridgeState | None = None,
        state_path: str | Path | None = None,
        model_catalog_provider: Any = None,
        skills_catalog_provider: Any = None,
        role_provider: Any = None,
        policy_provider: Any = None,
        captain_route_provider: Any = None,
        webui_base_url: str | None = None,
    ) -> None:
        self.ctx = ctx
        self.client = client
        self.host_kind: str = (host_kind or _detect_host_runtime()).strip() or "cli"
        # Role engine (PLAN.md r2) injection points for tests / custom hosts.
        self._model_catalog_provider = model_catalog_provider
        self._skills_catalog_provider = skills_catalog_provider
        self._role_provider = role_provider
        self._policy_provider = policy_provider
        self._captain_route_provider = captain_route_provider
        self._webui_base_url = webui_base_url
        # team\0member -> effective resolved route metadata (audit / panel origin).
        self._effective_routes: dict[str, dict[str, Any]] = {}
        # Durable FIFO inbox + ACK/dedup journal + persisted tool policies.
        self._state: BridgeState = state or BridgeState(state_path)
        self._watchdog_pending: dict[str, str] = {}
        self._handles: dict[str, Any] = {}  # subagent_id -> SubagentHandle
        # subagent_id -> (team_id, member_name, workspace, tool_filter, captain_session_id)
        self._member_lookup: dict[str, tuple[str, str, str, dict[str, Any] | None, str]] = {}
        # subagent_id -> {"task_id","attempt_id","run_id"}: execution identity for callbacks.
        self._member_runs: dict[str, dict[str, str]] = {}
        # "team\x00member" -> RLock: one live writer per (team, member).
        self._member_locks: dict[str, threading.RLock] = {}
        self._member_locks_guard = threading.Lock()
        # child_session_id -> subagent_id (populated by subagent_start hook)
        self._session_to_subagent: dict[str, str] = {}
        # Track terminal subagents already reported so we reconcile each handle once.
        self._terminal_reported: set[str] = set()
        # Legacy marker: a steered P2P message replayed as a fresh turn if the turn exits.
        # The durable FIFO itself lives in `self._state`; this only mirrors old semantics.
        self._pending_steers: dict[str, tuple[dict[str, Any], str]] = {}

        self._captain_agents: dict[str, Any] = {}  # captain_session_id -> AIAgent
        self._captain_homes: dict[str, str] = {}  # captain_session_id -> profile_home
        self._last_captain_agent: Any = None
        self._lock = threading.Lock()
        self._launch_lock = threading.Lock()
        self._stop_event = threading.Event()
        self._poller: threading.Thread | None = None
        self._reconciler: threading.Thread | None = None
        self._stream_unsupported: bool = False
        self._activity_queue: queue.Queue[dict[str, Any]] = queue.Queue(maxsize=256)
        self._activity_worker: threading.Thread | None = None
        # Watchdog & lifecycle hygiene
        self._handle_times: dict[str, tuple[float, float]] = {}  # sid -> (started_mono, last_activity_mono)
        self._active_tool_calls: dict[str, int] = {}  # sid -> count of in-flight tool executions
        self._status_errors: dict[str, int] = {}
        self._boot_synced: bool = False
        self._recovery_due = 0.0
        self._terminal_pending: dict[str, str] = {}
        self._boot_sync_attempts: int = 0
        # t28/RECOVERY: the daemon restarting must trigger a fresh inventory even when this
        # process never restarted. `instanceId` changes on every daemon boot.
        self._daemon_instance: str = ""
        self._last_generation_check: float = 0.0
        self._recovery_syncs: int = 0
        self._inventory_lock = threading.Lock()
        # Journal row of the directive currently being applied (thread-local, t28/LEASE):
        # handlers record launch progress without widening `execute_directives`' signature,
        # so test doubles and older overrides keep working.
        self._journal_ctx = threading.local()
        self._poller_active: bool = False
        # t49/RETRY: a failed effect is never ACKed, but waiting for the daemon's lease to
        # lapse or for an operator `/recover` stalled convergence (t49 RECOVER-FALSE-SUCCESS).
        # The bridge re-drives its own failed batches on the reconcile tick, through the
        # journal claim (so a child launched before the failure is adopted, never duplicated).
        self._retry_pending: dict[str, dict[str, Any]] = {}
        self._retry_due: dict[str, float] = {}
        self._retry_attempts: dict[str, int] = {}
        self.RETRY_MAX_ATTEMPTS = 8
        self.RETRY_BASE_SECS = 0.25
        self.RETRY_MAX_SECS = 5.0
        self._executor = ThreadPoolExecutor(max_workers=2, thread_name_prefix="hat-directive")

    def touch_activity(self, subagent_id: str, *, tool_delta: int = 0) -> None:
        """Record live subagent activity so the inactivity watchdog never kills busy workers."""
        sid = (subagent_id or "").strip()
        if not sid:
            return
        now_mono = time.monotonic()
        with self._lock:
            started, _last = self._handle_times.get(sid, (now_mono, now_mono))
            self._handle_times[sid] = (started, now_mono)
            if tool_delta:
                cur = self._active_tool_calls.get(sid, 0) + tool_delta
                if cur <= 0:
                    self._active_tool_calls.pop(sid, None)
                else:
                    self._active_tool_calls[sid] = cur

    def register_child_session(self, child_session_id: str, child_subagent_id: str) -> None:
        csid = (child_session_id or "").strip()
        sub_id = (child_subagent_id or "").strip()
        if not csid or not sub_id:
            return
        with self._lock:
            self._session_to_subagent[csid] = sub_id
            if len(self._session_to_subagent) > 256:
                retired = [key for key, sid in self._session_to_subagent.items()
                           if sid not in self._handles and key != csid]
                for key in retired[:-255]:
                    self._session_to_subagent.pop(key, None)
        self.touch_activity(sub_id)

    def lookup_member_by_ids(
        self, *, subagent_id: str = "", session_id: str = "", task_id: str = ""
    ) -> tuple[str, str, str, str, dict[str, Any] | None] | None:
        """Return `(team_id, member_name, workspace, subagent_id, tool_filter)` if tracked."""
        with self._lock:
            candidates = [subagent_id.strip(), task_id.strip()]
            csid = session_id.strip()
            if csid and csid in self._session_to_subagent:
                candidates.append(self._session_to_subagent[csid])
            for cand in candidates:
                if cand and cand in self._member_lookup:
                    team_id, mname, ws, tfilter, _cs = self._member_lookup[cand]
                    return (team_id, mname, ws, cand, tfilter)
        return None

    # --------------------------------------------------------------- delivery core
    @staticmethod
    def _delivery_of(directive: dict[str, Any]) -> str:
        """`delivery` is explicit; absent/unknown means `mail` (never a new turn)."""
        raw = directive.get("delivery")
        if isinstance(raw, str) and raw.strip().lower() == "assign":
            return "assign"
        return "mail"

    @staticmethod
    def _identity_of(directive: dict[str, Any]) -> dict[str, str]:
        """Execution identity used by `bind`/callbacks (CONTRATO §1/§3)."""
        run_id = str(directive.get("run_id") or directive.get("runId") or "").strip()
        task_id = str(directive.get("task_id") or directive.get("taskId") or "").strip()
        attempt_id = str(directive.get("attempt_id") or directive.get("attemptId") or "").strip()
        captain = str(
            directive.get("captain_session_id") or directive.get("captainSessionId") or ""
        ).strip()
        directive_id = str(
            directive.get("directive_id") or directive.get("directiveId") or ""
        ).strip()
        identity: dict[str, str] = {}
        if run_id:
            identity["run_id"] = run_id
        if task_id:
            identity["task_id"] = task_id
        if attempt_id:
            identity["attempt_id"] = attempt_id
        # The order that produced this turn: the daemon persists it as durable bind evidence
        # and fences replays per directive (t24/B1, t28/B1). A task-less spawn has no run id
        # but still carries the order it answers.
        if directive_id:
            identity["directive_id"] = directive_id
        # CAS token for a new turn of a live member (t28/B1): the daemon only rotates the
        # SID when the callback proves it observed the previous one.
        kind = str(directive.get("kind") or "").strip()
        if kind == "wake_member":
            previous = str(directive.get("subagent_id") or directive.get("subagentId") or "").strip()
            if previous:
                identity["previous_subagent_id"] = previous
        # Bundle captainSessionId only with a real run identity: legacy callbacks keep
        # their historical wire shape (RT-08 compatibility).
        if captain and (run_id or directive_id):
            identity["captain_session_id"] = captain
        return identity

    def _member_key(self, team_id: str, member_name: str) -> str:
        return f"{team_id or ''}\x00{member_name or ''}"

    def _lock_for_member(self, team_id: str, member_name: str) -> threading.RLock:
        """One writer per (team, member): steer/cancel/launch decisions are atomic."""
        key = self._member_key(team_id, member_name)
        with self._member_locks_guard:
            lock = self._member_locks.get(key)
            if lock is None:
                lock = threading.RLock()
                self._member_locks[key] = lock
            return lock

    def _member_ref(self, directive: dict[str, Any], subagent_id: str) -> tuple[str, str, str]:
        """Resolve `(team_id, member_name, workspace)` for the durable inbox."""
        team_id = str(directive.get("team_id") or directive.get("teamId") or "")
        member_name = str(directive.get("member_name") or directive.get("memberName") or "")
        workspace = str(directive.get("_workspace") or "")
        if subagent_id:
            with self._lock:
                meta = self._member_lookup.get(subagent_id)
            if meta:
                team_id = team_id or meta[0]
                member_name = member_name or meta[1]
                workspace = workspace or meta[2]
        if not member_name:
            member_name = subagent_id
        return team_id, member_name, workspace

    def pending_mail_for(self, subagent_id: str) -> list[dict[str, Any]]:
        """Pending FIFO entries for the member owning `subagent_id` (test/telemetry hook)."""
        with self._lock:
            meta = self._member_lookup.get(subagent_id)
        if meta:
            return self._state.pending_mail(meta[0], meta[1])
        return self._state.pending_mail("", subagent_id)

    def _enqueue_mail(
        self,
        directive: dict[str, Any],
        *,
        workspace: str,
        subagent_id: str,
    ) -> int:
        team_id, member_name, ws = self._member_ref(directive, subagent_id)
        payload = dict(directive)
        payload.pop("_workspace", None)
        return self._state.enqueue_mail(team_id, member_name, workspace or ws, payload)

    def _notify_delivery_error(
        self,
        *,
        team_id: str,
        member_name: str,
        workspace: str,
        subagent_id: str,
        error: str,
        detail: str = "",
    ) -> None:
        """Explicit error to the sender; never a silent drop nor an implicit launch."""
        summary = f"{error}: {detail}" if detail else error
        _log.warning("P2P delivery to %s/%s failed: %s", team_id, member_name, summary)
        try:
            self.client.report_activity(
                team_id=team_id,
                member=member_name or subagent_id or "unknown",
                workspace=workspace,
                subagent_id=subagent_id or None,
                kind="error",
                summary=summary[:400],
                status="error",
                error=error[:400],
            )
        except Exception:  # noqa: BLE001
            pass

    def _resolve_tool_filter(
        self,
        raw: Any,
        team_id: str,
        member_name: str,
        role: str = "",
    ) -> tuple[dict[str, Any] | None, str | None]:
        """Fail-closed tool policy resolution (CONTRATO §4).

        Absent policy on a member with no persisted history = "inherit" (legacy, unchanged).
        A declared-but-unparseable policy, or a corrupt persisted one, blocks the launch.
        """
        if raw is None or raw == "":
            try:
                stored = self._state.load_policy(team_id, member_name)
            except Exception as exc:  # noqa: BLE001
                return None, f"tool_policy_unreadable: {exc}"
            if stored is not None:
                return stored, None
            return None, None
        if not isinstance(raw, dict):
            return None, f"tool_policy_unresolvable: expected object, got {type(raw).__name__}"
        allow = raw.get("allow")
        deny = raw.get("deny")
        if allow is not None and not (
            isinstance(allow, list) and all(isinstance(x, str) for x in allow)
        ):
            return None, "tool_policy_invalid: allow must be a list of tool names"
        if deny is not None and not (
            isinstance(deny, list) and all(isinstance(x, str) for x in deny)
        ):
            return None, "tool_policy_invalid: deny must be a list of tool names"
        policy: dict[str, Any] = {"allow": list(allow or []), "deny": list(deny or [])}
        if raw.get("closed") is True or (not policy["allow"] and not policy["deny"]):
            # A declared-empty policy means "nothing writable", never "everything allowed".
            policy["closed"] = True
        try:
            self._state.save_policy(team_id, member_name, policy)
        except Exception as exc:  # noqa: BLE001
            return None, f"tool_policy_unreadable: {exc}"
        return policy, None

    # --------------------------------------------------- role engine (PLAN r2)

    def effective_route(self, team_id: str, member_name: str) -> dict[str, Any] | None:
        """Last effective route resolved for a member (audit/test hook)."""
        return self._effective_routes.get(f"{team_id or ''}\x00{member_name or ''}")

    def _profile_id_for_session(self, captain_session_id: str) -> str | None:
        home = None
        try:
            home = self.resolve_captain_profile_home(
                captain_session_id, self._peek_parent_agent(captain_session_id)
            )
        except Exception:  # noqa: BLE001
            home = None
        home = home or _active_profile_home()
        if not home:
            return None
        hermes_home = (os.environ.get("HERMES_HOME") or "").strip() or None
        profile_id = role_engine.profile_id_for_home(home, hermes_home)
        if profile_id == "default":
            return None
        return profile_id

    def _fetch_role_template(self, role_id: str, profile_id: str | None) -> dict[str, Any] | None:
        if self._role_provider is not None:
            template = self._role_provider(role_id, profile_id)
            if template is None:
                raise role_engine.RoleResolutionError(
                    "role_template_not_found",
                    f"role_template_not_found: {role_id}",
                    {"roleTemplateId": role_id},
                )
            if not isinstance(template, dict):
                raise role_engine.RoleResolutionError(
                    "role_template_invalid", f"role template '{role_id}' is not an object"
                )
            return template
        res = self.client.get_role(role_id, profile=profile_id)
        if isinstance(res, dict) and res.get("ok") and isinstance(res.get("role"), dict):
            return res["role"]
        payload = res if isinstance(res, dict) else {"error": "role template store unavailable"}
        if payload.get("ok") and isinstance(payload.get("role"), dict):
            return payload["role"]
        # list response without the requested id -> explicit not found
        if isinstance(res, dict) and res.get("ok") and isinstance(res.get("roles"), list):
            raise role_engine.RoleResolutionError(
                "role_template_not_found",
                f"role_template_not_found: {role_id}",
                {"roleTemplateId": role_id},
            )
        if isinstance(res, dict) and res.get("ok") and "role" in res and res["role"] is None:
            raise role_engine.RoleResolutionError(
                "role_template_not_found",
                f"role_template_not_found: {role_id}",
                {"roleTemplateId": role_id},
            )
        raise role_engine.role_template_error_from_response(payload, role_id)

    def _fetch_model_catalog(self) -> Any:
        if self._model_catalog_provider is not None:
            return self._model_catalog_provider()
        return role_engine.fetch_live_models(self._webui_base_url)

    def _fetch_skills_catalog(self) -> Any:
        if self._skills_catalog_provider is not None:
            return self._skills_catalog_provider()
        return role_engine.fetch_live_skills(self._webui_base_url)

    def _fetch_policy_filters(self) -> dict[str, Any]:
        if self._policy_provider is not None:
            return self._policy_provider() or {}
        getter = getattr(self.client, "policy_filters", None)
        if callable(getter):
            try:
                return getter() or {}
            except Exception:  # noqa: BLE001
                return {}
        return {}

    def _resolve_captain_for_turn(self, captain_session_id: str, workspace: str = "") -> dict[str, Any]:
        sid = (captain_session_id or "").strip()
        if self._captain_route_provider is not None:
            try:
                res = self._captain_route_provider(sid)
                if isinstance(res, dict):
                    return res
                return {"resolved": False, "source": "unresolved", "provider": None,
                        "model": None, "reasoningEffort": None, "sessionId": sid or None}
            except Exception as exc:  # noqa: BLE001
                return {"resolved": False, "source": "unresolved", "provider": None,
                        "model": None, "reasoningEffort": None, "sessionId": sid or None,
                        "errors": [str(exc)]}
        parent = None
        if sid:
            try:
                parent = self.get_captain_agent(sid) or self._peek_parent_agent(sid)
            except Exception:  # noqa: BLE001
                parent = None
        if parent is None:
            parent = self._last_captain_agent
        profile_home = None
        try:
            profile_home = self.resolve_captain_profile_home(sid, parent)
        except Exception:  # noqa: BLE001
            profile_home = None
        try:
            return role_engine.resolve_captain_route(
                session_id=sid,
                parent_agent=parent,
                webui_base_url=self._webui_base_url,
                hermes_home=profile_home or _active_profile_home(),
            )
        except Exception as exc:  # noqa: BLE001
            return {"resolved": False, "source": "unresolved", "provider": None,
                    "model": None, "reasoningEffort": None, "sessionId": sid or None,
                    "errors": [str(exc)]}

    def _resolve_dispatch(
        self,
        d: dict[str, Any],
        *,
        team_id: str,
        member_name: str,
        role: str,
        captain_sid: str,
        workspace: str,
    ) -> dict[str, Any]:
        """Resolve prompt > role template > Captain session before a member turn.

        Raises :class:`role_engine.RoleResolutionError` (fail-closed) and never substitutes
        a missing model, skill, template or policy.
        """
        role_template_id = str(
            d.get("role_template_id") or d.get("roleTemplateId") or ""
        ).strip() or None
        raw_prompt_skills = d.get("skills") or []
        if isinstance(raw_prompt_skills, str):
            raw_prompt_skills = [raw_prompt_skills]
        if not isinstance(raw_prompt_skills, list):
            raise role_engine.RoleResolutionError(
                "skills_invalid", "member skills must be a list of skill names"
            )
        raw_flags = d.get("route_explicit") or d.get("routeExplicit")
        if isinstance(raw_flags, dict):
            def _flag(camel: str, snake: str) -> bool:
                if camel in raw_flags:
                    return bool(raw_flags.get(camel))
                if snake in raw_flags:
                    return bool(raw_flags.get(snake))
                return False
            flags = {
                "provider": _flag("provider", "provider"),
                "model": _flag("model", "model"),
                "reasoningEffort": _flag("reasoningEffort", "reasoning_effort"),
                "executionPrompt": _flag("executionPrompt", "execution_prompt"),
            }
        elif isinstance(raw_flags, bool):
            flags = {k: raw_flags for k in ("provider", "model", "reasoningEffort", "executionPrompt")}
        else:
            # Legacy record without provenance: stored fields are explicit overrides.
            flags = {k: True for k in ("provider", "model", "reasoningEffort", "executionPrompt")}

        raw_filter = d.get("tool_filter") or d.get("toolFilter")
        prompt: dict[str, Any] = {
            "provider": d.get("provider") if flags["provider"] else None,
            "model": d.get("model") if flags["model"] else None,
            "reasoningEffort": (
                d.get("reasoning_effort") or d.get("reasoningEffort")
            ) if flags["reasoningEffort"] else None,
            "executionPrompt": (
                d.get("execution_prompt") or d.get("executionPrompt")
            ) if flags["executionPrompt"] else None,
            "skills": raw_prompt_skills,
        }

        profile_id = self._profile_id_for_session(captain_sid)
        role_template: dict[str, Any] | None = None
        if role_template_id:
            role_template = self._fetch_role_template(role_template_id, profile_id)
            if role_template.get("enabled") is False:
                raise role_engine.RoleResolutionError(
                    "role_template_disabled",
                    f"role_template_disabled: {role_template_id}",
                    {"roleTemplateId": role_template_id},
                )
            # Daemon-resolved member filter acts as the prompt/panel policy override.
            prompt["toolPolicy"] = d.get("tool_policy") or d.get("toolPolicy")
            if raw_filter is not None:
                prompt["toolFilter"] = raw_filter

        captain = self._resolve_captain_for_turn(captain_sid, workspace)
        session_route = (
            captain
            if isinstance(captain, dict)
            and (captain.get("provider") or captain.get("model"))
            and captain.get("resolved", True) is not False
            else None
        )
        strict = bool(role_template_id or raw_prompt_skills)
        model_catalog = None
        skills_catalog = None
        policy_filters = None
        if strict:
            model_catalog = self._fetch_model_catalog()
            asked_skills = list(raw_prompt_skills) + list(
                (role_template or {}).get("skills") or []
            )
            if asked_skills:
                skills_catalog = self._fetch_skills_catalog()
            prompt_policy_id = prompt.get("toolPolicy")
            if role_template_id or prompt_policy_id:
                policy_filters = self._fetch_policy_filters()
        else:
            prompt.pop("toolPolicy", None)
            prompt.pop("toolFilter", None)

        try:
            effective = role_engine.resolve_effective_member_route(
                prompt=prompt,
                role_template=role_template,
                role_template_id=role_template_id,
                session_route=session_route,
                model_catalog=model_catalog,
                skills_catalog=skills_catalog,
                policy_filters=policy_filters,
                max_skills=int(os.environ.get("HERMES_TEAMS_MAX_SKILLS", "16")),
                max_prompt_chars=int(
                    os.environ.get(
                        "HERMES_TEAMS_MAX_EXECUTION_PROMPT_CHARS",
                        str(role_engine.DEFAULT_MAX_EXECUTION_PROMPT_CHARS),
                    )
                ),
                strict_catalog=strict,
                require_session_route=bool(role_template_id),
            )
        except role_engine.RoleResolutionError:
            raise

        use_legacy_filter = False
        tool_filter: dict[str, Any] | None = None
        if role_template_id or prompt.get("toolPolicy"):
            raw_effective = effective.get("toolFilter")
            if raw_effective is not None:
                normalized = {
                    "deny": list(raw_effective.get("deny") or []),
                }
                if raw_effective.get("allow") is not None:
                    normalized["allow"] = list(raw_effective.get("allow") or [])
                if raw_effective.get("closed") is True:
                    normalized["closed"] = True
                tool_filter, pol_err = self._resolve_tool_filter(
                    normalized, team_id, member_name, role
                )
                if pol_err:
                    raise role_engine.RoleResolutionError("tool_policy_invalid", pol_err)
        else:
            use_legacy_filter = True

        # Update team's Captain route reference before the turn (member overrides untouched).
        if (
            isinstance(captain, dict)
            and captain.get("provider")
            and captain.get("model")
            and captain_sid
            and team_id
        ):
            updater = getattr(self.client, "update_captain_route", None)
            if callable(updater):
                try:
                    updater(
                        workspace=workspace,
                        team_id=team_id,
                        captain_session_id=captain_sid,
                        provider=str(captain["provider"]),
                        model=str(captain["model"]),
                        reasoning_effort=captain.get("reasoningEffort"),
                    )
                except Exception as exc:  # noqa: BLE001
                    _log.debug("Captain route reference update failed for %s: %s", team_id, exc)

        meta = {
            "provider": effective["provider"],
            "model": effective["model"],
            "reasoningEffort": effective["reasoningEffort"],
            "executionPrompt": effective["executionPrompt"],
            "skillsResolved": effective["skills"],
            "toolPolicy": effective["toolPolicy"],
            "toolPolicyBase": effective["toolPolicyBase"],
            "toolPolicyPrompt": effective["toolPolicyPrompt"],
            "roleTemplateId": effective["roleTemplateId"],
            "templateRevision": effective["templateRevision"],
            "routeSource": effective["routeSource"],
            "fieldSources": effective["fieldSources"],
            "resolvedAt": effective["resolvedAt"],
            "sessionId": effective["sessionId"],
            "captainSource": captain.get("source") if isinstance(captain, dict) else None,
            "captainResolvedAt": captain.get("resolvedAt") if isinstance(captain, dict) else None,
            "profile": profile_id or "default",
        }
        self._effective_routes[f"{team_id or ''}\x00{member_name or ''}"] = meta
        reporter = getattr(self.client, "report_effective_route", None)
        if callable(reporter) and team_id and member_name:
            try:
                reporter(
                    workspace=workspace,
                    team_id=team_id,
                    member_name=member_name,
                    effective_route=meta,
                    captain_session_id=captain_sid or None,
                )
            except Exception as exc:  # noqa: BLE001
                _log.debug("Effective route report failed for %s/%s: %s", team_id, member_name, exc)
        _log.info(
            "Resolved member route %s/%s: %s/%s effort=%s source=%s template=%s",
            team_id,
            member_name,
            meta["provider"],
            meta["model"],
            meta["reasoningEffort"],
            meta["routeSource"],
            meta["roleTemplateId"],
        )
        return {
            "provider": effective["provider"],
            "model": effective["model"],
            "reasoning_effort": effective["reasoningEffort"],
            "execution_prompt": effective["executionPrompt"],
            "skills": list(effective["skills"] or []),
            "tool_filter": tool_filter,
            "use_legacy_filter": use_legacy_filter,
            "effective": meta,
        }

    def _await_terminal(self, lifecycle: Any, handle: Any, *, timeout: float | None = None) -> bool:
        """Bounded wait for the previous turn to reach a terminal state before relaunching."""
        status = getattr(lifecycle, "status", None)
        if not callable(status):
            return False
        if timeout is None:
            try:
                timeout = float(os.environ.get("HERMES_TEAMS_TERMINAL_WAIT_SECS", "5"))
            except ValueError:
                timeout = 5.0
        deadline = time.monotonic() + max(0.0, timeout)
        while True:
            try:
                st = status(handle)
            except Exception:  # noqa: BLE001
                return False
            name = ""
            raw = getattr(st, "state", None)
            value = getattr(raw, "value", raw)
            if isinstance(value, str):
                name = value.strip().upper()
            if name in _TERMINAL_STATES:
                return True
            if not name:
                # Unknown/stubbed lifecycle API: do not block the launch forever.
                return False
            if time.monotonic() >= deadline:
                return False
            time.sleep(0.05)

    # ------------------------------------------------------------ ACK / dedup core
    @staticmethod
    def _dedup_key(item: dict[str, Any], batch: list[dict[str, Any]]) -> str | None:
        for directive in batch:
            did = directive.get("directive_id") or directive.get("directiveId")
            if isinstance(did, str) and did.strip():
                return f"did:{did.strip()}"
        item_did = item.get("directiveId") or item.get("directive_id")
        if isinstance(item_did, str) and item_did.strip():
            return f"did:{item_did.strip()}"
        item_id = item.get("id")
        if item_id is not None:
            return f"id:{int(item_id)}"
        return None

    def _ack_item(self, item_id: Any) -> bool:
        if item_id is None:
            return True
        try:
            reply = self.client.ack_directives([int(item_id)])
            if not isinstance(reply, dict) or reply.get('ok') is not True:
                raise RuntimeError('daemon did not confirm durable ACK')
            # `ok` only means the request was understood: the daemon drains an item when it can
            # prove the effect was delivered. `acked == 0` therefore means the queue still holds
            # it (t43/ACK-RESTART) and reporting success here would strand it forever.
            if int(reply.get('acked') or 0) < 1:
                raise RuntimeError('daemon did not drain the acknowledged directive')
            return True
        except Exception as exc:  # noqa: BLE001
            # Lost/uncertain ACK: redelivery is harmless because the journal claimed the
            # effect before running it (no double execution).
            _log.warning("Directive ACK failed for id=%s (deduplicated on redelivery): %s", item_id, exc)
            return False

    # ------------------------------------------------------------ automatic retry (t49)
    def _schedule_directive_retry(
        self, key: str, item_id: Any, batch: list[dict[str, Any]], workspace: str
    ) -> None:
        """Keep a failed-but-unsettled effect in this process's own retry queue (t49)."""
        if not key:
            return
        with self._lock:
            attempts = self._retry_attempts.get(key, 0) + 1
            if attempts > self.RETRY_MAX_ATTEMPTS:
                self._retry_pending.pop(key, None)
                self._retry_due.pop(key, None)
                return
            self._retry_attempts[key] = attempts
            self._retry_pending[key] = {
                "item_id": item_id,
                "workspace": workspace,
                "batch": [dict(d) for d in batch if isinstance(d, dict)],
            }
            delay = min(self.RETRY_MAX_SECS, self.RETRY_BASE_SECS * (2 ** (attempts - 1)))
            self._retry_due[key] = time.monotonic() + delay
            if len(self._retry_attempts) > 256:
                for stale in list(self._retry_attempts)[:-256]:
                    self._retry_pending.pop(stale, None)
                    self._retry_due.pop(stale, None)
                    self._retry_attempts.pop(stale, None)

    def _forget_directive_retry(self, key: str) -> None:
        if not key:
            return
        with self._lock:
            self._retry_pending.pop(key, None)
            self._retry_due.pop(key, None)
            self._retry_attempts.pop(key, None)

    def _retry_failed_directives(self) -> int:
        """Re-dispatch this process's failed directives whose backoff elapsed.

        The retry re-enters `_dispatch_stream_item`, so it goes through `claim_directive`
        and the durable-evidence reconciliation: a child launched before the failure is
        adopted instead of spawned twice, and an order the daemon already applied is only
        ACKed. Bounded by `RETRY_MAX_ATTEMPTS`; after that the row stays `failed` and the
        daemon's redelivery lease remains the last resort.
        """
        now = time.monotonic()
        with self._lock:
            due = [
                (key, entry)
                for key, entry in self._retry_pending.items()
                if self._retry_due.get(key, 0.0) <= now
            ]
            for key, entry in due:
                if self._retry_pending.get(key) is entry:
                    self._retry_pending.pop(key, None)
                    self._retry_due.pop(key, None)
        for key, entry in due:
            try:
                if self._state.directive_status(key) != "failed":
                    self._forget_directive_retry(key)
                    continue
                batch = entry.get("batch") or []
                item: dict[str, Any] = {
                    "id": entry.get("item_id"),
                    "workspace": entry.get("workspace") or "",
                }
                if len(batch) == 1:
                    item["directive"] = batch[0]
                elif batch:
                    item["directives"] = batch
                else:
                    self._forget_directive_retry(key)
                    continue
                _log.info("Automatic retry of directive %s (attempt %s)", key,
                          self._retry_attempts.get(key, 1))
                self._dispatch_stream_item(item)
            except Exception as exc:  # noqa: BLE001
                _log.warning("Automatic retry of %s failed to dispatch: %s", key, exc)
                self._schedule_directive_retry(
                    key, entry.get("item_id"), entry.get("batch") or [],
                    entry.get("workspace") or "",
                )
        return len(due)


    def _ensure_activity_worker(self) -> None:
        worker = self._activity_worker
        if worker is not None and worker.is_alive():
            return
        with self._lock:
            if self._activity_worker is not None and self._activity_worker.is_alive():
                return
            self._activity_worker = threading.Thread(
                target=self._activity_loop,
                name="hat-activity-worker",
                daemon=True,
            )
            self._activity_worker.start()

    def _activity_loop(self) -> None:
        while not self._stop_event.is_set():
            try:
                payload = self._activity_queue.get(timeout=0.5)
            except queue.Empty:
                continue
            try:
                self.client.report_activity(**payload)
            except Exception:  # noqa: BLE001
                pass
            finally:
                self._activity_queue.task_done()

    def emit_activity_async(self, **kwargs: Any) -> None:
        """Non-blocking FIFO telemetry enqueue to a single persistent worker thread."""
        self._ensure_activity_worker()
        try:
            self._activity_queue.put_nowait(kwargs)
        except queue.Full:
            try:
                self._activity_queue.get_nowait()
                self._activity_queue.task_done()
            except queue.Empty:
                pass
            try:
                self._activity_queue.put_nowait(kwargs)
            except queue.Full:
                pass

    @staticmethod
    def _extract_effective_tool_names(tool_name: str, args: Any) -> list[str]:
        """Return `[tool_name]` plus any inner tool names when invoked via Hermes's `tool_call` bridge."""
        names = [tool_name]
        if tool_name == "tool_call" and isinstance(args, dict):
            inner = args.get("name")
            if isinstance(inner, str) and inner.strip():
                names.append(inner.strip())
            calls = args.get("calls")
            if isinstance(calls, list):
                for entry in calls:
                    if isinstance(entry, dict) and isinstance(entry.get("name"), str) and entry["name"].strip():
                        names.append(entry["name"].strip())
        return names

    def handle_pre_tool_call(
        self,
        *,
        tool_name: str,
        args: Any,
        session_id: str = "",
        task_id: str = "",
    ) -> dict[str, Any] | None:
        info = self.lookup_member_by_ids(session_id=session_id, task_id=task_id)
        if info is None:
            return None
        team_id, member_name, workspace, subagent_id, tool_filter = info
        self.touch_activity(subagent_id, tool_delta=1)
        arg_preview = _summarize_tool_args(tool_name, args)

        # Enforce owner-declared tool policy (e.g. readonly reviewer/architect cannot write_file/patch),
        # checking both direct tool calls and inner tools routed through Hermes's `tool_call` bridge.
        if isinstance(tool_filter, dict):
            deny = set(tool_filter.get("deny") or [])
            allow = tool_filter.get("allow")
            allow_set = set(allow) if isinstance(allow, list) and allow else None
            effective_names = self._extract_effective_tool_names(tool_name, args)
            for candidate in effective_names:
                blocked = bool(tool_filter.get("closed")) or candidate in deny
                if not blocked and allow_set is not None and candidate != "tool_call" and candidate not in allow_set:
                    blocked = True
                if blocked:
                    msg = f"Tool '{candidate}' bloqueada por política de solo lectura del rol '{member_name}'."
                    self.emit_activity_async(
                        team_id=team_id,
                        member=member_name,
                        workspace=workspace,
                        subagent_id=subagent_id,
                        kind="blocked",
                        tool=candidate,
                        summary=msg,
                        detail=arg_preview or None,
                        status="blocked",
                    )
                    return {"action": "block", "message": msg}

        self.emit_activity_async(
            team_id=team_id,
            member=member_name,
            workspace=workspace,
            subagent_id=subagent_id,
            kind="tool_start",
            tool=tool_name,
            summary=f"Ejecutando {tool_name}" + (f": {arg_preview}" if arg_preview else ""),
            detail=arg_preview or None,
            status="running",
            runtime_state="running",
        )
        return None

    def handle_post_tool_call(
        self,
        *,
        tool_name: str,
        args: Any,
        result: Any,
        session_id: str = "",
        task_id: str = "",
        duration_ms: int = 0,
        status: str | None = None,
        error_message: str | None = None,
    ) -> None:
        info = self.lookup_member_by_ids(session_id=session_id, task_id=task_id)
        if info is None:
            return
        team_id, member_name, workspace, subagent_id, _tfilter = info
        self.touch_activity(subagent_id, tool_delta=-1)
        arg_preview = _summarize_tool_args(tool_name, args)
        st = (status or "ok").lower()
        is_err = st in {"error", "failed", "cancelled"} or bool(error_message)
        summary = f"{tool_name}" + (f" ({arg_preview})" if arg_preview else "")
        if is_err and error_message:
            detail = str(error_message)[:400]
        else:
            raw_res = result if isinstance(result, str) else str(result or "")
            detail = " ".join(raw_res.split())[:240] if raw_res else None
        self.emit_activity_async(
            team_id=team_id,
            member=member_name,
            workspace=workspace,
            subagent_id=subagent_id,
            kind="tool_end",
            tool=tool_name,
            summary=summary,
            detail=detail,
            status="error" if is_err else "ok",
            duration_ms=duration_ms,
            error=str(error_message)[:300] if is_err and error_message else None,
        )

    def remember_captain_agent(self, session_id: str, parent_agent: Any) -> None:
        if parent_agent is None:
            return
        with self._lock:
            if session_id:
                self._captain_agents[session_id] = parent_agent
                if len(self._captain_agents) > 16:
                    oldest = next(iter(self._captain_agents))
                    if oldest != session_id:
                        self._captain_agents.pop(oldest, None)
            self._last_captain_agent = parent_agent

    def get_captain_agent(self, session_id: str) -> Any:
        with self._lock:
            if session_id and session_id in self._captain_agents:
                return self._captain_agents[session_id]
            return self._last_captain_agent

    def _get_parent_agent(self, captain_session_id: str, workspace: str) -> Any:
        # 1) Exact stored root Captain agent for this session (depth == 0).
        with self._lock:
            if captain_session_id and captain_session_id in self._captain_agents:
                return self._captain_agents[captain_session_id]

        # 2) Currently active root parent from Hermes context.
        try:
            from agent.subagent_lifecycle import get_active_subagent_parent

            active = get_active_subagent_parent()
            if active is not None and int(getattr(active, "_delegate_depth", 0) or 0) == 0:
                self.remember_captain_agent(captain_session_id, active)
                return active
        except Exception:  # noqa: BLE001
            pass

        # 3) Fresh headless fallback parent (survives WebUI idle eviction / restarts).
        fallback = _build_fallback_parent_agent(captain_session_id, workspace)
        if fallback is not None:
            self.remember_captain_agent(captain_session_id, fallback)
            return fallback

        # 4) Last remembered captain agent as final fallback.
        with self._lock:
            if self._last_captain_agent is not None:
                return self._last_captain_agent
        return None

    def resolve_member_context(self, subagent_id: str, fallback_workspace: str = "") -> tuple[str | None, str | None]:
        """Resolve `(member_name, workspace)` from a child's `_subagent_id`."""
        sid = (subagent_id or "").strip()
        if not sid:
            return (None, None)
        with self._lock:
            entry = self._member_lookup.get(sid)
            if entry is not None:
                return (entry[1], entry[2] or fallback_workspace or None)
        # Fallback: query live teams from hermes-teamsd (survives process restarts).
        try:
            qs = (
                f"?workspace={urllib.parse.quote(fallback_workspace, safe='')}&include_archived=0"
                if fallback_workspace
                else "?include_archived=0"
            )
            state = self.client._request("GET", f"/api/v1/state{qs}")
            for team in state.get("teams") or []:
                for member in team.get("members") or []:
                    if str(member.get("id") or "") == sid:
                        name = str(member.get("name") or "")
                        if name:
                            with self._lock:
                                self._member_lookup[sid] = (
                                    str(team.get("id") or ""),
                                    name,
                                    fallback_workspace,
                                    None,
                                    str(team.get("captainSessionId") or ""),
                                )
                            return (name, fallback_workspace or None)
        except Exception:  # noqa: BLE001
            pass
        return (None, None)

    def remember_captain_profile(self, session_id: str, parent_agent: Any) -> str | None:
        sid = (session_id or "").strip()
        stamped = _stamp_agent_profile_home(parent_agent)
        if not stamped and parent_agent is not None:
            stamped = str(getattr(parent_agent, _CAPTAIN_PROFILE_HOME_ATTR, "") or "").strip() or None
        if sid and stamped:
            with self._lock:
                self._captain_homes[sid] = stamped
        return stamped

    def _peek_parent_agent(self, captain_session_id: str) -> Any:
        sid = (captain_session_id or "").strip()
        with self._lock:
            if sid and sid in self._captain_agents:
                return self._captain_agents[sid]
        return None

    def resolve_captain_profile_home(
        self,
        captain_session_id: str,
        parent: Any = None,
    ) -> str | None:
        sid = (captain_session_id or "").strip()
        if parent is not None:
            stamped = str(getattr(parent, _CAPTAIN_PROFILE_HOME_ATTR, "") or "").strip()
            if stamped:
                return stamped
        if sid:
            with self._lock:
                cached = self._captain_homes.get(sid)
            if cached:
                return cached
            peeked = self._peek_parent_agent(sid)
            if peeked is not None:
                stamped = str(getattr(peeked, _CAPTAIN_PROFILE_HOME_ATTR, "") or "").strip()
                if stamped:
                    return stamped
            owner = _session_owner_home(sid)
            if owner:
                with self._lock:
                    self._captain_homes[sid] = owner
                return owner
        return None if _multiplex_active() else _active_profile_home()

    def ensure_poller_started(self) -> None:
        with self._lock:
            if self._poller_active and self._poller is not None and self._poller.is_alive():
                return
        self.start_poller()

    def start_poller(self) -> None:
        self._stop_event.clear()
        self._poller_active = True
        if self._poller is None or not self._poller.is_alive():
            self._poller = threading.Thread(
                target=self._poll_loop,
                name="hermes-agent-teams-directive-stream",
                daemon=True,
            )
            self._poller.start()
        if self._reconciler is None or not self._reconciler.is_alive():
            self._reconciler = threading.Thread(
                target=self._reconcile_loop,
                name="hermes-agent-teams-handle-reconciler",
                daemon=True,
            )
            self._reconciler.start()

    def stop(self) -> None:
        self._stop_event.set()
        self._poller_active = False
        try:
            self._executor.shutdown(wait=False, cancel_futures=True)
        except Exception:  # noqa: BLE001
            pass

    @staticmethod
    def _detect_length_truncation(st: Any, res: Any) -> bool:
        for obj in (res, st, getattr(res, "usage_metadata", None)):
            if obj is None:
                continue
            for key in ("finish_reason", "stop_reason"):
                val = obj.get(key) if isinstance(obj, dict) else getattr(obj, key, None)
                if str(val or "").strip().lower() in {"length", "max_tokens", "model_length"}:
                    return True
        err_msg = str(getattr(res, "error_message", None) or "").lower()
        return any(tok in err_msg for tok in ("max_tokens", "finish_reason='length'", "output truncated", "token limit"))

    def _bind_member_with_retry(
        self,
        *,
        workspace: str,
        team_id: str,
        member_name: str,
        subagent_id: str,
        spawn_error: str | None = None,
        identity: dict[str, str] | None = None,
    ) -> dict[str, Any]:
        last_res: dict[str, Any] = {"ok": False}
        if spawn_error and subagent_id and identity and identity.get('directive_id'):
            # Retry on the next reconciliation tick; never interpret already_bound as
            # a terminal acknowledgement or run followups before releasing ownership.
            return self.client.bind_member(workspace=workspace, team_id=team_id,
                member_name=member_name, subagent_id=subagent_id, terminal=True,
                spawn_error=spawn_error, **identity)
        for attempt in range(3):
            res = self.client.bind_member(
                workspace=workspace,
                team_id=team_id,
                member_name=member_name,
                subagent_id=subagent_id,
                spawn_error=spawn_error,
                **(identity or {}),
            )
            last_res = res if isinstance(res, dict) else {"ok": True}
            if last_res.get("ok", True):
                if last_res.get("ignored"):
                    # Stale callback (run superseded): the daemon did not mutate state.
                    return last_res
                if not self._poller_active:
                    dirs = last_res.get("directives")
                    if isinstance(dirs, list) and dirs:
                        self.execute_directives(dirs, workspace=workspace)
                return last_res
            if attempt < 2:
                time.sleep(0.25 * (attempt + 1))
        return last_res

    def _confirm_terminal(self, team, member, workspace, sid, reason):
        identity = self._member_runs.get(sid, {})
        if identity.get('directive_id'):
            fields = ('task_id', 'attempt_id', 'run_id')
            if not identity.get('captain_session_id') or sum(bool(identity.get(k)) for k in fields) not in (0, 3):
                return False
            self._state.stage_terminal(sid, reason)
        reason = self._terminal_pending.setdefault(sid, reason)
        result = self._bind_member_with_retry(workspace=workspace, team_id=team,
            member_name=member, subagent_id=sid, spawn_error=reason, identity=dict(identity))
        if not identity.get('directive_id'):
            # Historical, non-journaled turns can never authorize an ACK/handoff.
            # Their legacy API may return void, but never swallow explicit failure.
            return not isinstance(result, dict) or (
                result.get('ok') is True and result.get('terminalApplied') is True)
        return (isinstance(result, dict) and result.get('ok') is True
                and result.get('terminalApplied') is True)

    def _cleanup_handle(self, sid: str) -> None:
        self._state.release_writer(sid)
        self._terminal_pending.pop(sid, None)
        with self._lock:
            self._watchdog_pending.pop(sid, None)
            self._handles.pop(sid, None)
            self._handle_times.pop(sid, None)
            self._active_tool_calls.pop(sid, None)
            self._status_errors.pop(sid, None)
            self._pending_steers.pop(sid, None)
            if len(self._member_lookup) > 256:
                # Reconciliation needs metadata for every live handle, regardless of
                # insertion order. Only the history of retired SIDs is a cache.
                retired = [key for key in self._member_lookup if key not in self._handles]
                for old_key in retired[:-256]:
                    self._member_lookup.pop(old_key, None)
                    self._member_runs.pop(old_key, None)
            if len(self._terminal_reported) > 512:
                self._terminal_reported = set(list(self._terminal_reported)[-256:])

    @staticmethod
    def _status_team(payload: Any) -> dict[str, Any] | None:
        """Normalize `agent_teams_status` into the team object.

        `operations.rs::team_status` serializes `id`/`members`/`tasks` at the root and
        `routes.rs` returns it verbatim (so does `client.dispatch_tool`). The old
        `status["team"]` lookup never matched the wire shape (t23/LEASE). The nested keys are
        still tolerated for older/newer wrappers, but a payload without `members`/`tasks`
        is treated as unreadable instead of guessing.
        """
        if not isinstance(payload, dict):
            return None
        for key in ("team", "result"):
            nested = payload.get(key)
            if isinstance(nested, dict) and ("members" in nested or "tasks" in nested):
                return nested
        if "members" in payload or "tasks" in payload:
            return payload
        return None

    def _fetch_team_status(self, workspace: str, team_id: str) -> dict[str, Any] | None:
        """One status query per team; ``None`` means the answer is not trustworthy."""
        try:
            payload = self.client.dispatch_tool(
                "agent_teams_status", {"teamId": team_id}, workspace=workspace
            )
        except Exception as exc:  # noqa: BLE001
            _log.warning("Lease reconciliation query failed for team=%s: %s", team_id, exc)
            return None
        if isinstance(payload, dict) and payload.get('status') == 404 and payload.get('error') == f"team '{team_id}' not found":
            return {'id': team_id, 'members': [], 'tasks': [], 'archived': True}
        team = self._status_team(payload)
        if team is None:
            _log.warning(
                "Lease reconciliation got an unrecognized status payload for team=%s", team_id
            )
        return team

    @staticmethod
    def _is_spawn_effect(directive: dict[str, Any]) -> bool:
        """Directives whose effect opens/settles a member turn (t23: wake+assign included)."""
        kind = str(directive.get("kind") or "")
        if kind == "spawn_member":
            return True
        return kind == "wake_member" and SubagentBridge._delivery_of(directive) == "assign"

    def _directive_effect_evidence(
        self,
        directive: dict[str, Any],
        *,
        workspace: str,
        cache: dict[str, dict[str, Any] | None],
    ) -> str:
        """Classify one directive against the daemon's durable state (t23/LEASE)."""
        if not self._is_spawn_effect(directive):
            # Mail/cancel/wake_captain never bind a turn: there is no daemon-side bind to
            # reconcile, and a crash only re-enqueues an idempotent/cancel-safe effect.
            return self.EVIDENCE_MISSING

        identity = self._identity_of(directive)
        team_id = str(directive.get("team_id") or directive.get("teamId") or "").strip()
        member = str(directive.get("member_name") or directive.get("memberName") or "").strip()
        prev_sid = str(directive.get("subagent_id") or directive.get("subagentId") or "").strip()
        if not (team_id and member):
            # Nothing to query: cannot prove nor disprove the effect.
            return self.EVIDENCE_UNKNOWN

        if team_id not in cache:
            cache[team_id] = self._fetch_team_status(workspace, team_id)
        team = cache[team_id]
        if team is None:
            return self.EVIDENCE_UNKNOWN
        members = team.get("members")
        tasks = team.get("tasks")
        if not isinstance(members, list) or not isinstance(tasks, list):
            return self.EVIDENCE_UNKNOWN

        row = next(
            (
                m
                for m in members
                if isinstance(m, dict) and str(m.get("name") or "").strip() == member
            ),
            None,
        )
        if row is None:
            # The member no longer exists (removed/archived): re-spawning would be wrong.
            _log.warning(
                "Lease reconciliation: member %s/%s no longer exists; treating directive as superseded",
                team_id,
                member,
            )
            return self.EVIDENCE_SUPERSEDED

        # Durable per-order proof (t28/LEASE): never infer the effect from the member SID
        # alone. `bindings[].directiveId` is the record the daemon persisted when the bind
        # landed; a daemon that does not expose it leaves the answer inconclusive.
        bindings = team.get("bindings")
        if not isinstance(bindings, list):
            _log.warning(
                "Lease reconciliation: daemon status has no bindings[]; effect for %s is unknown",
                directive.get("directive_id") or directive.get("directiveId"),
            )
            return self.EVIDENCE_UNKNOWN
        directive_id = str(
            directive.get("directive_id") or directive.get("directiveId") or ""
        ).strip()
        if not directive_id:
            return self.EVIDENCE_UNKNOWN

        task_id = identity.get("task_id", "")
        run_id = identity.get("run_id", "")
        attempt_id = identity.get("attempt_id", "")
        if task_id:
            task = next(
                (t for t in tasks if isinstance(t, dict) and str(t.get("id")) == task_id),
                None,
            )
            if task is None:
                _log.warning(
                    "Lease reconciliation: task %s no longer exists; treating as superseded",
                    task_id,
                )
                return self.EVIDENCE_SUPERSEDED
            assignee = str(task.get("assignee") or "").strip()
            task_run = str(task.get("runId") or task.get("run_id") or "").strip()
            task_attempt = str(task.get("attemptId") or task.get("attempt_id") or "").strip()
            if assignee and assignee != member:
                return self.EVIDENCE_SUPERSEDED
            if run_id and task_run and task_run != run_id:
                return self.EVIDENCE_SUPERSEDED
            if attempt_id and task_attempt and task_attempt != attempt_id:
                return self.EVIDENCE_SUPERSEDED

        proof = next(
            (
                b
                for b in bindings
                if isinstance(b, dict)
                and str(b.get("directiveId") or "") == directive_id
            ),
            None,
        )
        if proof is None:
            if task_id and task_id in team.get('pendingHandoffs', {}):
                # A pending handoff is not evidence of revocation or exit.
                return self.EVIDENCE_UNKNOWN
            if team.get('halted') or row.get('status') == 'removed':
                return self.EVIDENCE_SUPERSEDED
            orders = team.get('bindOrders')
            if isinstance(orders, dict):
                order = orders.get(directive_id) or {}
                if (team.get('id') != team_id or team.get('phase') != 'running'
                        or team.get('captainSessionId') != identity.get('captain_session_id')
                        or order.get('member') != member
                        or ('wake_member' if order.get('kind') == 'continuation' else order.get('kind')) != directive.get('kind')
                        or (order.get('previousSubagentId') or '') != prev_sid
                        or (row.get('id') or '') != prev_sid
                        or (order.get('runId') or '', order.get('taskId') or '', order.get('attemptId') or '')
                           != (run_id, task_id, attempt_id)):
                    return self.EVIDENCE_SUPERSEDED
                active = [t for t in tasks if t.get('assignee') == member and t.get('status') in ('claimed', 'in_progress')]
                if task_id and (task not in active or task_run != run_id or task_attempt != attempt_id):
                    return self.EVIDENCE_SUPERSEDED
                if not task_id and active:
                    return self.EVIDENCE_SUPERSEDED
            # Coherent answer with no proof for this order: the bind never landed.
            return self.EVIDENCE_MISSING
        if str(proof.get("member") or "") != member:
            return self.EVIDENCE_SUPERSEDED
        proof_run = str(proof.get("runId") or "").strip()
        proof_attempt = str(proof.get("attemptId") or "").strip()
        proof_task = str(proof.get("taskId") or "").strip()
        if not str(proof.get('subagentId') or '').strip():
            return self.EVIDENCE_UNKNOWN
        if (run_id, attempt_id, task_id) != (proof_run, proof_attempt, proof_task):
            return self.EVIDENCE_UNKNOWN
        if run_id and proof_run and proof_run != run_id:
            return self.EVIDENCE_SUPERSEDED
        if attempt_id and proof_attempt and proof_attempt != attempt_id:
            return self.EVIDENCE_SUPERSEDED
        if task_id and proof_task and proof_task != task_id:
            return self.EVIDENCE_SUPERSEDED
        # `prev_sid` is only diagnostic here: a proof for this exact order is authoritative
        # even when the member was later rotated by a new turn.
        _log.info(
            "Lease reconciliation: order %s has durable bind proof (prev_sid=%s)",
            directive_id,
            prev_sid or "<none>",
        )
        return self.EVIDENCE_APPLIED

    def _launch_allowed(self, directive, workspace):
        cache = {}
        result = self._directive_effect_evidence(directive, workspace=workspace, cache=cache)
        if result == self.EVIDENCE_UNKNOWN or (result == self.EVIDENCE_MISSING and
                not all(isinstance((team or {}).get('bindOrders'), dict) for team in cache.values())):
            raise RuntimeError('launch authority unavailable')
        return result == self.EVIDENCE_MISSING

    def _stop_unbound(self, sid):
        handle = self._handles.get(sid)
        if handle is None:
            if any(row[3] == sid for row in self._state.writers()):
                raise RuntimeError('unbound writer not proven dead')
            return
        life = self.ctx.subagent_lifecycle
        if not self._await_terminal(life, handle, timeout=0):
            life.cancel(handle, reason='revoked launch')
            if not self._await_terminal(life, handle):
                raise RuntimeError('unbound child still active')
        self._cleanup_handle(sid)

    def _recover_launch_sid(self, key, batch, workspace):
        directive = next((d for d in batch if self._is_spawn_effect(d)), None)
        if not directive:
            return None
        team = directive.get('team_id') or directive.get('teamId')
        member = directive.get('member_name') or directive.get('memberName')
        try:
            matches = []
            for item in self.ctx.subagent_lifecycle.list():
                row = item if isinstance(item, dict) else {
                    'metadata': getattr(item, 'metadata', None),
                    'subagent_id': getattr(item, 'subagent_id', None),
                }
                meta = row.get('metadata') or {}
                if (meta.get('writer_key'), meta.get('team_id'), meta.get('member_name'),
                    meta.get('workspace')) == (key, team, member, workspace):
                    matches.append(row.get('subagent_id'))
                    if row.get('subagent_id'):
                        self._remember_runtime(row['subagent_id'], item)
            if len(matches) == 1 and matches[0]:
                self._state.note_directive_progress(key, phase='launched', sid=matches[0])
                return matches[0]
        except Exception:
            _log.warning('Cannot identify launched writer for %s', key)
        return None

    @staticmethod
    def _process_witness(handle):
        pid = getattr(getattr(handle, 'proc', None), 'pid', None)
        if not isinstance(pid, int) or pid <= 0:
            return ''
        try:
            start = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19]
            return f'{pid}:{start}'
        except (OSError, IndexError):
            return ''

    @staticmethod
    def _exit_proven(witness):
        if not witness:
            return False
        pid, start = witness.split(':')
        try:
            fields = Path(f'/proc/{int(pid)}/stat').read_text().rsplit(')', 1)[1].split()
            return fields[0] == 'Z' or fields[19] != start
        except FileNotFoundError:
            return Path('/proc/self/stat').is_file()
        except (OSError, IndexError):
            return False

    def _remember_runtime(self, sid, handle):
        self._state.remember_runtime(sid, f'{os.getpid()}:{id(self.ctx.subagent_lifecycle)}',
                                     self._process_witness(handle))

    def _finish_cancel(self, team, member, ws, sid, directive):
        # A cancellation for a revoked owner is a local receipt only. Handoff
        # retains the old attempt until the daemon accepts the exact terminal CAS.
        identity = self._member_runs[sid]
        if identity.get('task_id'):
            snapshot = self._fetch_team_status(ws, team)
            if not snapshot or not isinstance(snapshot.get('tasks'), list):
                raise RuntimeError('handoff state uncertain')
            current = any(t.get('id') == identity['task_id']
                          and t.get('assignee') == member
                          and t.get('runId') == identity.get('run_id')
                          and t.get('attemptId') == identity.get('attempt_id')
                          and t.get('status') in ('claimed', 'in_progress')
                          for t in snapshot['tasks'])
            if current and identity['task_id'] in snapshot.get('pendingHandoffs', {}):
                if snapshot.get('halted'):
                    raise RuntimeError('handoff waiting for resume')
                if not self._confirm_terminal(team, member, ws, sid, 'handoff owner exited'):
                    raise RuntimeError('handoff terminal not applied')
            elif current and 'pendingHandoffs' not in snapshot:
                raise RuntimeError('incomplete handoff snapshot')
        self._terminal_reported.add(sid)
        self._cleanup_handle(sid)

    def _restore_writers(self):
        # Even if the runtime exposes only an opaque listing, the SQLite reservation
        # continues to bar new assignments. Never synthesize a handle from a SID.
        rows = [row for row in self._state.writers() if row[3] and row[3] not in self._handles]
        if not rows:
            return
        life = getattr(self.ctx, 'subagent_lifecycle', None)
        try:
            handles = {}
            for item in life.list():
                sid = item.get('subagent_id') if isinstance(item, dict) else getattr(item, 'subagent_id', None)
                if not sid:
                    return
                handles[sid] = item
        except Exception:
            return
        pending = self._state.terminal_outbox()
        for key, team, member, sid, identity, ws in rows:
            try:
                with self._lock_for_member(team, member):
                    if sid in self._handles:
                        continue
                    intent = self._state.cancel_record(sid)
                    if intent and not intent[2] and sid not in handles:
                        self._member_runs[sid] = identity
                        if sid in pending or self._exit_proven(intent[1]):
                            self._finish_cancel(team, member, ws, sid, intent[0])
                        else:
                            _log.error('Unproven exit %s: retain writer; restore terminal runtime evidence', sid)
                        continue
                    if sid in pending:
                        self._member_runs[sid] = identity
                        self._member_lookup[sid] = (team, member, ws, None, identity['captain_session_id'])
                        if self._confirm_terminal(team, member, ws, sid, pending[sid]):
                            self._terminal_reported.add(sid)
                            self._cleanup_handle(sid)
                        continue
                    owner, witness = self._state.runtime(sid)
                    if sid not in handles:
                        if self._exit_proven(witness):
                            self._member_runs[sid] = identity
                            self._state.begin_cancel(sid, dict(team_id=team, member_name=member,
                                captain_session_id=identity.get('captain_session_id')), witness)
                            self._finish_cancel(team, member, ws, sid, {})
                        continue
                    if owner and owner != f'{os.getpid()}:{id(life)}' and not (
                            witness and self._process_witness(handles[sid]) == witness):
                        continue
                    try:
                        life.status(handles[sid])
                    except Exception:
                        # SID-only inventory: retain reservation, recheck on later ticks.
                        continue
                    with self._lock:
                        self._handles[sid] = handles[sid]
                        self._member_runs[sid] = identity
                        self._member_lookup[sid] = (team, member, ws, self._state.load_policy(team, member),
                                                    identity.get('captain_session_id', ''))
            except Exception as exc:
                # Recovery is best effort per writer. Leave the reservation and
                # journal untouched; only the delivery path may ACK the order.
                _log.debug('Deferred writer recovery for %s/%s (%s): %s', team, member, sid, exc)

    def _reconcile_launched_child(
        self, batch: list[dict[str, Any]], sid: str, *, workspace: str
    ) -> str:
        """Settle an order whose effect died between `launch` and `bind` (t28/LEASE).

        The journal records the SID as soon as the child exists. On retry this method asks
        the daemon for a durable proof; if there is none but the child is still alive, it
        *adopts* it by binding that SID to the order (no second launch). Only a child that
        is provably gone authorizes a fresh launch.
        """
        directive = next((d for d in batch if self._is_spawn_effect(d)), None)
        if directive is None:
            return self.EVIDENCE_UNKNOWN
        self._restore_writers()
        outcome = self._effect_evidence(batch, workspace=workspace)
        if outcome == self.EVIDENCE_APPLIED:
            return outcome
        if getattr(self.ctx, 'subagent_lifecycle', None) is None:
            return self.EVIDENCE_UNKNOWN
        if outcome == self.EVIDENCE_UNKNOWN:
            return self.EVIDENCE_UNKNOWN
        live = self._recovery_inventory()
        if live is None:
            return self.EVIDENCE_UNKNOWN
        if outcome == self.EVIDENCE_SUPERSEDED:
            self._stop_unbound(sid)
            return outcome
        if sid not in live:
            if not self._state.proven_exit(sid):
                return self.EVIDENCE_UNKNOWN
            # Provably dead: safe to launch a replacement.
            _log.warning("Launched child %s is gone; the order may be retried", sid)
            return self.EVIDENCE_MISSING
        team_id = str(directive.get("team_id") or directive.get("teamId") or "").strip()
        member = str(directive.get("member_name") or directive.get("memberName") or "").strip()
        identity = self._identity_of(directive)
        try:
            res = self.client.bind_member(
                workspace=workspace,
                team_id=team_id,
                member_name=member,
                subagent_id=sid,
                **identity,
            )
        except Exception as exc:  # noqa: BLE001
            _log.warning("Adoption bind of child %s failed: %s", sid, exc)
            return self.EVIDENCE_UNKNOWN
        if not isinstance(res, dict) or res.get("ok") is not True:
            return self.EVIDENCE_UNKNOWN
        if res.get("ignored"):
            reason = str(res.get("reason") or "")
            return (
                self.EVIDENCE_APPLIED
                if reason == "already_bound"
                else self.EVIDENCE_UNKNOWN
            )
        _log.warning("Adopted live child %s for order %s (no relaunch)", sid, identity.get("directive_id"))
        return self.EVIDENCE_APPLIED

    def _effect_evidence(self, batch: list[dict[str, Any]], *, workspace: str) -> str:
        """Durable proof about an expired in-flight directive (t23/LEASE).

        Returns a tri-state classification instead of a boolean so an inconclusive query
        never turns into a repeated spawn. The daemon's flat `agent_teams_status` response
        (`members`/`tasks` at the root) and the durable bind (`member.id` rotated away from
        the directive's previous SID, fenced by `runId`/`attemptId`) are the evidence.
        """
        cache: dict[str, dict[str, Any] | None] = {}
        outcomes = [
            self._directive_effect_evidence(d, workspace=workspace, cache=cache) for d in batch
        ]
        if not outcomes:
            return self.EVIDENCE_MISSING
        if any(o == self.EVIDENCE_UNKNOWN for o in outcomes):
            return self.EVIDENCE_UNKNOWN
        if any(o == self.EVIDENCE_MISSING for o in outcomes):
            # A partial batch with one proven effect cannot be replayed as a whole.
            return self.EVIDENCE_UNKNOWN if self.EVIDENCE_APPLIED in outcomes else self.EVIDENCE_MISSING
        if any(o == self.EVIDENCE_APPLIED for o in outcomes):
            return self.EVIDENCE_APPLIED
        return self.EVIDENCE_SUPERSEDED

    def _dispatch_stream_item(self, item: dict[str, Any], *, inline=False) -> None:
        target_host = str(item.get("targetHost") or item.get("target_host") or "").strip()
        if target_host and target_host != self.host_kind:
            _log.debug(
                "Ignoring directive %s targeted at host=%s (this host=%s)",
                item.get("id"),
                target_host,
                self.host_kind,
            )
            return
        item_id = item.get("id")
        ws = str(item.get("workspace") or "")
        directive = item.get("directive")
        directives = item.get("directives")
        if isinstance(directive, dict):
            batch = [directive]
        elif isinstance(directives, list):
            batch = [d for d in directives if isinstance(d, dict)]
        elif isinstance(item.get("kind"), str):
            batch = [item]
        else:
            batch = []
        if not batch:
            self._ack_item(item_id)
            return

        if len(batch) > 1:
            if not self.execute_directives(batch, workspace=ws):
                self._ack_item(item_id)
            return
        key = self._dedup_key(item, batch)
        if key is not None:
            claim = self._state.claim_directive(key, lease_secs=self.DIRECTIVE_LEASE_SECS)
            if not claim.claimed:
                if claim.status == "done":
                    # A restarted poller may encounter an inline effect already applied.
                    if self._is_spawn_effect(batch[0]):
                        self._restore_writers()
                    # Applied and journaled: only the ACK was lost. Never repeat the effect.
                    _log.info(
                        "Directive %s (%s) already applied; acknowledging without effect",
                        item_id,
                        key,
                    )
                    self._ack_item(item_id)
                    return
                if not claim.expired:
                    # Another live attempt holds the lease: neither ACK nor re-run it
                    # (t21/LEASE: an inflight claim is not proof of a finished effect).
                    _log.info(
                        "Directive %s (%s) still in flight; leaving it un-ACKed for the lease holder",
                        item_id,
                        key,
                    )
                    return
                # Lease lapsed or effect failed (previous process died mid-effect, or the
                # bind response was lost): reconcile with durable evidence before repeating
                # anything (t23/LEASE, t28/LEASE).
                phase, journal_sid, journal_updated = self._state.directive_progress(key)
                if phase == 'launching' and not journal_sid:
                    journal_sid = self._recover_launch_sid(key, batch, ws)
                    if not journal_sid:
                        return  # Never relaunch without proof of exit after a crash.
                if journal_sid:
                    # A child was launched for this order. Ask the daemon for durable proof
                    # and, if it is alive but unbound, adopt it instead of spawning again.
                    outcome = self._reconcile_launched_child(
                        batch, journal_sid, workspace=ws
                    )
                else:
                    outcome = self._effect_evidence(batch, workspace=ws)
                if outcome in {self.EVIDENCE_APPLIED, self.EVIDENCE_SUPERSEDED}:
                    try:
                        self._state.settle_directive(key, "done")
                    except Exception:
                        return
                    _log.warning(
                        "Directive %s (%s) lease expired but the effect is durable (%s); "
                        "settling without repeating",
                        item_id,
                        key,
                        outcome,
                    )
                    self._ack_item(item_id)
                    return
                if outcome == self.EVIDENCE_UNKNOWN:
                    # Inconclusive query: neither ACK (nothing proven) nor repeat (may
                    # duplicate a live turn). The next redelivery re-queries.
                    _log.warning(
                        "Directive %s (%s) lease expired and reconciliation is inconclusive; "
                        "leaving it un-ACKed for a later delivery",
                        item_id,
                        key,
                    )
                    return
                if not self._state.retake_expired_directive(
                    key,
                    updated_before=claim.updated,
                    allow_failed=claim.status == "failed",
                ):
                    _log.info("Directive %s (%s) was retaken by another poller", item_id, key)
                    return
                _log.warning(
                    "Directive %s (%s) expired/failed without durable proof (%s); retaking",
                    item_id,
                    key,
                    outcome,
                )

        if inline:
            self._apply_and_ack(key, batch, ws, None)
            return
        try:
            self._executor.submit(self._apply_and_ack, key, batch, ws, item_id)
        except Exception:  # noqa: BLE001
            # Executor shut down (host stopping): run inline so the effect is not lost.
            self._apply_and_ack(key, batch, ws, item_id)

    def _apply_and_ack(
        self,
        key: str | None,
        batch: list[dict[str, Any]],
        workspace: str,
        item_id: Any,
    ) -> None:
        """Run the effect first, then settle the journal and ACK (order is contractual)."""
        failures: list[str] = []
        previous_key = getattr(self._journal_ctx, "key", None)
        self._journal_ctx.key = key
        try:
            failures = self.execute_directives(batch, workspace=workspace)
        except Exception as exc:  # noqa: BLE001
            failures = [str(exc)]
            _log.warning("Directive effect %s failed: %s", key, exc)
        finally:
            self._journal_ctx.key = previous_key
        ok = not failures
        try:
            if key is not None:
                self._state.settle_directive(key, "done" if ok else "failed")
        except Exception:
            return
        if not ok:
            # Do NOT ACK a failed effect (t18/LEASE): leaving the lease to expire lets the
            # daemon re-deliver it and `claim_directive` retries a `failed` journal row.
            # t49/RETRY: converge without operator intervention by re-driving it here,
            # bounded and through the same journal claim (adopt, never duplicate).
            if len(batch) == 1 and (self._is_spawn_effect(batch[0]) or batch[0].get('kind') == 'cancel_member'):
                self._schedule_directive_retry(key, item_id, batch, workspace)
            _log.warning(
                "Directive %s failed (%s); left unacknowledged for retry",
                item_id,
                ",".join(failures)[:200],
            )
            return
        self._forget_directive_retry(key)
        self._ack_item(item_id)

    def _poll_once(self) -> None:
        queued = self.client.poll_directives(host=self.host_kind)
        for item in queued:
            if isinstance(item, dict):
                self._dispatch_stream_item(item)

    def _poll_loop(self) -> None:
        backoff = 0.5
        max_backoff = 5.0
        while not self._stop_event.is_set():
            if not self._boot_synced:
                global _PROCESS_BOOT_SYNCED
                should_sync = False
                with _BOOT_SYNC_LOCK:
                    if not _PROCESS_BOOT_SYNCED:
                        _PROCESS_BOOT_SYNCED = True
                        should_sync = True
                if should_sync or self._boot_sync_attempts:
                    # Defer until the live-child inventory is trustworthy (t23/RECOVERY):
                    # an empty list sent because `list()` failed can make the daemon
                    # reassign turns whose workers are still running. `_boot_sync_attempts`
                    # keeps retrying the deferred snapshot on later ticks.
                    self._boot_synced = self._sync_recovery_inventory()
                else:
                    self._boot_synced = True
            if self._stream_unsupported:
                try:
                    self._poll_once()
                except Exception as exc:  # noqa: BLE001
                    _log.debug("hermes-agent-teams directive poll tick error: %s", exc)
                if self._stop_event.wait(0.5):
                    break
                continue

            try:
                received_any = False
                for item in self.client.iter_directive_stream(
                    host=self.host_kind,
                    stop_event=self._stop_event,
                ):
                    received_any = True
                    backoff = 0.5
                    try:
                        self._dispatch_stream_item(item)
                    except Exception as exc:  # noqa: BLE001
                        _log.debug("hermes-agent-teams directive dispatch error: %s", exc)
                if self._stop_event.is_set():
                    break
                if received_any:
                    backoff = 0.5
            except StreamUnsupportedError:
                _log.info("hermes-teamsd does not expose /api/v1/directives/stream; falling back to /poll")
                self._stream_unsupported = True
                continue
            except (StreamConnectionError, Exception) as exc:  # noqa: BLE001
                _log.debug("hermes-agent-teams directive stream error (retry in %.1fs): %s", backoff, exc)

            if self._stop_event.wait(backoff):
                break
            backoff = min(backoff * 2.0, max_backoff)

    def _recovery_inventory(self) -> list[str] | None:
        """Sorted live subagent ids, or ``None`` when the inventory is unreliable.

        The daemon may only postpone reassignment when it can tell which children are
        alive; reporting an empty list because the runtime listing failed would reclaim
        live workers (t23/RECOVERY). ``subagent_lifecycle is None`` genuinely means this
        host has no children, so an empty list is trustworthy there.
        """
        with self._lock:
            live = {sid for sid in self._handles if sid not in self._terminal_reported}
        lifecycle = getattr(self.ctx, "subagent_lifecycle", None)
        if lifecycle is None:
            return sorted(live)
        # A tracked handle can outlive its process across a daemon restart. Exclude
        # only confirmed exits; watchdog/handoff receipts own their own retry path.
        for sid in tuple(live):
            if sid in self._watchdog_pending or sid in self._terminal_pending:
                continue
            try:
                status = lifecycle.status(self._handles[sid])
                # Successful exits must still settle through /activity (which can
                # issue a continuation); only failed children need cold recovery.
                if str(getattr(status.state, 'value', status.state)).upper() == 'FAILED':
                    live.discard(sid)
            except Exception:
                continue
        list_fn = getattr(lifecycle, "list", None)
        if not callable(list_fn):
            if not getattr(self, "_logged_no_lifecycle_list", False):
                self._logged_no_lifecycle_list = True
                _log.info(
                    "subagent_lifecycle has no list(); using in-process tracked handles for recovery (%d active)",
                    len(live),
                )
            return sorted(live)
        try:
            items = list_fn()
            if items is None:
                return None
            items = list(items)
        except Exception as exc:  # noqa: BLE001
            _log.warning("Boot recovery deferred: subagent_lifecycle.list() failed: %s", exc)
            return None
        for item in items:
            sid_val = str(
                getattr(item, "subagent_id", None)
                or (item.get("subagent_id") if isinstance(item, dict) else "")
                or ""
            ).strip()
            if not sid_val:
                return None
            live.add(sid_val)
        return sorted(live)

    def _check_daemon_generation(self) -> bool:
        """Detect a daemon restart and force a fresh live-child inventory (t28/RECOVERY).

        `_PROCESS_BOOT_SYNCED` only covers *this* process boot. If only `hermes-teamsd`
        restarts, the already-running bridge must still re-send its handles: otherwise the
        daemon waits forever for an inventory it will never receive. `/health.instanceId`
        changes on every daemon boot, so it is the trigger.
        """
        now = time.monotonic()
        if now - self._last_generation_check < 2.0:
            return False
        self._last_generation_check = now
        try:
            health = self.client.health()
        except Exception:  # noqa: BLE001
            return False
        if not isinstance(health, dict) or not health.get("ok", False):
            return False
        instance = str(health.get("instanceId") or health.get("instance_id") or "").strip()
        if not instance:
            return False
        changed = bool(self._daemon_instance) and instance != self._daemon_instance
        self._daemon_instance = instance
        if changed:
            _log.warning(
                "hermes-teamsd restarted (instance %s); re-sending live-child inventory",
                instance,
            )
            self._boot_synced = False
            self._recovery_due = 0.0
            self._boot_sync_attempts = 1
        return changed

    def _sync_recovery_inventory(self) -> bool:
        """Send the boot recovery snapshot once a trustworthy inventory exists."""
        with self._inventory_lock:
            return self._sync_recovery_inventory_locked()

    def _sync_recovery_inventory_locked(self) -> bool:
        if time.monotonic() < self._recovery_due:
            return False
        active = self._recovery_inventory()
        if active is not None:
            # Do not let boot recovery invalidate an outstanding terminal retry.
            protected = {sid for _, _, _, sid, _, _ in self._state.writers()
                         if sid and sid not in self._handles and not self._exit_proven(self._state.runtime(sid)[1])}
            active = sorted(set(active).union(self._state.terminal_outbox(), protected))
        if active is None:
            self._boot_sync_attempts += 1
            if self._boot_sync_attempts == 1 or self._boot_sync_attempts % 12 == 0:
                _log.warning(
                    "Boot recovery still deferred after %s attempts: live-child inventory "
                    "is not reliable yet",
                    self._boot_sync_attempts,
                )
            return False
        try:
            reply = self.client.recover_teams(active_subagent_ids=active, host=self.host_kind)
            if not isinstance(reply, dict) or reply.get('ok') is not True:
                raise RuntimeError('recovery not confirmed')
            delay = reply.get('retryAfterMs', 0)
            if type(delay) is not int or delay < 0:
                raise RuntimeError('invalid recovery delay')
            if delay:
                self._boot_sync_attempts += 1
                self._recovery_due = time.monotonic() + min(95, max(1, delay / 1000))
                return False
        except Exception as exc:  # noqa: BLE001
            self._boot_sync_attempts += 1
            self._recovery_due = time.monotonic() + min(5, self._boot_sync_attempts)
            _log.debug("hermes-agent-teams boot recovery sync error (will retry): %s", exc)
            return False
        self._boot_sync_attempts = 0
        self._recovery_syncs += 1
        return True

    def _reconcile_loop(self) -> None:
        while not self._stop_event.wait(1.5):
            try:
                # Independent of the directive stream: a daemon restart or an earlier
                # unreliable `list()` must not leave the daemon without an inventory.
                self._check_daemon_generation()
                if not self._boot_synced:
                    self._boot_synced = self._sync_recovery_inventory()
                self._reconcile_handles()
            except Exception as exc:  # noqa: BLE001
                _log.debug("hermes-agent-teams handle reconcile tick error: %s", exc)

    def _reconcile_handles(self) -> None:
        # t49/RETRY: converge this process's own failed effects before anything else, so a
        # refused bind or a lost ACK does not wait for an operator `/recover`.
        self._retry_failed_directives()
        self._restore_writers()
        lifecycle = getattr(self.ctx, "subagent_lifecycle", None)
        if lifecycle is None:
            return
        with self._lock:
            tracked = [
                (sid, handle, self._member_lookup.get(sid))
                for sid, handle in list(self._handles.items())
                if sid not in self._terminal_reported
            ]
        for sid, handle, meta in tracked:
            if not meta:
                continue
            team_id, member_name, workspace, _tfilter, captain_sid = meta
            with self._lock_for_member(team_id, member_name):
                with self._lock:
                    if self._handles.get(sid) is not handle or sid in self._terminal_reported:
                        continue
                profile_home = self.resolve_captain_profile_home(
                    captain_sid, self._peek_parent_agent(captain_sid)
                )
                try:
                    with _captain_profile_scope(profile_home):
                        parent = self._get_parent_agent(captain_sid, workspace)
                        with _maybe_bind_parent(parent):
                            st = lifecycle.status(handle)
                    state_name = str(getattr(st.state, "value", st.state) or "").upper()
                    with self._lock:
                        self._status_errors.pop(sid, None)
                        now_mono = time.monotonic()
                        started_mono, last_act_mono = self._handle_times.setdefault(sid, (now_mono, now_mono))
                    if state_name in {"RUNNING", "PENDING", "STARTING"}:
                        inactivity_limit = int(os.environ.get("HERMES_TEAMS_INACTIVITY_TIMEOUT_SECS", "1200"))
                        max_turn_limit = int(os.environ.get("HERMES_TEAMS_MAX_TURN_SECS", "3600"))
                        with self._lock:
                            in_flight_tools = self._active_tool_calls.get(sid, 0)
                            # MAX_TURN bounds a single stretch without progress, including a stuck tool.
                            silent = now_mono - self._handle_times[sid][1]
                            limit = max_turn_limit if in_flight_tools else min(inactivity_limit, max_turn_limit)
                            if silent <= limit or sid in self._watchdog_pending:
                                continue
                            self._watchdog_pending[sid] = 'tool stalled' if in_flight_tools else 'inactive'
                        try:
                            with _captain_profile_scope(profile_home), _maybe_bind_parent(parent):
                                lifecycle.cancel(handle)
                        except Exception:
                            _log.warning('Cancel unconfirmed for %s; retaining ownership', sid)
                        continue
                    if state_name in _TERMINAL_STATES:
                        if (self._poller_active and sid not in self._watchdog_pending
                                and sid not in self._terminal_pending and state_name == 'FAILED'):
                            # Let recovery fence a child lost during a reboot before
                            # treating its old PID as a failure of the new generation.
                            self._last_generation_check = 0.0
                            self._check_daemon_generation()
                            if not self._boot_synced:
                                continue
                        state_name = {'ERROR': 'FAILED', 'COMPLETED': 'SUCCEEDED'}.get(state_name, state_name)
                        identity = self._member_runs.get(sid, {})
                        intent = self._state.cancel_record(sid)
                        if intent and not intent[2]:
                            self._finish_cancel(team_id, member_name, workspace, sid, intent[0])
                            continue
                        if identity.get('task_id') and sid not in self._terminal_pending:
                            team = self._fetch_team_status(workspace, team_id)
                            if not team or not isinstance(team.get('tasks'), list) or not isinstance(team.get('members'), list):
                                continue  # Uncertain: retry, never notify a replacement.
                            current = any(
                                t.get('id') == identity['task_id']
                                and t.get('attemptId') == identity.get('attempt_id')
                                and t.get('runId') == identity.get('run_id')
                                and t.get('assignee') == member_name
                                and t.get('status') in ('claimed', 'in_progress')
                                for t in team['tasks']
                            ) and any(m.get('name') == member_name and m.get('id') == sid
                                      for m in team.get('members', []))
                            if current and identity['task_id'] in team.get('pendingHandoffs', {}):
                                self._finish_cancel(team_id, member_name, workspace, sid, {})
                                continue
                            if not current:
                                self._cleanup_handle(sid)
                                continue
                        with _maybe_bind_parent(parent):
                            res = lifecycle.result(handle)
                        summary = str(getattr(res, "summary", None) or "").strip()
                        err_msg = str(getattr(res, "error_message", None) or "").strip()
                        api_calls = (getattr(res, "usage_metadata", None) or {}).get("api_calls")
                        dur_s = (getattr(res, "tool_execution_summary", None) or {}).get("duration_seconds")
                        dur_ms = int(float(dur_s) * 1000) if dur_s else None
                        truncated = self._detect_length_truncation(st, res)

                        if state_name == "SUCCEEDED":
                            kind = "completed"
                            r_state = "succeeded"
                            msg = (
                                f"Turno truncado por límite de tokens ({api_calls or '?'} llamadas API)"
                                if truncated
                                else f"Turno finalizado ({api_calls or '?'} llamadas API)"
                            )
                        elif state_name == "FAILED":
                            kind = "failed"
                            r_state = "succeeded" if truncated else "failed"
                            msg = f"Subagente falló: {err_msg or 'error desconocido'}"

                        else:
                            kind = "cancelled"
                            r_state = state_name.lower()
                            msg = f"Subagente {state_name.lower()}"
                        if (state_name != 'SUCCEEDED' and not truncated) or sid in self._watchdog_pending:
                            reason = (f'Watchdog timeout: {self._watchdog_pending[sid]}'
                                      if sid in self._watchdog_pending else
                                      err_msg or f'Subagent {state_name.lower()}')
                            if not self._confirm_terminal(team_id, member_name, workspace, sid, reason):
                                continue

                        report_res = self.client.report_activity(
                            team_id=team_id,
                            member=member_name,
                            workspace=workspace,
                            subagent_id=sid,
                            kind=kind,
                            summary=msg,
                            detail=summary[:500] if summary else (err_msg[:400] if err_msg else None),
                            status="error" if state_name == "FAILED" else "ok",
                            duration_ms=dur_ms,
                            runtime_state=r_state,
                            error=err_msg[:350] if err_msg else None,
                            truncated=truncated,
                        )
                        with self._lock:
                            pending_steer = self._pending_steers.pop(sid, None)
                        auto_recovered = isinstance(report_res, dict) and bool(report_res.get("autoRecovered"))
                        if identity.get('task_id') and (truncated or state_name == 'SUCCEEDED'):
                            # /activity owns both continuation and exhaustion. A second
                            # terminal CAS after exhaustion would target a released run.
                            if not isinstance(report_res, dict) or report_res.get('ok') is not True:
                                continue
                        elif state_name == 'FAILED' and truncated and not auto_recovered:
                            if not self._confirm_terminal(team_id, member_name, workspace, sid,
                                                          err_msg or 'Subagent output truncated'):
                                continue
                        with self._lock:
                            self._terminal_reported.add(sid)
                        if state_name == "SUCCEEDED" and not auto_recovered:
                            self._replay_pending_after_turn(
                                team_id=team_id,
                                captain_sid=captain_sid,
                                member_name=member_name,
                                workspace=workspace,
                                sid=sid,
                                pending_steer=pending_steer,
                            )
                        self._cleanup_handle(sid)
                except Exception as exc:  # noqa: BLE001
                    _log.debug("Reconcile check failed for %s: %s", sid, exc)
                    with self._lock:
                        err_cnt = self._status_errors.get(sid, 0) + 1
                        self._status_errors[sid] = err_cnt
                    if err_cnt == 3:
                        _log.warning('Status unknown for %s; retaining ownership', sid)

    def _replay_pending_after_turn(
        self,
        *,
        team_id: str,
        captain_sid: str,
        member_name: str,
        workspace: str,
        sid: str,
        pending_steer: tuple[dict[str, Any], str] | None,
    ) -> None:
        """Take the member lock, then deliver whatever the finished turn left pending."""
        with self._lock_for_member(team_id, member_name):
            self._replay_pending_after_turn_locked(
                team_id=team_id,
                captain_sid=captain_sid,
                member_name=member_name,
                workspace=workspace,
                sid=sid,
                pending_steer=pending_steer,
            )

    def _replay_pending_after_turn_locked(
        self,
        *,
        team_id: str,
        captain_sid: str,
        member_name: str,
        workspace: str,
        sid: str,
        pending_steer: tuple[dict[str, Any], str] | None,
    ) -> None:
        """Deliver the member's durable inbox after its previous turn reached a terminal state.

        A steered P2P message is replayed (legacy semantics: the turn may have exited before
        reading it) followed by every FIFO entry that could not be steered, in arrival order.
        """
        if self._member_runs.get(sid, {}).get('directive_id'):
            # The original order was already consumed. Only a fresh assignment may launch.
            if pending_steer is not None:
                directive, ws = pending_steer
                self._enqueue_mail(directive, workspace=ws or workspace, subagent_id=sid)
            return
        goals: list[str] = []
        source: dict[str, Any] = {}
        ws = workspace
        if pending_steer is not None:
            steer_d, steer_ws = pending_steer
            msg = str(steer_d.get("message") or "").strip()
            if msg:
                goals.append(msg)
                source = steer_d
                ws = steer_ws or ws
        queued = self._state.pending_mail(team_id, member_name)
        for entry in queued:
            directive = entry.get("directive") or {}
            msg = str(directive.get("message") or "").strip()
            if msg:
                goals.append(msg)
                if not source:
                    source = directive
                ws = ws or entry.get("workspace") or ""
        if not goals:
            return
        identity = dict(self._member_runs.get(sid, {}))
        tool_filter, pol_err = self._resolve_tool_filter(
            source.get("tool_filter") or source.get("toolFilter"),
            team_id,
            member_name,
        )
        if pol_err:
            self._bind_member_with_retry(
                workspace=ws,
                team_id=team_id,
                member_name=member_name,
                subagent_id="",
                spawn_error=pol_err,
                identity=identity,
            )
            return
        new_sid, err = self._launch_member_turn(
            team_id=team_id,
            captain_session_id=captain_sid,
            member_name=member_name,
            role=str(source.get("role") or "teammate"),
            provider=source.get("provider"),
            model=source.get("model"),
            reasoning_effort=source.get("reasoning_effort") or source.get("reasoningEffort"),
            execution_prompt=source.get("execution_prompt") or source.get("executionPrompt"),
            tool_filter=tool_filter,
            goal_prompt="\n\n".join(goals),
            workspace=ws,
        )
        if new_sid:
            self._member_runs[new_sid] = identity
        if new_sid or err:
            res = self._bind_member_with_retry(
                workspace=ws,
                team_id=team_id,
                member_name=member_name,
                subagent_id=new_sid,
                spawn_error=err,
                identity=identity,
            )
            ignored = isinstance(res, dict) and bool(res.get("ignored"))
            consumable = bool(new_sid) or (err is not None and not err.startswith("prompt_too_long"))
            if queued and res.get("ok", True) and not ignored and consumable:
                self._state.ack_mail([int(entry["seq"]) for entry in queued])

    def execute_directives(
        self, directives: list[dict[str, Any]], *, workspace: str
    ) -> list[str]:
        """Apply every directive, returning the kinds that failed.

        A swallowed exception used to look like success, so the caller ACKed an effect that
        never happened (t18/LEASE). Returning failures keeps the lease un-ACKed.
        """
        failed: list[str] = []
        for directive in directives:
            kind = directive.get("kind")
            try:
                key = self._dedup_key({}, [directive])
                if key and key != getattr(self._journal_ctx, 'key', None):
                    # Inline tools and bind followups receive no queue lease.
                    self._dispatch_stream_item({'workspace': workspace, 'directive': directive}, inline=True)
                    if self._state.directive_status(key) != 'done':
                        failed.append(str(kind))
                    continue
                if kind == "spawn_member":
                    with self._lock_for_member(
                        directive.get('team_id') or directive.get('teamId') or '',
                        directive.get('member_name') or directive.get('memberName') or '',
                    ):
                        self._handle_spawn(directive, workspace=workspace)
                elif kind == "wake_member":
                    if self._delivery_of(directive) == 'assign':
                        self._restore_writers()
                    self._handle_wake_member(directive, workspace=workspace)
                elif kind == "cancel_member":
                    self._handle_cancel_member(directive, workspace=workspace)
                elif kind == "wake_captain":
                    self._handle_wake_captain(directive, workspace=workspace)
            except Exception as exc:  # noqa: BLE001
                failed.append(str(kind))
                _log.warning("Failed executing directive %s: %s", kind, exc)
        return failed

    def _launch_member_turn(
        self,
        *,
        team_id: str,
        captain_session_id: str,
        member_name: str,
        role: str,
        provider: str | None,
        model: str | None,
        reasoning_effort: str | None = None,
        execution_prompt: str | None,
        tool_filter: dict[str, Any] | None,
        goal_prompt: str,
        workspace: str,
        skills_required: list[str] | None = None,
        effective_route: dict[str, Any] | None = None,
    ) -> tuple[str, str | None]:
        with self._lock:
            for sid in self._handles:
                if sid not in self._terminal_reported and self._member_lookup.get(sid, ())[:2] == (team_id, member_name):
                    raise RuntimeError('member already has a live writer')
        if not getattr(self._journal_ctx, 'key', None):
            # Inline responses have no queue lease; still honor a durable writer.
            if any((team, member) == (team_id, member_name)
                   for _, team, member, *_ in self._state.writers()):
                raise RuntimeError('member has a reserved writer')
        goal_len = len(goal_prompt or "")
        if goal_len > _MAX_GOAL_PROMPT_CHARS:
            return (
                "",
                f"prompt_too_long: {goal_len} chars > {_MAX_GOAL_PROMPT_CHARS} "
                f"(task stays Pending; split the objective or raise HERMES_TEAMS_MAX_PROMPT_CHARS)",
            )
        profile_home = self.resolve_captain_profile_home(
            captain_session_id, self._peek_parent_agent(captain_session_id)
        )
        if not profile_home and _multiplex_active():
            return (
                "",
                f"Cannot resolve the profile that owns Captain session {captain_session_id or '<unknown>'!r}; "
                f"refusing to spawn member {member_name!r} outside a profile scope on this multiplexed gateway.",
            )
        with _captain_profile_scope(profile_home):
            return self._launch_member_turn_scoped(
                team_id=team_id,
                captain_session_id=captain_session_id,
                member_name=member_name,
                role=role,
                provider=provider,
                model=model,
                reasoning_effort=reasoning_effort,
                execution_prompt=execution_prompt,
                tool_filter=tool_filter,
                goal_prompt=goal_prompt,
                workspace=workspace,
                skills_required=skills_required,
                effective_route=effective_route,
            )

    def _launch_member_turn_scoped(
        self,
        *,
        team_id: str,
        captain_session_id: str,
        member_name: str,
        role: str,
        provider: str | None,
        model: str | None,
        reasoning_effort: str | None = None,
        execution_prompt: str | None,
        tool_filter: dict[str, Any] | None,
        goal_prompt: str,
        workspace: str,
        skills_required: list[str] | None = None,
        effective_route: dict[str, Any] | None = None,
    ) -> tuple[str, str | None]:
        context_parts = [
            MEMBER_INSTRUCTIONS,
            f"Team ID: {team_id}",
            f"Your member name: {member_name}",
            f"Role: {role}",
        ]
        if workspace:
            context_parts.append(f"Workspace directory: {workspace}")
        if skills_required:
            skill_lines = "\n".join(
                f'- Carga `{name}` con skill_view(name="{name}") antes de empezar.'
                for name in skills_required
            )
            context_parts.append(
                "Required skills (obligatorias; cárgalas con skill_view antes de trabajar):\n"
                + skill_lines
            )
        if execution_prompt:
            context_parts.append(f"Execution instructions:\n{execution_prompt}")
        full_context = "\n\n".join(context_parts)

        parent = self._get_parent_agent(captain_session_id, workspace)
        _ensure_parent_has_agent_teams(parent)
        subagent_id = ""
        launch_started = False
        spawn_error: str | None = None

        clean_effort = reasoning_effort.strip() if isinstance(reasoning_effort, str) and reasoning_effort.strip() else None

        # Hermes /api/models prefixes some model IDs with `@<provider>:` (e.g. `@openai-codex:gpt-6.2-sol`,
        # `@custom:opencode-go-free:hungerg-free`). Upstream provider APIs reject the `@provider:` prefix,
        # so always strip it before calling lifecycle.launch().
        clean_provider = provider.strip() if isinstance(provider, str) and provider.strip() else None
        clean_model = model.strip() if isinstance(model, str) and model.strip() else None
        if clean_model and clean_model.startswith("@") and ":" in clean_model:
            prefix, bare = clean_model[1:].rsplit(":", 1)
            if bare.strip():
                clean_model = bare.strip()
                if not clean_provider and prefix.strip():
                    clean_provider = prefix.strip()

        try:
            lifecycle = getattr(self.ctx, "subagent_lifecycle", None)
            if lifecycle is not None:
                # Comply strictly with Hermes SubagentLaunchRequest validation:
                # - role must be 'leaf' or 'orchestrator'
                # - working_directory and blocked_tools must remain omitted/empty
                meta: dict[str, Any] = {
                    "hermes_agent_teams": True,
                    "team_id": team_id,
                    "member_name": member_name,
                    "team_role": role,
                    "workspace": workspace,
                }
                writer_key = getattr(self._journal_ctx, 'key', None)
                if writer_key:
                    meta['writer_key'] = writer_key
                if clean_effort:
                    meta["reasoning_effort"] = clean_effort
                if effective_route:
                    meta["role_template_id"] = effective_route.get("roleTemplateId") or ""
                    meta["template_revision"] = effective_route.get("templateRevision")
                    meta["route_source"] = effective_route.get("routeSource") or ""
                    meta["resolved_at"] = effective_route.get("resolvedAt") or ""
                    meta["skills_resolved"] = ",".join(effective_route.get("skillsResolved") or [])
                    meta["effective_tool_policy"] = effective_route.get("toolPolicy") or ""
                    meta["captain_route_source"] = effective_route.get("captainSource") or ""
                    meta["effective_route"] = json.dumps(effective_route, ensure_ascii=False)
                req: dict[str, Any] = {
                    "goal": goal_prompt,
                    "context": full_context,
                    "role": "leaf",
                    "metadata": meta,
                }
                if clean_model:
                    req["model"] = clean_model
                if clean_provider:
                    req["provider"] = clean_provider

                try:
                    with self._launch_lock, _maybe_bind_parent(parent), _override_parent_reasoning(parent, clean_effort):
                        launch_started = True
                        handle = lifecycle.launch(req)
                except Exception as first_exc:  # noqa: BLE001
                    if getattr(self._journal_ctx, 'key', None) and launch_started:
                        raise
                    if "no active hermes parent session" in str(first_exc).lower():
                        _log.warning(
                            "Parent session missing for %s/%s; rebuilding fallback parent and retrying launch",
                            team_id,
                            member_name,
                        )
                        parent = _build_fallback_parent_agent(captain_session_id, workspace)
                        if parent is not None:
                            self.remember_captain_agent(captain_session_id, parent)
                            _ensure_parent_has_agent_teams(parent)
                        with self._launch_lock, _maybe_bind_parent(parent), _override_parent_reasoning(parent, clean_effort):
                            handle = lifecycle.launch(req)
                    else:
                        raise

                subagent_id = str(getattr(handle, "subagent_id", "") or "").strip()
                if not subagent_id:
                    raise RuntimeError('launch returned no SID')
                if subagent_id:
                    with self._lock:
                        self._handles[subagent_id] = handle
                        self._terminal_reported.discard(subagent_id)
                        self._member_lookup[subagent_id] = (
                            team_id,
                            member_name,
                            workspace,
                            tool_filter if isinstance(tool_filter, dict) else None,
                            captain_session_id,
                        )
                    _log.info(
                        "Spawned Hermes subagent %s for team=%s member=%s (%s/%s effort=%s)",
                        subagent_id,
                        team_id,
                        member_name,
                        clean_provider or "inherit",
                        clean_model or "inherit",
                        clean_effort or "inherit",
                    )
            else:
                if getattr(self._journal_ctx, 'key', None):
                    raise RuntimeError('durable launch requires lifecycle')
                raw = self.ctx.dispatch_tool(
                    "delegate_task",
                    {
                        "goal": goal_prompt,
                        "context": full_context,
                        "role": role,
                        "background": True,
                    },
                )
                subagent_id = f"delegate-{team_id}-{member_name}-{int(time.time())}"
                _log.debug("delegate_task fallback result for %s: %s", member_name, str(raw)[:200])
        except Exception as exc:  # noqa: BLE001
            if launch_started and getattr(self._journal_ctx, 'key', None):
                raise RuntimeError('launch outcome uncertain; writer retained') from exc
            spawn_error = str(exc)
            _log.warning("Member spawn failed for %s/%s: %s", team_id, member_name, exc)

        return subagent_id, spawn_error

    def _handle_spawn(
        self, d: dict[str, Any], *, workspace: str, journal_key: str | None = None
    ) -> None:
        journal_key = journal_key or getattr(self._journal_ctx, "key", None)
        team_id = str(d.get("team_id") or d.get("teamId") or "")
        captain_sid = str(d.get("captain_session_id") or d.get("captainSessionId") or "")
        member_name = str(d.get("member_name") or d.get("memberName") or "")
        role = str(d.get("role") or "teammate")
        provider = d.get("provider")
        model = d.get("model")
        reasoning_effort = d.get("reasoning_effort") or d.get("reasoningEffort")
        execution_prompt = d.get("execution_prompt") or d.get("executionPrompt")
        initial_prompt = str(d.get("initial_prompt") or d.get("initialPrompt") or "")
        raw_filter = d.get("tool_filter") or d.get("toolFilter")
        identity = self._identity_of(d)

        if journal_key and not self._launch_allowed(d, workspace):
            return
        skills_required: list[str] = []
        effective_route: dict[str, Any] | None = None
        try:
            dispatch = self._resolve_dispatch(
                d,
                team_id=team_id,
                member_name=member_name,
                role=role,
                captain_sid=captain_sid,
                workspace=workspace,
            )
        except role_engine.RoleResolutionError as exc:
            err_text = exc.legacy_error()
            res = self.client.bind_member(
                workspace=workspace,
                team_id=team_id,
                member_name=member_name,
                subagent_id="",
                spawn_error=err_text,
                **identity,
            )
            _log.warning("Spawn blocked for %s/%s: %s", team_id, member_name, err_text)
            if isinstance(res, dict) and not res.get("ignored"):
                dirs = res.get("directives")
                if isinstance(dirs, list) and dirs:
                    self.execute_directives(dirs, workspace=workspace)
            return
        provider = dispatch["provider"]
        model = dispatch["model"]
        reasoning_effort = dispatch["reasoning_effort"]
        execution_prompt = dispatch["execution_prompt"]
        skills_required = dispatch["skills"]
        effective_route = dispatch["effective"]
        tool_filter = dispatch["tool_filter"]
        if dispatch.get("use_legacy_filter"):
            tool_filter, pol_err = self._resolve_tool_filter(raw_filter, team_id, member_name, role)
        else:
            pol_err = None
        if pol_err:
            res = self.client.bind_member(
                workspace=workspace,
                team_id=team_id,
                member_name=member_name,
                subagent_id="",
                spawn_error=pol_err,
                **identity,
            )
            _log.warning("Spawn blocked for %s/%s: %s", team_id, member_name, pol_err)
            if isinstance(res, dict) and not res.get("ignored"):
                dirs = res.get("directives")
                if isinstance(dirs, list) and dirs:
                    self.execute_directives(dirs, workspace=workspace)
            return

        if journal_key:
            # Durable "I am about to launch": a crash before the bind can be told apart from
            # "never launched" (t28/LEASE).
            self._state.reserve_writer(journal_key, team_id, member_name, identity, workspace)
        subagent_id, spawn_error = self._launch_member_turn(
            team_id=team_id,
            captain_session_id=captain_sid,
            member_name=member_name,
            role=role,
            provider=provider,
            model=model,
            reasoning_effort=reasoning_effort,
            execution_prompt=execution_prompt,
            tool_filter=tool_filter,
            goal_prompt=initial_prompt,
            workspace=workspace,
            skills_required=skills_required,
            effective_route=effective_route,
        )
        if subagent_id:
            self._member_runs[subagent_id] = identity
            if journal_key:
                self._remember_runtime(subagent_id, self._handles.get(subagent_id))
        if journal_key:
            # The child exists even if the bind below never reaches the daemon: record its id
            # so the retry adopts it instead of spawning a duplicate.
            self._state.note_directive_progress(
                journal_key, phase="launched", sid=subagent_id or None
            )

        try:
            bind_res = self.client.bind_member(
                workspace=workspace,
                team_id=team_id,
                member_name=member_name,
                subagent_id=subagent_id,
                spawn_error=spawn_error,
                **identity,
            )
        except Exception as exc:  # noqa: BLE001
            # The effect is uncertain *and* the child is already running: fail the journal
            # (never ACK) so the retry reconciles against the durable bind/child evidence.
            raise RuntimeError(f"bind_uncertain: {exc}") from exc
        if journal_key and subagent_id and isinstance(bind_res, dict) and (bind_res.get('ignored') or bind_res.get('status') == 404):
            if self._effect_evidence([d], workspace=workspace) == self.EVIDENCE_SUPERSEDED:
                self._stop_unbound(subagent_id)
                return
        if journal_key and (not isinstance(bind_res, dict) or bind_res.get('ok') is not True):
            raise RuntimeError('spawn bind unconfirmed')
        if isinstance(bind_res, dict) and bind_res.get("ok", True) is False:
            raise RuntimeError(f"bind_uncertain: {bind_res.get('error')}")
        if isinstance(bind_res, dict) and bind_res.get("ignored"):
            if journal_key:
                raise RuntimeError('bind ignored: reconcile order before ACK')
            return
        if journal_key:
            self._state.note_directive_progress(journal_key, phase="bound")
        followups = bind_res.get("directives")
        if isinstance(followups, list) and followups:
            self.execute_directives(followups, workspace=workspace)

    def _handle_wake_member(
        self, d: dict[str, Any], *, workspace: str, journal_key: str | None = None
    ) -> None:
        journal_key = journal_key or getattr(self._journal_ctx, "key", None)
        team_id = str(d.get("team_id") or d.get("teamId") or "")
        member_name = str(d.get("member_name") or d.get("memberName") or "")
        subagent_id = str(d.get("subagent_id") or d.get("subagentId") or "")
        message = str(d.get("message") or "")
        if not message:
            return
        delivery = self._delivery_of(d)
        with self._lock_for_member(team_id, member_name or subagent_id):
            if delivery == "assign":
                self._assign_member_turn(d, workspace=workspace, journal_key=journal_key)
            else:
                self._deliver_member_mail(d, workspace=workspace)

    def _deliver_member_mail(self, d: dict[str, Any], *, workspace: str) -> None:
        """`delivery="mail"`: steer a live turn if possible, else enqueue FIFO. Never launch."""
        team_id = str(d.get("team_id") or d.get("teamId") or "")
        captain_sid = str(d.get("captain_session_id") or d.get("captainSessionId") or "")
        member_name = str(d.get("member_name") or d.get("memberName") or "")
        subagent_id = str(d.get("subagent_id") or d.get("subagentId") or "")
        message = str(d.get("message") or "")
        lifecycle = getattr(self.ctx, "subagent_lifecycle", None)
        with self._lock:
            handle = self._handles.get(subagent_id)

        if d.get("steer") is False:
            self._enqueue_mail(d, workspace=workspace, subagent_id=subagent_id)
            self._notify_delivery_error(
                team_id=team_id,
                member_name=member_name,
                workspace=workspace,
                subagent_id=subagent_id,
                error="steer_disabled",
                detail="message queued in the member's FIFO inbox; no turn was launched",
            )
            return

        if lifecycle is not None and handle is not None:
            steered = False
            profile_home = self.resolve_captain_profile_home(
                captain_sid, self._peek_parent_agent(captain_sid)
            )
            try:
                with _captain_profile_scope(profile_home):
                    parent = self._get_parent_agent(captain_sid, workspace)
                    with _maybe_bind_parent(parent):
                        steered = bool(lifecycle.steer(handle, message))
            except Exception:  # noqa: BLE001
                steered = False
            if steered:
                with self._lock:
                    self._pending_steers[subagent_id] = (dict(d), workspace)
                return
            self._enqueue_mail(d, workspace=workspace, subagent_id=subagent_id)
            self._notify_delivery_error(
                team_id=team_id,
                member_name=member_name,
                workspace=workspace,
                subagent_id=subagent_id,
                error="steer_rejected",
                detail="message queued in the member's FIFO inbox; no turn was launched",
            )
            return

        # No live turn: wait for the next `assign` turn to drain the inbox.
        self._enqueue_mail(d, workspace=workspace, subagent_id=subagent_id)

    def _assign_member_turn(
        self, d: dict[str, Any], *, workspace: str, journal_key: str | None = None
    ) -> None:
        """`delivery="assign"` (scheduler only): cancel/wait, drain inbox, launch exactly one turn."""
        team_id = str(d.get("team_id") or d.get("teamId") or "")
        captain_sid = str(d.get("captain_session_id") or d.get("captainSessionId") or "")
        member_name = str(d.get("member_name") or d.get("memberName") or "")
        subagent_id = str(d.get("subagent_id") or d.get("subagentId") or "")
        message = str(d.get("message") or "")
        identity = self._identity_of(d)

        lifecycle = getattr(self.ctx, "subagent_lifecycle", None)
        with self._lock:
            handle = self._handles.get(subagent_id)
        if journal_key and not self._launch_allowed(d, workspace):
            return
        if subagent_id in self._terminal_pending or subagent_id in self._watchdog_pending:
            raise RuntimeError('previous turn not confirmed terminal')
        if handle is not None and lifecycle is not None:
            try:
                profile_home = self.resolve_captain_profile_home(
                    captain_sid, self._peek_parent_agent(captain_sid)
                )
                with _captain_profile_scope(profile_home):
                    parent = self._get_parent_agent(captain_sid, workspace)
                    with _maybe_bind_parent(parent):
                        lifecycle.cancel(handle)
                        if not self._await_terminal(lifecycle, handle):
                            raise RuntimeError("previous turn still active")
            except Exception as exc:  # noqa: BLE001
                raise RuntimeError("previous turn not confirmed terminal") from exc
            self._state.release_writer(subagent_id)
            with self._lock:
                self._watchdog_pending.pop(subagent_id, None)
                self._handles.pop(subagent_id, None)
                self._handle_times.pop(subagent_id, None)
                self._active_tool_calls.pop(subagent_id, None)
                self._terminal_reported.discard(subagent_id)
                steer_pending = self._pending_steers.pop(subagent_id, None)
            if steer_pending is not None:
                # The canceled turn may never have read the steer: keep it in the inbox.
                steer_d, steer_ws = steer_pending
                self._enqueue_mail(steer_d, workspace=steer_ws or workspace, subagent_id=subagent_id)

        queued = self._state.pending_mail(team_id, member_name)
        goals = [str(e["directive"].get("message") or "").strip() for e in queued]
        goals = [g for g in goals if g]
        if message:
            goals.append(message)
        goal_prompt = "\n\n".join(goals)

        raw_filter = d.get("tool_filter") or d.get("toolFilter")
        role = str(d.get("role") or "teammate")
        try:
            dispatch = self._resolve_dispatch(
                d,
                team_id=team_id,
                member_name=member_name,
                role=role,
                captain_sid=captain_sid,
                workspace=workspace,
            )
        except role_engine.RoleResolutionError as exc:
            err_text = exc.legacy_error()
            self.client.bind_member(
                workspace=workspace,
                team_id=team_id,
                member_name=member_name,
                subagent_id="",
                spawn_error=err_text,
                **identity,
            )
            _log.warning("Assign blocked for %s/%s: %s", team_id, member_name, err_text)
            return
        tool_filter = dispatch["tool_filter"]
        if dispatch.get("use_legacy_filter"):
            tool_filter, pol_err = self._resolve_tool_filter(raw_filter, team_id, member_name, role)
        else:
            pol_err = None
        if pol_err:
            self.client.bind_member(
                workspace=workspace,
                team_id=team_id,
                member_name=member_name,
                subagent_id="",
                spawn_error=pol_err,
                **identity,
            )
            _log.warning("Assign blocked for %s/%s: %s", team_id, member_name, pol_err)
            return

        if journal_key:
            # The previous turn may have taken time to exit; refresh its authority.
            if handle is not None and not self._launch_allowed(d, workspace):
                return
            self._state.reserve_writer(journal_key, team_id, member_name, identity, workspace)
        new_sid, err = self._launch_member_turn(
            team_id=team_id,
            captain_session_id=captain_sid,
            member_name=member_name,
            role=role,
            provider=dispatch["provider"],
            model=dispatch["model"],
            reasoning_effort=dispatch["reasoning_effort"],
            execution_prompt=dispatch["execution_prompt"],
            tool_filter=tool_filter,
            goal_prompt=goal_prompt,
            workspace=workspace,
            skills_required=dispatch["skills"],
            effective_route=dispatch["effective"],
        )
        if new_sid:
            self._member_runs[new_sid] = identity
            if journal_key:
                self._remember_runtime(new_sid, self._handles.get(new_sid))
        if journal_key:
            self._state.note_directive_progress(
                journal_key, phase="launched", sid=new_sid or None
            )
        try:
            res = self.client.bind_member(
                workspace=workspace,
                team_id=team_id,
                member_name=member_name,
                subagent_id=new_sid,
                spawn_error=err,
                **identity,
            )
        except Exception as exc:  # noqa: BLE001
            raise RuntimeError(f"bind_uncertain: {exc}") from exc
        if journal_key and new_sid and isinstance(res, dict) and (res.get('ignored') or res.get('status') == 404):
            if self._effect_evidence([d], workspace=workspace) == self.EVIDENCE_SUPERSEDED:
                self._stop_unbound(new_sid)
                return
        if journal_key and (not isinstance(res, dict) or res.get('ok') is not True):
            raise RuntimeError('assign bind unconfirmed')
        if isinstance(res, dict) and res.get("ok", True) is False:
            raise RuntimeError(f"bind_uncertain: {res.get('error')}")
        ok = not isinstance(res, dict) or res.get("ok", True)
        ignored = isinstance(res, dict) and bool(res.get("ignored"))
        if journal_key and ignored:
            raise RuntimeError('assign ignored: reconcile order before ACK')
        if journal_key and ok and not ignored:
            self._state.note_directive_progress(journal_key, phase="bound")
        # A prompt too long is retryable once the task is split: keep the inbox.
        consumable = bool(new_sid) or (err is not None and not err.startswith("prompt_too_long"))
        if queued and ok and not ignored and consumable:
            self._state.ack_mail([int(e["seq"]) for e in queued])

    def _handle_cancel_member(self, d: dict[str, Any], *, workspace: str) -> None:
        captain_sid = str(d.get("captain_session_id") or d.get("captainSessionId") or "")
        subagent_id = str(d.get("subagent_id") or d.get("subagentId") or "")
        reason = str(d.get("reason") or "cancelled by team orchestrator")
        if not subagent_id:
            raise RuntimeError('cancel without owner SID')
        self._restore_writers()
        exited = self._state.proven_exit(subagent_id)
        if exited:
            team, member, ws, identity = exited
            if ((d.get('team_id') or d.get('teamId')) != team or workspace != ws
                    or (d.get('member_name') or d.get('memberName')) != member
                    or captain_sid != identity.get('captain_session_id')):
                raise RuntimeError('cancel receipt mismatch')
            self._member_runs[subagent_id] = identity
            self._finish_cancel(team, member, ws, subagent_id, d)
            return
        meta = self._member_lookup.get(subagent_id)
        lifecycle = getattr(self.ctx, 'subagent_lifecycle', None)
        if not meta or lifecycle is None:
            raise RuntimeError('cancel owner unavailable')
        team, member, ws, _, captain = meta
        if ((captain_sid and captain_sid != captain) or (workspace and ws != workspace)
                or (d.get('team_id') or d.get('teamId') or team) != team
                or (d.get('member_name') or d.get('memberName') or member) != member):
            raise RuntimeError('cancel owner mismatch')
        with self._lock_for_member(team, member):
            if subagent_id in self._terminal_reported:
                return
            handle = self._handles.get(subagent_id)
            if handle is None:
                # An outbox record is staged only after terminal observation. A
                # revoked idle owner cannot re-bind after restart; reconcile the
                # exact cancellation instead, never inferring exit from absence.
                if (subagent_id in self._state.terminal_outbox()
                        and captain_sid == captain and workspace == ws
                        and (d.get('team_id') or d.get('teamId')) == team
                        and (d.get('member_name') or d.get('memberName')) == member):
                    self._state.begin_cancel(subagent_id, d, '')
                    self._finish_cancel(team, member, ws, subagent_id, d)
                    return
                raise RuntimeError('cancel handle unavailable')
            home = self.resolve_captain_profile_home(captain, self._peek_parent_agent(captain))
            self._state.begin_cancel(subagent_id, d, self._process_witness(handle))
            self._watchdog_pending.setdefault(subagent_id, 'cancel requested')
            with _captain_profile_scope(home), _maybe_bind_parent(self._get_parent_agent(captain, ws)):
                if not self._await_terminal(lifecycle, handle, timeout=0):
                    lifecycle.cancel(handle, reason=reason)
                    if not self._await_terminal(lifecycle, handle):
                        raise RuntimeError('cancel not confirmed terminal')
            if not self._member_runs.get(subagent_id, {}).get('directive_id'):
                raise RuntimeError('cancel has no durable owner identity')
            self._finish_cancel(team, member, ws, subagent_id, d)

    @staticmethod
    def _should_auto_wake_webui(message: str) -> bool:
        """Auto-start a WebUI Captain turn for terminal, escalation, deadlock, or failure milestones."""
        low = message.lower()
        return (
            "have finished" in low
            or "revise staged team plan" in low
            or "escalat" in low
            or "deadlock" in low
            or "spawn error" in low
            or "auto-recovery exhausted" in low
            or "límite de rondas" in low
            or "limite de rondas" in low
        )

    def _wake_captain_via_webui(self, captain_sid: str, message: str, workspace: str = "") -> bool:
        """Trigger a real Captain turn in Hermes WebUI when no gateway runner is active."""
        base = (os.environ.get("HERMES_WEBUI_URL") or "http://127.0.0.1:8787").rstrip("/")
        payload: dict[str, Any] = {
            "session_id": captain_sid,
            "message": message,
            "goal_continuation_id": "",
        }
        if workspace:
            payload["workspace"] = workspace
        req = urllib.request.Request(
            f"{base}/api/chat/start",
            data=json.dumps(payload).encode("utf-8"),
            headers={
                "Content-Type": "application/json",
                "Origin": base,
            },
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=10) as resp:
                if 200 <= resp.status < 300:
                    _log.info("Auto-woke Captain session %s via WebUI /api/chat/start", captain_sid)
                    return True
        except Exception as exc:  # noqa: BLE001
            _log.warning("WebUI Captain auto-wake failed for %s: %s", captain_sid, exc)
        return False

    def _handle_wake_captain(self, d: dict[str, Any], *, workspace: str = "") -> None:
        message = str(d.get("message") or "").strip()
        if not message:
            return
        captain_sid = str(d.get("captain_session_id") or d.get("captainSessionId") or "").strip()
        delivered = False
        try:
            inject = getattr(self.ctx, "inject_message", None)
            if callable(inject):
                delivered = bool(
                    inject(message, session_key=captain_sid) if captain_sid else inject(message)
                )
            elif callable(getattr(self.ctx, "post_message", None)):
                self.ctx.post_message(message)
                delivered = True
        except Exception as exc:  # noqa: BLE001
            _log.debug("Captain wake notification deferred: %s", exc)

        if not delivered and captain_sid and self._should_auto_wake_webui(message):
            self._wake_captain_via_webui(captain_sid, message, workspace=workspace)
