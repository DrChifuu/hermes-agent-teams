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

from .client import StreamConnectionError, StreamUnsupportedError, TeamsDaemonClient
from .prompts import MEMBER_INSTRUCTIONS

_log = logging.getLogger(__name__)

_CAPTAIN_PROFILE_HOME_ATTR = "_agent_teams_profile_home"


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

    def __init__(
        self,
        ctx: Any,
        client: TeamsDaemonClient,
        *,
        host_kind: str | None = None,
    ) -> None:
        self.ctx = ctx
        self.client = client
        self.host_kind: str = (host_kind or _detect_host_runtime()).strip() or "cli"
        self._handles: dict[str, Any] = {}  # subagent_id -> SubagentHandle
        # subagent_id -> (team_id, member_name, workspace, tool_filter, captain_session_id)
        self._member_lookup: dict[str, tuple[str, str, str, dict[str, Any] | None, str]] = {}
        # child_session_id -> subagent_id (populated by subagent_start hook)
        self._session_to_subagent: dict[str, str] = {}
        # Track terminal subagents already reported so we reconcile each handle once.
        self._terminal_reported: set[str] = set()
        # subagent_id -> (wake_directive, workspace) for P2P steers in case the child exits before reading them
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
        self._poller_active: bool = False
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
                oldest = next(iter(self._session_to_subagent))
                self._session_to_subagent.pop(oldest, None)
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
                if candidate in deny or (allow_set is not None and candidate != "tool_call" and candidate not in allow_set):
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
    ) -> dict[str, Any]:
        last_res: dict[str, Any] = {"ok": False}
        for attempt in range(3):
            res = self.client.bind_member(
                workspace=workspace,
                team_id=team_id,
                member_name=member_name,
                subagent_id=subagent_id,
                spawn_error=spawn_error,
            )
            last_res = res if isinstance(res, dict) else {"ok": True}
            if last_res.get("ok", True):
                if not self._poller_active:
                    dirs = last_res.get("directives")
                    if isinstance(dirs, list) and dirs:
                        self.execute_directives(dirs, workspace=workspace)
                return last_res
            if attempt < 2:
                time.sleep(0.25 * (attempt + 1))
        return last_res

    def _cleanup_handle(self, sid: str) -> None:
        with self._lock:
            self._handles.pop(sid, None)
            self._handle_times.pop(sid, None)
            self._active_tool_calls.pop(sid, None)
            self._status_errors.pop(sid, None)
            self._pending_steers.pop(sid, None)
            if len(self._member_lookup) > 256:
                for old_key in list(self._member_lookup.keys())[:-256]:
                    self._member_lookup.pop(old_key, None)
            if len(self._terminal_reported) > 512:
                self._terminal_reported = set(list(self._terminal_reported)[-256:])

    def _dispatch_stream_item(self, item: dict[str, Any]) -> None:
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
        if item_id is not None:
            try:
                self.client.ack_directives([int(item_id)])
            except Exception:  # noqa: BLE001
                pass
        ws = str(item.get("workspace") or "")
        directive = item.get("directive")
        if isinstance(directive, dict):
            self._executor.submit(self.execute_directives, [directive], workspace=ws)
            return
        directives = item.get("directives")
        if isinstance(directives, list):
            valid = [d for d in directives if isinstance(d, dict)]
            if valid:
                self._executor.submit(self.execute_directives, valid, workspace=ws)
            return
        if isinstance(item.get("kind"), str):
            self.execute_directives([item], workspace=ws)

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
                self._boot_synced = True
                global _PROCESS_BOOT_SYNCED
                should_sync = False
                with _BOOT_SYNC_LOCK:
                    if not _PROCESS_BOOT_SYNCED:
                        _PROCESS_BOOT_SYNCED = True
                        should_sync = True
                if should_sync:
                    try:
                        with self._lock:
                            live_ids_set = {
                                sid for sid in self._handles if sid not in self._terminal_reported
                            }
                        lifecycle = getattr(self.ctx, "subagent_lifecycle", None)
                        list_fn = getattr(lifecycle, "list", None) if lifecycle is not None else None
                        if callable(list_fn):
                            try:
                                for item in list_fn() or []:
                                    sid_val = str(
                                        getattr(item, "subagent_id", None)
                                        or (item.get("subagent_id") if isinstance(item, dict) else "")
                                        or ""
                                    ).strip()
                                    if sid_val:
                                        live_ids_set.add(sid_val)
                            except Exception:  # noqa: BLE001
                                pass
                        self.client.recover_teams(
                            active_subagent_ids=sorted(live_ids_set),
                            host=self.host_kind,
                        )
                    except Exception as exc:  # noqa: BLE001
                        _log.debug("hermes-agent-teams boot recovery sync error: %s", exc)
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

    def _reconcile_loop(self) -> None:
        while not self._stop_event.wait(1.5):
            try:
                self._reconcile_handles()
            except Exception as exc:  # noqa: BLE001
                _log.debug("hermes-agent-teams handle reconcile tick error: %s", exc)

    def _reconcile_handles(self) -> None:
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
                    # Do not trigger inactivity timeout while a legitimate long-running tool call
                    # (e.g. Gradle build, Cargo release, emulator/SSH) is actively executing; still
                    # enforce max_turn_limit as a hard ceiling.
                    inactive_exceeded = in_flight_tools <= 0 and (now_mono - last_act_mono) > inactivity_limit
                    turn_exceeded = (now_mono - started_mono) > max_turn_limit
                    if inactive_exceeded or turn_exceeded:
                        _log.warning(
                            "Watchdog timeout for subagent %s (member=%s, idle=%.0fs, total=%.0fs, tools=%d)",
                            sid,
                            member_name,
                            now_mono - last_act_mono,
                            now_mono - started_mono,
                            in_flight_tools,
                        )
                        try:
                            with _maybe_bind_parent(parent):
                                lifecycle.cancel(handle)
                        except Exception:  # noqa: BLE001
                            pass
                        with self._lock:
                            self._terminal_reported.add(sid)
                        self._bind_member_with_retry(
                            workspace=workspace,
                            team_id=team_id,
                            member_name=member_name,
                            subagent_id=sid,
                            spawn_error="Watchdog timeout: subagent unresponsive",
                        )
                        self._cleanup_handle(sid)
                    continue
                if state_name in {"SUCCEEDED", "FAILED", "CANCELLED", "INTERRUPTED"}:
                    with _maybe_bind_parent(parent):
                        res = lifecycle.result(handle)
                    with self._lock:
                        self._terminal_reported.add(sid)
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
                        if not truncated:
                            self._bind_member_with_retry(
                                workspace=workspace,
                                team_id=team_id,
                                member_name=member_name,
                                subagent_id=sid,
                                spawn_error=err_msg or "Subagent execution failed",
                            )
                    else:
                        kind = "cancelled"
                        r_state = state_name.lower()
                        msg = f"Subagente {state_name.lower()}"
                        self._bind_member_with_retry(
                            workspace=workspace,
                            team_id=team_id,
                            member_name=member_name,
                            subagent_id=sid,
                            spawn_error=f"Subagent {state_name.lower()}",
                        )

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
                    if state_name == "FAILED" and truncated and not auto_recovered:
                        self._bind_member_with_retry(
                            workspace=workspace,
                            team_id=team_id,
                            member_name=member_name,
                            subagent_id=sid,
                            spawn_error=err_msg or "Subagent output truncated",
                        )
                    if state_name == "SUCCEEDED" and pending_steer is not None and not auto_recovered:
                        steer_d, steer_ws = pending_steer
                        goal_msg = str(steer_d.get("message") or "").strip()
                        if goal_msg:
                            ws = steer_ws or workspace
                            new_sid, err = self._launch_member_turn(
                                team_id=team_id,
                                captain_session_id=captain_sid,
                                member_name=member_name,
                                role=str(steer_d.get("role") or "teammate"),
                                provider=steer_d.get("provider"),
                                model=steer_d.get("model"),
                                reasoning_effort=steer_d.get("reasoning_effort") or steer_d.get("reasoningEffort"),
                                execution_prompt=steer_d.get("execution_prompt") or steer_d.get("executionPrompt"),
                                tool_filter=steer_d.get("tool_filter") or steer_d.get("toolFilter"),
                                goal_prompt=goal_msg,
                                workspace=ws,
                            )
                            if new_sid or err:
                                self._bind_member_with_retry(
                                    workspace=ws,
                                    team_id=team_id,
                                    member_name=member_name,
                                    subagent_id=new_sid,
                                    spawn_error=err,
                                )
                    self._cleanup_handle(sid)
            except Exception as exc:  # noqa: BLE001
                _log.debug("Reconcile check failed for %s: %s", sid, exc)
                with self._lock:
                    err_cnt = self._status_errors.get(sid, 0) + 1
                    self._status_errors[sid] = err_cnt
                if err_cnt >= 3:
                    with self._lock:
                        self._terminal_reported.add(sid)
                    self._bind_member_with_retry(
                        workspace=workspace,
                        team_id=team_id,
                        member_name=member_name,
                        subagent_id=sid,
                        spawn_error=f"Watchdog: status failed 3x ({exc})",
                    )
                    self._cleanup_handle(sid)

    def execute_directives(self, directives: list[dict[str, Any]], *, workspace: str) -> None:
        for directive in directives:
            kind = directive.get("kind")
            try:
                if kind == "spawn_member":
                    self._handle_spawn(directive, workspace=workspace)
                elif kind == "wake_member":
                    self._handle_wake_member(directive, workspace=workspace)
                elif kind == "cancel_member":
                    self._handle_cancel_member(directive, workspace=workspace)
                elif kind == "wake_captain":
                    self._handle_wake_captain(directive, workspace=workspace)
            except Exception as exc:  # noqa: BLE001
                _log.warning("Failed executing directive %s: %s", kind, exc)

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
    ) -> tuple[str, str | None]:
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
    ) -> tuple[str, str | None]:
        context_parts = [
            MEMBER_INSTRUCTIONS,
            f"Team ID: {team_id}",
            f"Your member name: {member_name}",
            f"Role: {role}",
        ]
        if workspace:
            context_parts.append(f"Workspace directory: {workspace}")
        if execution_prompt:
            context_parts.append(f"Execution instructions:\n{execution_prompt}")
        full_context = "\n\n".join(context_parts)

        parent = self._get_parent_agent(captain_session_id, workspace)
        _ensure_parent_has_agent_teams(parent)
        subagent_id = ""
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
                if clean_effort:
                    meta["reasoning_effort"] = clean_effort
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
                        handle = lifecycle.launch(req)
                except Exception as first_exc:  # noqa: BLE001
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

                subagent_id = str(getattr(handle, "subagent_id", "") or "")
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
            spawn_error = str(exc)
            _log.warning("Member spawn failed for %s/%s: %s", team_id, member_name, exc)

        return subagent_id, spawn_error

    def _handle_spawn(self, d: dict[str, Any], *, workspace: str) -> None:
        team_id = str(d.get("team_id") or d.get("teamId") or "")
        captain_sid = str(d.get("captain_session_id") or d.get("captainSessionId") or "")
        member_name = str(d.get("member_name") or d.get("memberName") or "")
        role = str(d.get("role") or "teammate")
        provider = d.get("provider")
        model = d.get("model")
        reasoning_effort = d.get("reasoning_effort") or d.get("reasoningEffort")
        execution_prompt = d.get("execution_prompt") or d.get("executionPrompt")
        initial_prompt = str(d.get("initial_prompt") or d.get("initialPrompt") or "")
        tool_filter = d.get("tool_filter") or d.get("toolFilter")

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
        )

        bind_res = self.client.bind_member(
            workspace=workspace,
            team_id=team_id,
            member_name=member_name,
            subagent_id=subagent_id,
            spawn_error=spawn_error,
        )
        followups = bind_res.get("directives")
        if isinstance(followups, list) and followups:
            self.execute_directives(followups, workspace=workspace)

    def _handle_wake_member(self, d: dict[str, Any], *, workspace: str) -> None:
        team_id = str(d.get("team_id") or d.get("teamId") or "")
        captain_sid = str(d.get("captain_session_id") or d.get("captainSessionId") or "")
        member_name = str(d.get("member_name") or d.get("memberName") or "")
        subagent_id = str(d.get("subagent_id") or d.get("subagentId") or "")
        message = str(d.get("message") or "")
        if not message:
            return

        profile_home = self.resolve_captain_profile_home(
            captain_sid, self._peek_parent_agent(captain_sid)
        )
        lifecycle = getattr(self.ctx, "subagent_lifecycle", None)
        with self._lock:
            handle = self._handles.get(subagent_id)

        # A WakeMember carrying a new `task_id` + `attempt_id` is emitted right after the worker
        # completed its previous task while its old turn is still exiting. Never `steer()` a new
        # task assignment into a dying turn (Hermes drops the steer when the old turn finishes its
        # final reply); always launch a clean fresh turn with history=0 for the new task.
        is_new_task_assignment = bool(
            (d.get("task_id") or d.get("taskId"))
            and (d.get("attempt_id") or d.get("attemptId"))
        )

        # 1. For live P2P messages (not a new task assignment), steer an actively running child.
        if not is_new_task_assignment and lifecycle is not None and handle is not None:
            try:
                with _captain_profile_scope(profile_home):
                    parent = self._get_parent_agent(captain_sid, workspace)
                    with _maybe_bind_parent(parent):
                        if lifecycle.steer(handle, message):
                            with self._lock:
                                self._pending_steers[subagent_id] = (dict(d), workspace)
                            return
            except Exception:  # noqa: BLE001
                pass

        # 2. Launch a fresh turn for this member (new task assignment or previously finished turn)
        #    on the same team/role/model/effort and re-bind its new subagent_id.
        new_sid, err = self._launch_member_turn(
            team_id=team_id,
            captain_session_id=captain_sid,
            member_name=member_name,
            role=str(d.get("role") or "teammate"),
            provider=d.get("provider"),
            model=d.get("model"),
            reasoning_effort=d.get("reasoning_effort") or d.get("reasoningEffort"),
            execution_prompt=d.get("execution_prompt") or d.get("executionPrompt"),
            tool_filter=d.get("tool_filter") or d.get("toolFilter"),
            goal_prompt=message,
            workspace=workspace,
        )
        if new_sid or err:
            self.client.bind_member(
                workspace=workspace,
                team_id=team_id,
                member_name=member_name,
                subagent_id=new_sid,
                spawn_error=err,
            )

    def _handle_cancel_member(self, d: dict[str, Any], *, workspace: str) -> None:
        captain_sid = str(d.get("captain_session_id") or d.get("captainSessionId") or "")
        subagent_id = str(d.get("subagent_id") or d.get("subagentId") or "")
        reason = str(d.get("reason") or "cancelled by team orchestrator")
        if not subagent_id:
            return

        profile_home = self.resolve_captain_profile_home(
            captain_sid, self._peek_parent_agent(captain_sid)
        )
        lifecycle = getattr(self.ctx, "subagent_lifecycle", None)
        with self._lock:
            handle = self._handles.get(subagent_id)

        if lifecycle is not None and handle is not None:
            try:
                with _captain_profile_scope(profile_home):
                    parent = self._get_parent_agent(captain_sid, workspace)
                    with _maybe_bind_parent(parent):
                        lifecycle.cancel(handle, reason=reason)
                return
            except Exception:  # noqa: BLE001
                pass

        try:
            self.ctx.dispatch_tool(
                "delegate_task",
                {"action": "stop", "subagent_id": subagent_id},
            )
        except Exception as exc:  # noqa: BLE001
            _log.debug("Cancel fallback for %s: %s", subagent_id, exc)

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
