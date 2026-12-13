"""Aggressive E2E test suite against the real hermes-teamsd binary.

Exercises all 14 TOOL_SCHEMAS tools via register(ctx), all WebUI/Daemon HTTP+SSE
endpoints, security guards, review escalation, DAG deadlock, halt->update->resume,
and live multi-process host isolation (webui vs gateway vs cli).
"""

from __future__ import annotations

import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from unittest import mock

import re
import shutil

REPO_ROOT = Path(os.environ.get("FERRIS_SOURCE_ROOT", Path(__file__).resolve().parents[2]))
PLUGIN_DIR = Path(__file__).resolve().parent.parent


def _resolve_daemon_bin() -> Path:
    path = Path(os.environ["HERMES_TEAMS_BIN"]).resolve()
    # El paquete se identifica por SHA-256; el sufijo de ronda cambia entre integraciones.
    if not re.fullmatch(r'hermes-teamsd-arm64-t\d+', path.name) or path.parent.name != 'paquete':
        raise RuntimeError('only the isolated packaged candidate may run')
    return path


DAEMON_BIN = _resolve_daemon_bin()

import importlib.util

if "hermes_teams_plugin" not in sys.modules:
    _spec = importlib.util.spec_from_file_location(
        "hermes_teams_plugin",
        PLUGIN_DIR / "__init__.py",
        submodule_search_locations=[str(PLUGIN_DIR)],
    )
    assert _spec is not None and _spec.loader is not None
    plugin_mod = importlib.util.module_from_spec(_spec)
    sys.modules["hermes_teams_plugin"] = plugin_mod
    _spec.loader.exec_module(plugin_mod)
else:
    plugin_mod = sys.modules["hermes_teams_plugin"]

from hermes_teams_plugin.client import TeamsDaemonClient  # noqa: E402
from hermes_teams_plugin.schemas import TOOL_SCHEMAS  # noqa: E402
from hermes_teams_plugin.subagent_bridge import SubagentBridge  # noqa: E402


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _http_json(
    base_url: str,
    method: str,
    path: str,
    body: dict | None = None,
    timeout: float = 5.0,
) -> tuple[int, dict]:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Content-Type": "application/json"} if data is not None else {}
    req = urllib.request.Request(
        f"{base_url}{path}", data=data, headers=headers, method=method
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8")
            return resp.status, json.loads(raw) if raw else {}
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(raw) if raw else {}
        except Exception:
            parsed = {"raw": raw}
        return exc.code, parsed


class _FakeCtx:
    def __init__(self, config: dict, child: bool = False):
        self._config = dict(config)
        self._child = child
        self.tools: dict[str, dict] = {}
        self.hooks: dict[str, list] = {}

    def in_delegated_child(self) -> bool:
        return self._child

    def get_config(self, key: str, default=None):
        return self._config.get(key, default)

    def register_tool(self, name, toolset, schema, handler, check_fn=None, **kwargs):
        self.tools[name] = {
            "toolset": toolset,
            "schema": schema,
            "handler": handler,
            "check_fn": check_fn,
        }

    def register_hook(self, event, fn):
        self.hooks.setdefault(event, []).append(fn)

    def register_command(self, name, handler, description="", **kwargs):
        pass


def _poll_lease_ack(base_url: str, workspace: str, host: str | None = None) -> dict:
    """Poll with a short lease, ACK every delivered id, and return the payload.

    Poll is lease-based (CONTRATO §5), so a test that polls twice must settle the first
    delivery or the second poll would be blocked by the outstanding lease.
    """
    qs = f"workspace={urllib.parse.quote(workspace)}"
    if host:
        qs += f"&host={urllib.parse.quote(host)}"
    st, body = _http_json(base_url, "GET", f"/api/v1/directives/poll?{qs}")
    ids = [d.get("id") for d in body.get("directives", []) if d.get("id") is not None]
    if st == 200 and ids:
        _http_json(base_url, "POST", "/api/v1/directives/ack", {"ids": ids})
    return body


def _extract_team(body: dict) -> dict:
    if isinstance(body.get("team"), dict):
        return body["team"]
    if isinstance(body.get("snapshot"), dict):
        return body["snapshot"]
    if isinstance(body.get("teamId"), str):
        out = dict(body)
        out.setdefault("id", body["teamId"])
        return out
    raise KeyError(f"No team/snapshot in response: {body}")


def _call_tool(ctx: _FakeCtx, name: str, args: dict, session_id: str = "cap-1", **extra) -> dict:
    handler = ctx.tools[name]["handler"]
    raw = handler(args, session_id=session_id, **extra)
    return json.loads(raw) if isinstance(raw, str) else raw


class TestE2EAllTools(unittest.TestCase):
    daemon_proc: subprocess.Popen | None = None
    tmpdir: tempfile.TemporaryDirectory | None = None
    workspace: str = ""
    base_url: str = ""

    @classmethod
    def setUpClass(cls) -> None:
        if not DAEMON_BIN.is_file():
            raise unittest.SkipTest(f"Missing daemon binary: {DAEMON_BIN}")
        cls.tmpdir = tempfile.TemporaryDirectory(prefix="hat-e2e-")
        cls.workspace = os.path.join(cls.tmpdir.name, "ws")
        os.makedirs(cls.workspace, exist_ok=True)
        hermes_home = os.path.join(cls.tmpdir.name, "hermes_home")
        os.makedirs(hermes_home, exist_ok=True)
        port = _free_port()
        cls.base_url = f"http://127.0.0.1:{port}"
        env = os.environ.copy()
        env.update(
            {
                "HERMES_TEAMS_HOST": "127.0.0.1",
                "HERMES_TEAMS_PORT": str(port),
                "HERMES_TEAMS_DEFAULT_WORKSPACE": cls.workspace,
                "HERMES_TEAMS_AUTH": "none",
                "HERMES_HOME": hermes_home,
                "RUST_LOG": "warn",
            }
        )
        cls.daemon_proc = subprocess.Popen(
            [str(DAEMON_BIN)],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        deadline = time.time() + 10.0
        while time.time() < deadline:
            try:
                status, body = _http_json(cls.base_url, "GET", "/health", timeout=1.0)
                if status == 200 and body.get("ok"):
                    return
            except Exception:
                time.sleep(0.1)
        out, err = cls.daemon_proc.communicate(timeout=2)
        raise RuntimeError(
            f"hermes-teamsd failed to start: stdout={out!r} stderr={err!r}"
        )

    @classmethod
    def tearDownClass(cls) -> None:
        if cls.daemon_proc is not None:
            cls.daemon_proc.terminate()
            try:
                cls.daemon_proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                cls.daemon_proc.kill()
                cls.daemon_proc.wait(timeout=2)
            for pipe in (cls.daemon_proc.stdout, cls.daemon_proc.stderr):
                if pipe is not None:
                    pipe.close()
        if cls.tmpdir is not None:
            cls.tmpdir.cleanup()

    def _register_plugin(self, host_id: str = "webui", auto_poll=False) -> tuple[_FakeCtx, SubagentBridge]:
        ctx = _FakeCtx(
            {
                "sidecar_url": self.base_url,
                "auto_poll_directives": auto_poll,
                "default_workspace": self.workspace,
            }
        )
        with mock.patch.dict(os.environ, {"HERMES_TEAMS_HOST_ID": host_id}, clear=False):
            with mock.patch.object(os, "getcwd", return_value=self.workspace):
                plugin_mod.register(ctx)
        # Retrieve the bridge from the registered handler closure or module helper
        return ctx, plugin_mod._ACTIVE_BRIDGE  # type: ignore[attr-defined]

    def test_01_catalog_and_all_14_schemas(self) -> None:
        ctx = _FakeCtx(
            {
                "sidecar_url": self.base_url,
                "auto_poll_directives": False,
                "default_workspace": self.workspace,
            }
        )
        with mock.patch.dict(os.environ, {"HERMES_TEAMS_HOST_ID": "webui"}, clear=False):
            plugin_mod.register(ctx)
        self.assertEqual(len(TOOL_SCHEMAS), 14)
        self.assertEqual(set(ctx.tools.keys()), set(TOOL_SCHEMAS.keys()))
        # Verify every tool is recognized by daemon (never returns "unknown tool")
        for tool_name in TOOL_SCHEMAS:
            res = _call_tool(ctx, tool_name, {"teamId": "nonexistent-team"}, session_id="cap-cat")
            err = str(res.get("error", "")).lower()
            self.assertNotIn("unknown tool", err, f"Tool {tool_name} returned unknown tool: {res}")

    def test_02_full_lifecycle_all_14_tools(self) -> None:
        ctx = _FakeCtx(
            {
                "sidecar_url": self.base_url,
                "auto_poll_directives": False,
                "default_workspace": self.workspace,
            }
        )
        with mock.patch.dict(os.environ, {"HERMES_TEAMS_HOST_ID": "webui"}, clear=False):
            with mock.patch.object(os, "getcwd", return_value=self.workspace):
                plugin_mod.register(ctx)

        with mock.patch.object(os, "getcwd", return_value=self.workspace):
            # 1. agent_teams_create: path traversal name is safely slugified (no .. or /)
            bad = _call_tool(ctx, "agent_teams_create", {"name": "../evil"})
            if bad.get("ok"):
                self.assertNotIn("..", bad.get("teamId", ""))
                self.assertNotIn("/", bad.get("teamId", ""))
                _call_tool(ctx, "agent_teams_delete", {"teamId": bad["teamId"]})

            # Path traversal on inbox endpoint must be rejected (400)
            st_trav, _ = _http_json(
                self.base_url,
                "GET",
                f"/api/v1/inbox?team_id=../evil&agent=../../etc/passwd&workspace={urllib.parse.quote(self.workspace)}",
            )
            self.assertEqual(st_trav, 400, f"inbox path traversal should return 400, got {st_trav}")

            # Create manual staged team
            created = _call_tool(
                ctx,
                "agent_teams_create",
                {
                    "name": "e2e-alpha",
                    "description": "Initial E2E goal",
                    "approval": "manual",
                    "members": [
                        {"name": "builder", "role": "engineer", "toolPolicy": "coding"},
                        {"name": "checker", "role": "reviewer", "toolPolicy": "readonly"},
                    ],
                    "tasks": [
                        {"id": "t1", "subject": "Build feature", "assignee": "builder", "kind": "work"},
                    ],
                },
            )
            self.assertTrue(created.get("ok"), f"create failed: {created}")
            team = _extract_team(created)
            team_id = team["id"]
            self.assertEqual(team.get("phase"), "staged")

            # Duplicate name rejected
            dup = _call_tool(ctx, "agent_teams_create", {"name": "e2e-alpha"})
            self.assertFalse(dup.get("ok"), f"Duplicate team should fail: {dup}")

            # 2. agent_teams_edit_plan while staged
            edited = _call_tool(
                ctx,
                "agent_teams_edit_plan",
                {
                    "teamId": team_id,
                    "description": "Updated E2E goal",
                    "members": [
                        {"name": "builder", "role": "engineer", "toolPolicy": "coding"},
                        {"name": "checker", "role": "reviewer", "toolPolicy": "readonly"},
                    ],
                    "tasks": [
                        {"id": "t1", "subject": "Build feature", "assignee": "builder", "kind": "work"},
                        {
                            "id": "t2",
                            "subject": "Review feature",
                            "assignee": "checker",
                            "dependencies": ["t1"],
                            "kind": "review",
                            "objective": "Review built feature",
                            "acceptance": ["No bugs"],
                            "reviewedTaskId": "t1",
                        },
                    ],
                },
            )
            self.assertTrue(edited.get("ok"), f"edit_plan failed: {edited}")

            # 3. agent_teams_add_member while staged
            added = _call_tool(
                ctx,
                "agent_teams_add_member",
                {"teamId": team_id, "name": "helper", "role": "tester", "toolPolicy": "readonly"},
            )
            self.assertTrue(added.get("ok"), f"add_member failed: {added}")

            # 4. agent_teams_create_task + DAG cycle rejection
            t3_res = _call_tool(
                ctx,
                "agent_teams_create_task",
                {
                    "teamId": team_id,
                    "id": "t3",
                    "subject": "Verify integration",
                    "assignee": "helper",
                    "dependencies": ["t2"],
                    "kind": "work",
                },
            )
            self.assertTrue(t3_res.get("ok"), f"create_task failed: {t3_res}")

            # Attempt update_task while staged -> must fail
            upd_staged = _call_tool(
                ctx,
                "agent_teams_update_task",
                {"teamId": team_id, "taskId": "t1", "status": "in_progress"},
            )
            self.assertFalse(upd_staged.get("ok"), f"update_task while staged should fail: {upd_staged}")

            # 5. agent_teams_approve (patch execute_directives so inline spawn doesn't rollback t1)
            with mock.patch.object(SubagentBridge, "execute_directives", return_value=None):
                approved = _call_tool(ctx, "agent_teams_approve", {"teamId": team_id})
            self.assertTrue(approved.get("ok"), f"approve failed: {approved}")
            # Double approve rejected
            dup_app = _call_tool(ctx, "agent_teams_approve", {"teamId": team_id})
            self.assertFalse(dup_app.get("ok"), f"double approve should fail: {dup_app}")
            # edit_plan after approve rejected
            edit_after = _call_tool(
                ctx, "agent_teams_edit_plan", {"teamId": team_id, "description": "Nope"}
            )
            self.assertFalse(edit_after.get("ok"), f"edit_plan after approve should fail: {edit_after}")

            # Drain directives and verify SpawnMember emitted
            st_poll, poll_body = _http_json(
                self.base_url, "GET", f"/api/v1/directives/poll?workspace={urllib.parse.quote(self.workspace)}&host=webui"
            )
            self.assertEqual(st_poll, 200)
            kinds = [d["directive"]["kind"] for d in poll_body.get("directives", [])]
            self.assertIn("spawn_member", kinds)

            # 6. agent_teams_status (returns TeamSnapshot directly)
            st = _call_tool(ctx, "agent_teams_status", {"teamId": team_id})
            self.assertEqual(st.get("id"), team_id, f"status failed: {st}")
            t1_obj = next(t for t in st["tasks"] if t["id"] == "t1")
            attempt_id = t1_obj.get("attemptId")
            self.assertTrue(attempt_id, f"t1 should have attemptId after approve: {t1_obj}")

            # 7. agent_teams_send_message + /api/v1/inbox
            msg = _call_tool(
                ctx,
                "agent_teams_send_message",
                {"teamId": team_id, "to": "builder", "content": "Hello builder"},
            )
            self.assertTrue(msg.get("ok"), f"send_message failed: {msg}")
            st_inb, inb = _http_json(
                self.base_url,
                "GET",
                f"/api/v1/inbox?team_id={team_id}&agent=builder&workspace={urllib.parse.quote(self.workspace)}",
            )
            self.assertEqual(st_inb, 200)
            self.assertTrue(any("Hello builder" in m.get("content", "") for m in inb.get("messages", [])))

            # 8. agent_teams_update_task: reject pending, reject wrong attemptId, accept valid
            bad_pending = _call_tool(
                ctx,
                "agent_teams_update_task",
                {"teamId": team_id, "taskId": "t1", "status": "pending", "attemptId": attempt_id},
            )
            self.assertFalse(bad_pending.get("ok"), f"pending status should fail: {bad_pending}")

            ok_prog = _call_tool(
                ctx,
                "agent_teams_update_task",
                {"teamId": team_id, "taskId": "t1", "status": "in_progress", "attemptId": attempt_id},
            )
            self.assertTrue(ok_prog.get("ok"), f"update_task in_progress failed: {ok_prog}")

            ok_done = _call_tool(
                ctx,
                "agent_teams_update_task",
                {
                    "teamId": team_id,
                    "taskId": "t1",
                    "status": "completed",
                    "output": "Built feature cleanly",
                    "attemptId": attempt_id,
                },
            )
            self.assertTrue(ok_done.get("ok"), f"update_task completed failed: {ok_done}")

            # 9. agent_teams_amend_task & agent_teams_reassign_task
            amended = _call_tool(
                ctx,
                "agent_teams_amend_task",
                {
                    "teamId": team_id,
                    "taskId": "t3",
                    "objective": "Verify integration v2",
                    "reason": "Clarify verification scope",
                },
            )
            self.assertTrue(amended.get("ok"), f"amend_task failed: {amended}")

            bad_reassign = _call_tool(
                ctx,
                "agent_teams_reassign_task",
                {"teamId": team_id, "taskId": "t3", "assignee": "ghost-member"},
            )
            self.assertFalse(bad_reassign.get("ok"), f"reassign to ghost should fail: {bad_reassign}")

            ok_reassign = _call_tool(
                ctx,
                "agent_teams_reassign_task",
                {"teamId": team_id, "taskId": "t3", "assignee": "builder"},
            )
            self.assertTrue(ok_reassign.get("ok"), f"reassign failed: {ok_reassign}")

            # 10. agent_teams_remove_member
            rem = _call_tool(
                ctx, "agent_teams_remove_member", {"teamId": team_id, "name": "helper"}
            )
            self.assertTrue(rem.get("ok"), f"remove_member failed: {rem}")

            # 11. halt -> update_member -> agent_teams_resume (tasks preserved in Pending!)
            st_halt, halt_body = _http_json(
                self.base_url,
                "POST",
                "/api/v1/team/halt",
                {"teamId": team_id, "workspace": self.workspace, "sessionId": "cap-1", "reason": "Switching model"},
            )
            self.assertEqual(st_halt, 200, f"halt failed: {halt_body}")
            halted_tasks = {t["id"]: t["status"] for t in _extract_team(halt_body)["tasks"]}
            self.assertEqual(halted_tasks["t2"], "pending", f"t2 should stay pending on halt: {halted_tasks}")
            self.assertEqual(halted_tasks["t3"], "pending", f"t3 should stay pending on halt: {halted_tasks}")

            st_upd_m, upd_m_body = _http_json(
                self.base_url,
                "POST",
                "/api/v1/member/update",
                {
                    "teamId": team_id,
                    "workspace": self.workspace,
                    "sessionId": "cap-1",
                    "name": "checker",
                    "model": "gpt-5.2",
                    "provider": "openai",
                },
            )
            self.assertEqual(st_upd_m, 200, f"member/update failed: {upd_m_body}")

            with mock.patch.object(SubagentBridge, "execute_directives", return_value=None):
                resumed = _call_tool(
                    ctx, "agent_teams_resume", {"teamId": team_id, "reason": "Model updated"}
                )
            self.assertTrue(resumed.get("ok"), f"resume failed: {resumed}")
            resumed_tasks = {t["id"]: t["status"] for t in _extract_team(resumed)["tasks"]}
            self.assertIn(resumed_tasks["t2"], ("claimed", "in_progress"), f"t2 should be rescheduled: {resumed_tasks}")

            # 12. agent_teams_claim_task on an unassigned pending task
            t4_res = _call_tool(
                ctx,
                "agent_teams_create_task",
                {"teamId": team_id, "id": "t4", "subject": "Unassigned task", "dependencies": ["t3"]},
            )
            self.assertTrue(t4_res.get("ok"), f"create t4 failed: {t4_res}")

            # 13. agent_teams_delete
            deleted = _call_tool(ctx, "agent_teams_delete", {"teamId": team_id})
            self.assertTrue(deleted.get("ok"), f"delete failed: {deleted}")

    def test_03_webui_and_daemon_http_endpoints(self) -> None:
        st, body = _http_json(self.base_url, "GET", "/health")
        self.assertEqual(st, 200)
        self.assertTrue(body.get("ok"))

        st, body = _http_json(self.base_url, "GET", "/api/v1/policies")
        self.assertEqual(st, 200)
        self.assertIn("policies", body)

        st, body = _http_json(self.base_url, "GET", "/api/v1/settings")
        self.assertEqual(st, 200)

        st, body = _http_json(
            self.base_url,
            "GET",
            f"/api/v1/state?workspace={urllib.parse.quote(self.workspace)}",
        )
        self.assertEqual(st, 200)
        self.assertIn("teams", body)

        # Create a team via dispatch for bind/rollback + plan/discard tests
        st, body = _http_json(
            self.base_url,
            "POST",
            "/api/v1/tools/agent_teams_create",
            {
                "workspace": self.workspace,
                "args": {
                    "name": "e2e-discard",
                    "captainSessionId": "cap-http",
                    "approval": "manual",
                    "members": [{"name": "m1", "role": "engineer"}],
                    "tasks": [{"id": "t1", "subject": "Task 1", "assignee": "m1"}],
                    "captainHost": "webui",
                },
            },
        )
        self.assertEqual(st, 200, f"create for discard failed: {body}")
        tid = _extract_team(body)["id"]

        st, fb = _http_json(
            self.base_url,
            "POST",
            "/api/v1/plan/feedback",
            {"teamId": tid, "workspace": self.workspace, "sessionId": "cap-http", "feedback": "Looks good"},
        )
        self.assertEqual(st, 200, f"plan/feedback failed: {fb}")

        st, disc = _http_json(
            self.base_url,
            "POST",
            "/api/v1/plan/discard",
            {"teamId": tid, "workspace": self.workspace, "sessionId": "cap-http"},
        )
        self.assertEqual(st, 200, f"plan/discard failed: {disc}")

        # Test bind_member error -> rollback -> re-bind clears spawnError
        st, body = _http_json(
            self.base_url,
            "POST",
            "/api/v1/tools/agent_teams_create",
            {
                "workspace": self.workspace,
                "args": {
                    "name": "e2e-bind",
                    "captainSessionId": "cap-bind",
                    "approval": "automatic",
                    "members": [{"name": "m1", "role": "engineer"}],
                    "tasks": [{"id": "t1", "subject": "Task 1", "assignee": "m1"}],
                    "captainHost": "webui",
                },
            },
        )
        self.assertEqual(st, 200, f"create for bind failed: {body}")
        tid2 = _extract_team(body)["id"]
        # The task is already claimed: a bind callback must carry its run identity
        # (CONTRATO §3), otherwise the daemon fences it as `missing_run_id`.
        seed = next(d for d in body.get("directives", []) if d.get("task_id") == "t1")
        identity = {
            "directiveId": seed["directive_id"], "captainSessionId": "cap-bind",
            "taskId": seed["task_id"],
            "attemptId": seed["attempt_id"],
            "runId": seed["run_id"],
        }

        st, b_err = _http_json(
            self.base_url,
            "POST",
            "/api/v1/members/bind",
            {
                "teamId": tid2,
                "workspace": self.workspace,
                "memberName": "m1",
                "subagentId": "",
                "spawnError": "simulated spawn failure",
                **identity,
            },
        )
        self.assertEqual(st, 200, f"bind error failed: {b_err}")
        st_s, state_err = _http_json(
            self.base_url,
            "GET",
            f"/api/v1/state?workspace={urllib.parse.quote(self.workspace)}",
        )
        t_snap_err = next(t for t in state_err["teams"] if t["id"] == tid2)
        m1 = next(m for m in t_snap_err["members"] if m["name"] == "m1")
        self.assertEqual(m1.get("spawnError"), "simulated spawn failure")
        t1 = next(t for t in t_snap_err["tasks"] if t["id"] == "t1")
        self.assertEqual(t1.get("status"), "pending")

        # A bare callback cannot remove a failed launch or register a replacement.
        st, b_ok = _http_json(
            self.base_url,
            "POST",
            "/api/v1/members/bind",
            {
                "teamId": tid2,
                "workspace": self.workspace,
                "memberName": "m1",
                "subagentId": "sub-m1-ok",
            },
        )
        self.assertEqual(st, 200, f"bind ok failed: {b_ok}")
        self.assertTrue(b_ok["ignored"])
        st_s, state_body = _http_json(
            self.base_url,
            "GET",
            f"/api/v1/state?workspace={urllib.parse.quote(self.workspace)}",
        )
        self.assertEqual(st_s, 200)
        t_snap = next(t for t in state_body["teams"] if t["id"] == tid2)
        m1_ok = next(m for m in t_snap["members"] if m["name"] == "m1")
        self.assertEqual(m1_ok.get("spawnError"), "simulated spawn failure")
        self.assertEqual(m1_ok.get("id"), m1.get("id"))

        # Cleanup
        _http_json(
            self.base_url,
            "POST",
            "/api/v1/team/delete",
            {"teamId": tid2, "workspace": self.workspace, "sessionId": "cap-bind"},
        )

    def test_04_multiprocess_host_isolation_live(self) -> None:
        # Settle any leftover directives first (poll is leased; ACK releases them).
        _poll_lease_ack(self.base_url, self.workspace)

        # Create one team on webui and one on gateway
        st1, w_body = _http_json(
            self.base_url,
            "POST",
            "/api/v1/tools/agent_teams_create",
            {
                "workspace": self.workspace,
                "args": {
                    "name": "iso-webui",
                    "captainSessionId": "cap-webui",
                    "approval": "automatic",
                    "members": [{"name": "w1", "role": "engineer"}],
                    "tasks": [{"id": "t1", "subject": "WebUI task", "assignee": "w1"}],
                    "captainHost": "webui",
                },
            },
        )
        self.assertEqual(st1, 200, f"webui create failed: {w_body}")
        webui_tid = _extract_team(w_body)["id"]

        st2, g_body = _http_json(
            self.base_url,
            "POST",
            "/api/v1/tools/agent_teams_create",
            {
                "workspace": self.workspace,
                "args": {
                    "name": "iso-gateway",
                    "captainSessionId": "cap-gw",
                    "approval": "automatic",
                    "members": [{"name": "g1", "role": "engineer"}],
                    "tasks": [{"id": "t1", "subject": "Gateway task", "assignee": "g1"}],
                    "captainHost": "gateway",
                },
            },
        )
        self.assertEqual(st2, 200, f"gateway create failed: {g_body}")
        gw_tid = _extract_team(g_body)["id"]

        # Poll as gateway -> must ONLY get iso-gateway directives
        g_poll = _poll_lease_ack(self.base_url, self.workspace, "gateway")
        g_tids = {d["directive"]["team_id"] for d in g_poll.get("directives", [])}
        self.assertEqual(g_tids, {gw_tid}, f"gateway got foreign directives: {g_tids}")

        # Poll as webui -> must ONLY get iso-webui directives
        w_poll = _poll_lease_ack(self.base_url, self.workspace, "webui")
        w_tids = {d["directive"]["team_id"] for d in w_poll.get("directives", [])}
        self.assertEqual(w_tids, {webui_tid}, f"webui got foreign directives: {w_tids}")

        # Gateway calls /api/v1/recover with activeSubagentIds=[] -> must NOT touch webui team!
        st, rec = _http_json(
            self.base_url,
            "POST",
            "/api/v1/recover",
            {"workspace": self.workspace, "activeSubagentIds": [], "host": "gateway"},
        )
        self.assertEqual(st, 200, f"recover failed: {rec}")
        # Verify webui still has 0 new recovery directives
        w_after = _poll_lease_ack(self.base_url, self.workspace, "webui")
        self.assertEqual(w_after.get("directives", []), [], f"gateway recover leaked to webui: {w_after}")

        # Bind g1 (with the claimed run identity, CONTRATO §3) so deleting gw_tid emits
        # CancelMember, then delete gw_tid.
        seed = next(d for d in g_body.get("directives", []) if d.get("task_id") == "t1")
        _http_json(
            self.base_url,
            "POST",
            "/api/v1/members/bind",
            {
                "teamId": gw_tid,
                "workspace": self.workspace,
                "memberName": "g1",
                "subagentId": "sub-g1",
                "directiveId": seed["directive_id"], "captainSessionId": "cap-gw",
                "taskId": seed["task_id"],
                "attemptId": seed["attempt_id"],
                "runId": seed["run_id"],
            },
        )
        _poll_lease_ack(self.base_url, self.workspace, "gateway")
        _http_json(
            self.base_url,
            "POST",
            "/api/v1/team/delete",
            {"teamId": gw_tid, "workspace": self.workspace, "sessionId": "cap-gw"},
        )
        # CancelMember must go ONLY to gateway, NOT webui
        w_cancel = _poll_lease_ack(self.base_url, self.workspace, "webui")
        self.assertEqual(w_cancel.get("directives", []), [], f"webui got gateway CancelMember: {w_cancel}")
        g_cancel = _poll_lease_ack(self.base_url, self.workspace, "gateway")
        self.assertTrue(
            any(d["directive"]["kind"] == "cancel_member" for d in g_cancel.get("directives", [])),
            f"gateway missed CancelMember after delete: {g_cancel}",
        )

        # Cleanup webui team
        _http_json(
            self.base_url,
            "POST",
            "/api/v1/team/delete",
            {"teamId": webui_tid, "workspace": self.workspace, "sessionId": "cap-webui"},
        )

    def test_05_claim_task_and_schema_audit(self) -> None:
        import re

        rust_src = "\n".join(
            (REPO_ROOT / p).read_text(encoding="utf-8")
            for p in (
                "crates/hermes-teams-core/src/operations.rs",
                "crates/hermes-teams-core/src/types.rs",
                "crates/hermes-teamsd/src/routes.rs",
            )
        )

        def _c2s(name: str) -> str:
            return re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()

        missing = []
        for tool, schema in TOOL_SCHEMAS.items():
            for prop, spec in schema["parameters"].get("properties", {}).items():
                if prop not in rust_src and _c2s(prop) not in rust_src:
                    missing.append((tool, prop))
                if spec.get("type") == "array" and isinstance(spec.get("items"), dict):
                    for sub in spec["items"].get("properties", {}):
                        if sub not in rust_src and _c2s(sub) not in rust_src:
                            missing.append((f"{tool}.{prop}[]", sub))
        self.assertEqual(missing, [], f"Schema fields missing in Rust: {missing}")

        # E2E agent_teams_claim_task: unassigned task + dependency guard + double-claim guard
        ctx = _FakeCtx(
            {
                "sidecar_url": self.base_url,
                "auto_poll_directives": False,
                "default_workspace": self.workspace,
            }
        )
        with mock.patch.dict(os.environ, {"HERMES_TEAMS_HOST_ID": "webui"}, clear=False):
            with mock.patch.object(os, "getcwd", return_value=self.workspace):
                plugin_mod.register(ctx)
        with mock.patch.object(os, "getcwd", return_value=self.workspace):
            with mock.patch.object(SubagentBridge, "execute_directives", return_value=None):
                cr = _call_tool(
                    ctx,
                    "agent_teams_create",
                    {
                        "name": "e2e-claim",
                        "approval": "automatic",
                        "members": [
                            {"name": "w1", "role": "engineer"},
                            {"name": "w2", "role": "engineer"},
                        ],
                        "tasks": [
                            {"id": "t1", "subject": "Assigned to w1", "assignee": "w1"},
                            {"id": "t2", "subject": "Blocked unassigned", "dependencies": ["t1"]},
                            {"id": "t3", "subject": "Ready unassigned"},
                        ],
                    },
                )
            self.assertTrue(cr.get("ok"), f"create failed: {cr}")
            tid = cr["teamId"]

            # Claiming t2 with incomplete dependency t1 must fail
            bad_dep = _call_tool(
                ctx,
                "agent_teams_claim_task",
                {"teamId": tid, "taskId": "t2", "memberName": "w2"},
            )
            self.assertFalse(bad_dep.get("ok"), f"claim with unmet dep should fail: {bad_dep}")

            # Claiming already-claimed t1 must fail
            bad_dup = _call_tool(
                ctx,
                "agent_teams_claim_task",
                {"teamId": tid, "taskId": "t1", "memberName": "w2"},
            )
            self.assertFalse(bad_dup.get("ok"), f"claim already claimed should fail: {bad_dup}")

            # Claiming ready unassigned t3 (if not auto-claimed by w2) or creating a new ready task after w1/w2 busy
            st_snap = _call_tool(ctx, "agent_teams_status", {"teamId": tid})
            t3_status = next(t["status"] for t in st_snap["tasks"] if t["id"] == "t3")
            if t3_status == "pending":
                ok_claim = _call_tool(
                    ctx,
                    "agent_teams_claim_task",
                    {"teamId": tid, "taskId": "t3", "memberName": "w2"},
                )
                self.assertTrue(ok_claim.get("ok"), f"claim ready task failed: {ok_claim}")
            else:
                self.assertIn(t3_status, ("claimed", "in_progress"))

            _call_tool(ctx, "agent_teams_delete", {"teamId": tid})

    def test_06_anti_spoofing_and_deferred_child_tool_call(self) -> None:
        ctx = _FakeCtx(
            {
                "sidecar_url": self.base_url,
                "auto_poll_directives": False,
                "default_workspace": self.workspace,
            }
        )
        with mock.patch.dict(os.environ, {"HERMES_TEAMS_HOST_ID": "webui"}, clear=False):
            with mock.patch.object(os, "getcwd", return_value=self.workspace):
                plugin_mod.register(ctx)

        # 1. Direct child (in_delegated_child=True) blocked from captain-only tools
        ctx._child = True
        try:
            for cap_tool in ("agent_teams_delete", "agent_teams_approve", "agent_teams_create"):
                res = _call_tool(ctx, cap_tool, {"teamId": "any", "name": "spoof"}, session_id="child-1")
                self.assertFalse(res.get("ok"), f"child must not call {cap_tool}: {res}")

            # Child trying to spoof _actor="captain" on update_task -> stripped/rejected
            spoof = _call_tool(
                ctx,
                "agent_teams_update_task",
                {"teamId": "any", "taskId": "t1", "status": "completed", "_actor": "captain"},
                session_id="child-1",
            )
            self.assertFalse(spoof.get("ok"), f"spoofed _actor should fail: {spoof}")
        finally:
            ctx._child = False

        # 2. Deferred child (in_delegated_child=False, identified via lookup_member_by_ids)
        with mock.patch.object(
            SubagentBridge,
            "lookup_member_by_ids",
            return_value=("t-def", "worker", self.workspace, "sub-1", None),
        ):
            with mock.patch.object(SubagentBridge, "remember_captain_agent") as rem_cap:
                res = _call_tool(
                    ctx, "agent_teams_delete", {"teamId": "t-def"}, session_id="deferred-child-sid"
                )
                self.assertFalse(res.get("ok"), f"deferred child must be blocked: {res}")
                rem_cap.assert_not_called()

    def test_07_escalation_deadlock_auto_recovery_and_resolution(self) -> None:
        # 1. DAG Deadlock: t1 -> t2, fail t1 -> WakeCaptain emitted
        _http_json(self.base_url, "GET", f"/api/v1/directives/poll?workspace={urllib.parse.quote(self.workspace)}")
        st, body = _http_json(
            self.base_url,
            "POST",
            "/api/v1/tools/agent_teams_create",
            {
                "workspace": self.workspace,
                "args": {
                    "name": "e2e-deadlock",
                    "captainSessionId": "cap-dl",
                    "approval": "automatic",
                    "members": [{"name": "m1", "role": "engineer"}],
                    "tasks": [
                        {"id": "t1", "subject": "Base", "assignee": "m1"},
                        {"id": "t2", "subject": "Dependent", "assignee": "m1", "dependencies": ["t1"]},
                    ],
                    "captainHost": "webui",
                },
            },
        )
        self.assertEqual(st, 200, f"deadlock create failed: {body}")
        tid = body["teamId"]
        att1 = next(t["attemptId"] for t in body["tasks"] if t["id"] == "t1")
        _http_json(self.base_url, "GET", f"/api/v1/directives/poll?workspace={urllib.parse.quote(self.workspace)}")

        # Fail t1 -> triggers DAG deadlock WakeCaptain
        st, fail_res = _http_json(
            self.base_url,
            "POST",
            "/api/v1/tools/agent_teams_update_task",
            {
                "workspace": self.workspace,
                "args": {
                    "teamId": tid,
                    "taskId": "t1",
                    "status": "failed",
                    "output": "Unrecoverable error",
                    "attemptId": att1,
                },
            },
        )
        self.assertEqual(st, 200, f"fail t1 error: {fail_res}")
        st, dl_poll = _http_json(
            self.base_url,
            "GET",
            f"/api/v1/directives/poll?workspace={urllib.parse.quote(self.workspace)}&host=webui",
        )
        self.assertTrue(
            any(d["directive"]["kind"] == "wake_captain" for d in dl_poll.get("directives", [])),
            f"Expected WakeCaptain on DAG deadlock: {dl_poll}",
        )

        # 2. Resolution persistence
        st, res_body = _http_json(
            self.base_url,
            "POST",
            "/api/v1/team/resolution",
            {"teamId": tid, "workspace": self.workspace, "sessionId": "cap-dl", "resolution": "Resolved in E2E"},
        )
        self.assertEqual(st, 200, f"resolution failed: {res_body}")
        st, state_body = _http_json(
            self.base_url,
            "GET",
            f"/api/v1/state?workspace={urllib.parse.quote(self.workspace)}",
        )
        snap = next(t for t in state_body["teams"] if t["id"] == tid)
        self.assertEqual(snap.get("resolution"), "Resolved in E2E")

        # Cleanup
        _http_json(self.base_url, "POST", "/api/v1/team/delete", {"teamId": tid, "workspace": self.workspace, "sessionId": "cap-dl"})

        # 3. Auto-recovery on activity runtimeState="succeeded" without closing task -> 1st recovers, 2nd exhausts
        st, ar_body = _http_json(
            self.base_url,
            "POST",
            "/api/v1/tools/agent_teams_create",
            {
                "workspace": self.workspace,
                "args": {
                    "name": "e2e-autorec",
                    "captainSessionId": "cap-ar",
                    "approval": "automatic",
                    "members": [{"name": "m1", "role": "engineer"}],
                    "tasks": [{"id": "t1", "subject": "Stall task", "assignee": "m1"}],
                    "captainHost": "webui",
                },
            },
        )
        self.assertEqual(st, 200)
        ar_tid = ar_body["teamId"]
        def bind_order(sid, kind):
            st, page = _http_json(self.base_url, 'GET',
                f'/api/v1/directives/poll?workspace={urllib.parse.quote(self.workspace)}&host=webui')
            self.assertEqual(st, 200)
            directive = next(it['directive'] for it in page['directives']
                             if it['directive']['kind'] == kind and it['directive']['team_id'] == ar_tid)
            st, res = _http_json(self.base_url, 'POST', '/api/v1/members/bind', {
                'teamId': ar_tid, 'workspace': self.workspace, 'memberName': 'm1', 'subagentId': sid,
                'taskId': directive['task_id'], 'attemptId': directive['attempt_id'],
                'runId': directive['run_id'], 'captainSessionId': 'cap-ar',
                'directiveId': directive['directive_id'],
                'previousSubagentId': directive.get('subagent_id'),
            })
            self.assertEqual(st, 200)
            self.assertTrue(res.get('ok') and not res.get('ignored'), res)

        bind_order('sub-ar-1', 'spawn_member')
        st, act1 = _http_json(
            self.base_url,
            "POST",
            "/api/v1/activity",
            {
                "teamId": ar_tid,
                "workspace": self.workspace,
                "member": "m1",
                "subagentId": "sub-ar-1",
                "kind": "runtime",
                "runtimeState": "succeeded",
                "summary": "Exited without updating task",
            },
        )
        self.assertEqual(st, 200, f"activity 1 failed: {act1}")
        self.assertTrue(act1.get("autoRecovered"), f"Expected autoRecovered=True: {act1}")

        # Repeat with new subagentId -> exhausted + WakeCaptain
        bind_order('sub-ar-2', 'wake_member')
        st, act2 = _http_json(
            self.base_url,
            "POST",
            "/api/v1/activity",
            {
                "teamId": ar_tid,
                "workspace": self.workspace,
                "member": "m1",
                "subagentId": "sub-ar-2",
                "kind": "runtime",
                "runtimeState": "succeeded",
                "summary": "Exited again",
            },
        )
        self.assertEqual(st, 200, f"activity 2 failed: {act2}")
        self.assertFalse(act2.get("autoRecovered"), f"2nd stall should exhaust autoRecovered: {act2}")
        st, ar_poll = _http_json(
            self.base_url,
            "GET",
            f"/api/v1/directives/poll?workspace={urllib.parse.quote(self.workspace)}&host=webui",
        )
        self.assertTrue(
            any(d["directive"]["kind"] == "wake_captain" for d in ar_poll.get("directives", [])),
            f"Expected WakeCaptain after auto-recovery exhaustion: {ar_poll}",
        )
        _http_json(self.base_url, "POST", "/api/v1/team/delete", {"teamId": ar_tid, "workspace": self.workspace, "sessionId": "cap-ar"})

    def test_08_two_live_sse_bridges_webui_and_gateway(self) -> None:
        _http_json(self.base_url, "GET", f"/api/v1/directives/poll?workspace={urllib.parse.quote(self.workspace)}")
        w_seen: list[str] = []
        g_seen: list[str] = []

        w_client = TeamsDaemonClient(base_url=self.base_url)
        g_client = TeamsDaemonClient(base_url=self.base_url)
        w_bridge = SubagentBridge(client=w_client, ctx=_FakeCtx({}), host_kind="webui")
        g_bridge = SubagentBridge(client=g_client, ctx=_FakeCtx({}), host_kind="gateway")

        def _cap_w(directives, workspace):
            for directive in directives:
                w_seen.append(f"{directive.get('kind')}:{directive.get('team_id')}")

        def _cap_g(directives, workspace):
            for directive in directives:
                g_seen.append(f"{directive.get('kind')}:{directive.get('team_id')}")

        with mock.patch.object(w_bridge, "execute_directives", side_effect=_cap_w), \
             mock.patch.object(g_bridge, "execute_directives", side_effect=_cap_g):
            w_bridge.start_poller()
            g_bridge.start_poller()
            try:
                time.sleep(0.3)
                st1, wb = _http_json(
                    self.base_url,
                    "POST",
                    "/api/v1/tools/agent_teams_create",
                    {
                        "workspace": self.workspace,
                        "args": {
                            "name": "sse-webui",
                            "captainSessionId": "cap-sw",
                            "approval": "automatic",
                            "members": [{"name": "m1", "role": "engineer"}],
                            "tasks": [{"id": "t1", "subject": "SSE W", "assignee": "m1"}],
                            "captainHost": "webui",
                        },
                    },
                )
                st2, gb = _http_json(
                    self.base_url,
                    "POST",
                    "/api/v1/tools/agent_teams_create",
                    {
                        "workspace": self.workspace,
                        "args": {
                            "name": "sse-gateway",
                            "captainSessionId": "cap-sg",
                            "approval": "automatic",
                            "members": [{"name": "m1", "role": "engineer"}],
                            "tasks": [{"id": "t1", "subject": "SSE G", "assignee": "m1"}],
                            "captainHost": "gateway",
                        },
                    },
                )
                self.assertEqual(st1, 200)
                self.assertEqual(st2, 200)
                w_tid = wb["teamId"]
                g_tid = gb["teamId"]

                deadline = time.time() + 5.0
                while time.time() < deadline and (not w_seen or not g_seen):
                    time.sleep(0.05)

                self.assertTrue(any(w_tid in s for s in w_seen), f"webui SSE missed its team: {w_seen}")
                self.assertFalse(any(g_tid in s for s in w_seen), f"webui SSE leaked gateway team: {w_seen}")
                self.assertTrue(any(g_tid in s for s in g_seen), f"gateway SSE missed its team: {g_seen}")
                self.assertFalse(any(w_tid in s for s in g_seen), f"gateway SSE leaked webui team: {g_seen}")

                _http_json(self.base_url, "POST", "/api/v1/team/delete", {"teamId": w_tid, "workspace": self.workspace, "sessionId": "cap-sw"})
                _http_json(self.base_url, "POST", "/api/v1/team/delete", {"teamId": g_tid, "workspace": self.workspace, "sessionId": "cap-sg"})
            finally:
                w_bridge.stop()
                g_bridge.stop()


if __name__ == "__main__":
    unittest.main()
