"""Zero-dependency loopback HTTP client to the Rust hermes-teamsd daemon."""

from __future__ import annotations

import http.client
import json
import os
import threading
import urllib.parse
from collections.abc import Iterator
from pathlib import Path
from typing import Any

EXTENSION_ID = "hermes-agent-teams"

# Cached sidecar token: (resolved_path_str, mtime_ns, size, token_value)
_token_cache_lock = threading.Lock()
_token_cache: tuple[str, int, int, str] | None = None

_RECONNECT_ERRORS = (
    http.client.RemoteDisconnected,
    http.client.BadStatusLine,
    http.client.CannotSendRequest,
    http.client.ResponseNotReady,
    BrokenPipeError,
    ConnectionResetError,
)


class StreamUnsupportedError(Exception):
    """Raised when the daemon does not support SSE directive streaming (404/405)."""

    def __init__(self, status: int, message: str = "") -> None:
        self.status = status
        super().__init__(message or f"SSE stream unsupported (HTTP {status})")


class StreamConnectionError(Exception):
    """Raised when the SSE directive stream fails or disconnects."""

    def __init__(self, message: str, status: int | None = None) -> None:
        self.status = status
        super().__init__(message)


def resolve_sidecar_token() -> str | None:
    """Resolve Hermes WebUI token-v1 secret in the exact documented precedence order.

    Caches the token by ``(path, mtime_ns, size)`` to avoid disk reads on every request.
    """
    global _token_cache
    candidates: list[Path] = []
    if explicit := os.environ.get("HERMES_EXT_SIDECAR_TOKEN_FILE", "").strip():
        candidates.append(Path(explicit))
    if state_dir := os.environ.get("HERMES_WEBUI_STATE_DIR", "").strip():
        candidates.append(Path(state_dir) / "sidecar-auth" / f"{EXTENSION_ID}.token")
    if hermes_home := os.environ.get("HERMES_HOME", "").strip():
        candidates.append(Path(hermes_home) / "webui" / "sidecar-auth" / f"{EXTENSION_ID}.token")
    candidates.append(Path.home() / ".hermes" / "webui" / "sidecar-auth" / f"{EXTENSION_ID}.token")

    for path in candidates:
        try:
            st = path.stat()
        except OSError:
            continue
        if not path.is_file():
            continue
        path_key = str(path)
        with _token_cache_lock:
            if (
                _token_cache is not None
                and _token_cache[0] == path_key
                and _token_cache[1] == st.st_mtime_ns
                and _token_cache[2] == st.st_size
            ):
                return _token_cache[3]
        try:
            val = path.read_text(encoding="utf-8").strip()
        except OSError:
            continue
        if val:
            with _token_cache_lock:
                _token_cache = (path_key, st.st_mtime_ns, st.st_size, val)
            return val
    return None


def clear_token_cache() -> None:
    """Clear the sidecar token stat cache (useful in tests)."""
    global _token_cache
    with _token_cache_lock:
        _token_cache = None


class TeamsDaemonClient:
    """Thin persistent HTTP/1.1 keep-alive JSON & SSE client for local `hermes-teamsd`."""

    def __init__(self, base_url: str = "http://127.0.0.1:17890", timeout: float = 10.0) -> None:
        self.base_url = base_url.rstrip("/")
        self.timeout = timeout
        parsed = urllib.parse.urlsplit(self.base_url)
        self._scheme = parsed.scheme or "http"
        self._host = parsed.hostname or "127.0.0.1"
        self._port = parsed.port or (443 if self._scheme == "https" else 80)
        self._base_path = parsed.path.rstrip("/")
        self._local = threading.local()

    def _new_connection(self, timeout: float | None = None) -> http.client.HTTPConnection:
        t = self.timeout if timeout is None else timeout
        if self._scheme == "https":
            return http.client.HTTPSConnection(self._host, self._port, timeout=t)
        return http.client.HTTPConnection(self._host, self._port, timeout=t)

    def _get_connection(self) -> http.client.HTTPConnection:
        conn: http.client.HTTPConnection | None = getattr(self._local, "conn", None)
        if conn is None:
            conn = self._new_connection()
            self._local.conn = conn
        return conn

    def _reset_connection(self) -> None:
        conn: http.client.HTTPConnection | None = getattr(self._local, "conn", None)
        self._local.conn = None
        if conn is not None:
            try:
                conn.close()
            except Exception:  # noqa: BLE001
                pass

    def close(self) -> None:
        """Close the current thread's persistent HTTP connection, if any."""
        self._reset_connection()

    def _headers(self, *, accept: str = "application/json", content_type: str | None = "application/json") -> dict[str, str]:
        headers = {
            "Accept": accept,
            "Connection": "keep-alive",
        }
        if content_type:
            headers["Content-Type"] = content_type
        if token := resolve_sidecar_token():
            headers["X-Hermes-Sidecar-Token"] = token
        return headers

    def _request(self, method: str, path: str, body: dict[str, Any] | None = None) -> dict[str, Any]:
        full_path = f"{self._base_path}{path}"
        data = json.dumps(body).encode("utf-8") if body is not None else None
        headers = self._headers()

        last_exc: Exception | None = None
        for attempt in range(2):
            conn = self._get_connection()
            try:
                conn.request(method, full_path, body=data, headers=headers)
                resp = conn.getresponse()
                raw_bytes = resp.read()
                status = resp.status
                reason = resp.reason
                if resp.will_close:
                    self._reset_connection()
                raw = raw_bytes.decode("utf-8", errors="replace")
                if 200 <= status < 300:
                    return json.loads(raw) if raw.strip() else {"ok": True}
                try:
                    parsed = json.loads(raw)
                    err = parsed.get("error", raw) if isinstance(parsed, dict) else raw
                    return {"ok": False, "status": status, "error": err}
                except json.JSONDecodeError:
                    return {"ok": False, "status": status, "error": raw or f"HTTP {status} {reason}"}
            except _RECONNECT_ERRORS as exc:
                last_exc = exc
                self._reset_connection()
                if attempt == 0:
                    continue
                return {"ok": False, "error": f"hermes-teamsd unreachable at {self.base_url}: {exc}"}
            except Exception as exc:  # noqa: BLE001
                self._reset_connection()
                return {"ok": False, "error": f"hermes-teamsd unreachable at {self.base_url}: {exc}"}

        return {"ok": False, "error": f"hermes-teamsd unreachable at {self.base_url}: {last_exc}"}

    def iter_directive_stream(
        self,
        workspace: str | None = None,
        *,
        host: str | None = None,
        stop_event: threading.Event | None = None,
        read_timeout: float = 5.0,
    ) -> Iterator[dict[str, Any]]:
        """Stream directive envelopes over SSE (`GET /api/v1/directives/stream`).

        Uses a dedicated HTTP/1.1 connection so it never contends with regular JSON requests.
        Raises `StreamUnsupportedError` on HTTP 404/405 so callers can fall back to `/poll`.
        """
        params: list[str] = []
        if workspace:
            params.append(f"workspace={urllib.parse.quote(workspace)}")
        if host:
            params.append(f"host={urllib.parse.quote(host)}")
        qs = f"?{'&'.join(params)}" if params else ""
        full_path = f"{self._base_path}/api/v1/directives/stream{qs}"
        headers = self._headers(accept="text/event-stream", content_type=None)
        headers["Cache-Control"] = "no-cache"

        conn = self._new_connection(timeout=read_timeout)
        done_event = threading.Event()
        watcher: threading.Thread | None = None
        try:
            conn.request("GET", full_path, headers=headers)
            resp = conn.getresponse()
            if resp.status in (404, 405):
                resp.read()
                raise StreamUnsupportedError(resp.status)
            if resp.status != 200:
                body = resp.read().decode("utf-8", errors="replace")
                raise StreamConnectionError(
                    f"SSE stream returned HTTP {resp.status}: {body or resp.reason}",
                    status=resp.status,
                )

            # Switch socket to blocking mode after headers so SocketIO never poisons
            # itself with `_timeout_occurred` during idle periods (e.g. > read_timeout).
            sock = conn.sock or getattr(getattr(resp.fp, "raw", None), "_sock", None)
            if sock is not None:
                sock.settimeout(None)

            if stop_event is not None:
                def _watch_stop() -> None:
                    while not done_event.is_set():
                        if stop_event.wait(0.2):
                            try:
                                if sock is not None:
                                    sock.close()
                            except Exception:  # noqa: BLE001
                                pass
                            try:
                                conn.close()
                            except Exception:  # noqa: BLE001
                                pass
                            return

                watcher = threading.Thread(target=_watch_stop, name="hat-sse-stop-watcher", daemon=True)
                watcher.start()

            event_name = "message"
            data_lines: list[str] = []

            while stop_event is None or not stop_event.is_set():
                raw_line = resp.readline()
                if not raw_line:
                    # Server closed the stream cleanly.
                    break
                line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
                if not line:
                    if data_lines:
                        payload_str = "\n".join(data_lines)
                        data_lines.clear()
                        try:
                            parsed = json.loads(payload_str)
                        except json.JSONDecodeError:
                            event_name = "message"
                            continue
                        if isinstance(parsed, dict):
                            if event_name and event_name != "message" and "_event" not in parsed:
                                parsed.setdefault("_event", event_name)
                            yield parsed
                    event_name = "message"
                    continue
                if line.startswith(":"):
                    continue
                if line.startswith("event:"):
                    event_name = line[6:].strip() or "message"
                elif line.startswith("data:"):
                    val = line[5:]
                    if val.startswith(" "):
                        val = val[1:]
                    data_lines.append(val)
        except (StreamUnsupportedError, StreamConnectionError):
            raise
        except Exception as exc:  # noqa: BLE001
            if stop_event is not None and stop_event.is_set():
                return
            raise StreamConnectionError(f"SSE stream error: {exc}") from exc
        finally:
            done_event.set()
            try:
                conn.close()
            except Exception:  # noqa: BLE001
                pass
            if watcher is not None:
                try:
                    watcher.join(timeout=0.5)
                except Exception:  # noqa: BLE001
                    pass

    def health(self) -> dict[str, Any]:
        return self._request("GET", "/health")

    def dispatch_tool(
        self,
        tool_name: str,
        args: dict[str, Any],
        *,
        workspace: str,
        actor: str = "captain",
    ) -> dict[str, Any]:
        return self._request(
            "POST",
            f"/api/v1/tools/{urllib.parse.quote(tool_name, safe='')}",
            {"workspace": workspace, "actor": actor, "args": args},
        )

    def bind_member(
        self,
        *,
        workspace: str,
        team_id: str,
        member_name: str,
        subagent_id: str,
        spawn_error: str | None = None,
        captain_session_id: str | None = None,
        task_id: str | None = None,
        attempt_id: str | None = None,
        run_id: str | None = None,
        directive_id: str | None = None,
        previous_subagent_id: str | None = None,
        terminal: bool = False,
    ) -> dict[str, Any]:
        """Bind a live subagent to a member.

        The run identity (`runId`/`taskId`/`attemptId`/`captainSessionId`) is optional so a
        legacy daemon keeps receiving the historical payload; when present the daemon can
        reject stale or cross-session callbacks instead of mutating state (CONTRATO §3).
        `directiveId` adds the replay fence: the daemon records the bind proof per order and
        answers `already_bound`/`replayed_directive` instead of rebinding (t24/B1, t26).
        """
        payload: dict[str, Any] = {
            "workspace": workspace,
            "teamId": team_id,
            "memberName": member_name,
            "subagentId": subagent_id,
        }
        if spawn_error:
            payload["spawnError"] = spawn_error
        if captain_session_id:
            payload["captainSessionId"] = captain_session_id
        if task_id:
            payload["taskId"] = task_id
        if attempt_id:
            payload["attemptId"] = attempt_id
        if run_id:
            payload["runId"] = run_id
        if directive_id:
            payload["directiveId"] = directive_id
        if terminal:
            payload["terminal"] = True
        if previous_subagent_id:
            payload["previousSubagentId"] = previous_subagent_id
        return self._request("POST", "/api/v1/members/bind", payload)

    def poll_directives(
        self,
        workspace: str | None = None,
        *,
        host: str | None = None,
        lease_ms: int = 60_000,
    ) -> list[dict[str, Any]]:
        params: list[str] = []
        if workspace:
            params.append(f"workspace={urllib.parse.quote(workspace)}")
        if host:
            params.append(f"host={urllib.parse.quote(host)}")
        # Always lease: a drained directive is lost if the process dies before applying it
        # (t18/LEASE). The lease expires on its own and the daemon re-delivers.
        params.append(f"lease_ms={int(lease_ms)}")
        qs = f"?{'&'.join(params)}"
        res = self._request("GET", f"/api/v1/directives/poll{qs}")
        items = res.get("directives")
        return items if isinstance(items, list) else []

    def ack_directives(self, ids: list[int]) -> dict[str, Any]:
        clean = [int(i) for i in ids if i is not None]
        if not clean:
            return {"ok": True, "acked": 0}
        return self._request("POST", "/api/v1/directives/ack", {"ids": clean})

    def health(self) -> dict[str, Any]:
        """Daemon `/health` (no auth): carries the per-boot `instanceId` (t28/RECOVERY)."""
        return self._request("GET", "/health", None)

    def recover_teams(
        self,
        *,
        workspace: str | None = None,
        team_id: str | None = None,
        active_subagent_ids: list[str] | None = None,
        host: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {}
        if workspace:
            payload["workspace"] = workspace
        if team_id:
            payload["teamId"] = team_id
        if active_subagent_ids is not None:
            payload["activeSubagentIds"] = list(active_subagent_ids)
        if host:
            payload["host"] = host
        return self._request("POST", "/api/v1/recover", payload)

    def report_activity(
        self,
        *,
        team_id: str,
        member: str,
        kind: str,
        summary: str,
        workspace: str | None = None,
        subagent_id: str | None = None,
        tool: str | None = None,
        detail: str | None = None,
        status: str | None = None,
        duration_ms: int | None = None,
        runtime_state: str | None = None,
        error: str | None = None,
        truncated: bool = False,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "teamId": team_id,
            "member": member,
            "kind": kind,
            "summary": summary[:400],
        }
        if workspace:
            payload["workspace"] = workspace
        if subagent_id:
            payload["subagentId"] = subagent_id
        if tool:
            payload["tool"] = tool
        if detail:
            payload["detail"] = detail[:600]
        if status:
            payload["status"] = status
        if duration_ms is not None:
            payload["durationMs"] = int(max(0, duration_ms))
        if runtime_state:
            payload["runtimeState"] = runtime_state
        if error:
            payload["error"] = error[:400]
        if truncated:
            payload["truncated"] = True
        return self._request("POST", "/api/v1/activity", payload)

    # ---------------------------------------------------------- roles (PLAN r2)

    @staticmethod
    def _profile_query(profile: str | None) -> str:
        return f"?profile={urllib.parse.quote(profile, safe='')}" if profile else ""

    def list_roles(self, profile: str | None = None) -> dict[str, Any]:
        return self._request("GET", f"/api/v1/roles{self._profile_query(profile)}")

    def get_role(self, role_id: str, profile: str | None = None) -> dict[str, Any]:
        """Return the daemon response containing the role, or an explicit error envelope."""
        res = self.list_roles(profile=profile)
        if not res.get("ok"):
            return res
        roles = res.get("roles")
        if isinstance(roles, list):
            for role in roles:
                if isinstance(role, dict) and role.get("id") == role_id:
                    return {"ok": True, "role": role, "revision": res.get("revision")}
        return {
            "ok": False,
            "status": 404,
            "error": {
                "code": "role_not_found",
                "message": f"role_template_not_found: {role_id}",
                "details": {"roleTemplateId": role_id},
            },
        }

    def put_role(self, role_id: str, template: dict[str, Any], profile: str | None = None) -> dict[str, Any]:
        return self._request(
            "PUT", f"/api/v1/roles/{urllib.parse.quote(role_id, safe='')}{self._profile_query(profile)}", template
        )

    def delete_role(self, role_id: str, profile: str | None = None) -> dict[str, Any]:
        return self._request(
            "DELETE", f"/api/v1/roles/{urllib.parse.quote(role_id, safe='')}{self._profile_query(profile)}"
        )

    def validate_role(self, candidate: dict[str, Any], profile: str | None = None) -> dict[str, Any]:
        return self._request("POST", f"/api/v1/roles/validate{self._profile_query(profile)}", candidate)

    def list_team_templates(self, profile: str | None = None) -> dict[str, Any]:
        return self._request("GET", f"/api/v1/team-templates{self._profile_query(profile)}")

    def upsert_team_template(
        self, template_id: str, template: dict[str, Any], profile: str | None = None
    ) -> dict[str, Any]:
        return self._request(
            "PUT",
            f"/api/v1/team-templates/{urllib.parse.quote(template_id, safe='')}{self._profile_query(profile)}",
            template,
        )

    def delete_team_template(self, template_id: str, profile: str | None = None) -> dict[str, Any]:
        return self._request(
            "DELETE",
            f"/api/v1/team-templates/{urllib.parse.quote(template_id, safe='')}{self._profile_query(profile)}",
        )

    def validate_team_template(
        self, candidate: dict[str, Any], profile: str | None = None
    ) -> dict[str, Any]:
        return self._request(
            "POST", f"/api/v1/team-templates/validate{self._profile_query(profile)}", candidate
        )

    def policy_filters(self) -> dict[str, Any]:
        res = self._request("GET", "/api/v1/policies")
        policies = res.get("policies")
        return policies if res.get("ok") and isinstance(policies, dict) else {}

    def update_captain_route(
        self,
        *,
        workspace: str,
        team_id: str,
        captain_session_id: str,
        provider: str,
        model: str,
        reasoning_effort: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "workspace": workspace,
            "teamId": team_id,
            "captainSessionId": captain_session_id,
            "provider": provider,
            "model": model,
        }
        if reasoning_effort:
            payload["reasoningEffort"] = reasoning_effort
        return self._request("POST", "/api/v1/team/captain-route", payload)

    def report_effective_route(
        self,
        *,
        workspace: str,
        team_id: str,
        member_name: str,
        effective_route: dict[str, Any],
        captain_session_id: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "workspace": workspace,
            "teamId": team_id,
            "memberName": member_name,
            "effectiveRoute": effective_route,
        }
        if captain_session_id:
            payload["captainSessionId"] = captain_session_id
        return self._request("POST", "/api/v1/member/effective-route", payload)
