"""Tests for multi-process host isolation, lazy poller, and multiplexed profile scoping."""

from __future__ import annotations

import contextlib
import importlib.util
import json
import os
import sys
import types
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

PLUGIN_DIR = Path(__file__).resolve().parent.parent


def _load_plugin_package():
    pkg_name = "hermes_teams_plugin_test_pkg"
    if pkg_name in sys.modules:
        return sys.modules[pkg_name]
    spec = importlib.util.spec_from_file_location(
        pkg_name,
        PLUGIN_DIR / "__init__.py",
        submodule_search_locations=[str(PLUGIN_DIR)],
    )
    mod = importlib.util.module_from_spec(spec)
    sys.modules[pkg_name] = mod
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


class TestHostIsolationAndScope(unittest.TestCase):
    def setUp(self) -> None:
        self.pkg = _load_plugin_package()
        self.sb = sys.modules[f"{self.pkg.__name__}.subagent_bridge"]

    def test_detect_host_runtime_precedence(self) -> None:
        with patch.dict(os.environ, {"HERMES_TEAMS_HOST_ID": "custom-gw"}, clear=True):
            self.assertEqual(self.sb._detect_host_runtime(), "custom-gw")
        with patch.dict(os.environ, {"HERMES_WEBUI_PORT": "9119"}, clear=True):
            self.assertEqual(self.sb._detect_host_runtime(), "webui")
        with patch.dict(os.environ, {"HERMES_SUPERVISED_CHILD": "1"}, clear=True):
            self.assertEqual(self.sb._detect_host_runtime(), "gateway")
        with patch.dict(os.environ, {}, clear=True), patch.object(sys, "argv", ["hermes"]):
            self.assertEqual(self.sb._detect_host_runtime(), "cli")

    def test_dispatch_stream_item_ignores_foreign_target_host_without_ack(self) -> None:
        client = MagicMock()
        bridge = self.sb.SubagentBridge(MagicMock(), client, host_kind="gateway")
        bridge._executor = MagicMock()
        bridge._dispatch_stream_item(
            {
                "id": 99,
                "workspace": "/tmp/ws",
                "targetHost": "webui",
                "directive": {"kind": "spawn_member", "teamId": "t1"},
            }
        )
        client.ack_directives.assert_not_called()
        bridge._executor.submit.assert_not_called()

    def test_lazy_poller_in_gateway_vs_eager_in_webui_and_captain_host(self) -> None:
        def _make_ctx(auto_poll=True):
            tools = {}
            ctx = MagicMock()
            ctx.get_config.side_effect = lambda k, default=None: (
                auto_poll if k == "auto_poll_directives" else default
            )
            ctx.in_delegated_child.return_value = False
            ctx.register_tool.side_effect = lambda **kw: tools.__setitem__(kw["name"], kw["handler"])
            return ctx, tools

        # Gateway: register() must NOT start poller eagerly; invoking captain tool starts it lazily.
        ctx_gw, tools_gw = _make_ctx(True)
        with (
            patch.object(self.sb, "_detect_host_runtime", return_value="gateway"),
            patch.object(self.sb.SubagentBridge, "start_poller") as mock_start,
            patch.object(self.pkg.TeamsDaemonClient, "dispatch_tool", return_value={"ok": True}) as mock_dispatch,
        ):
            self.pkg.register(ctx_gw)
            mock_start.assert_not_called()
            res = json.loads(tools_gw["agent_teams_create"]({"name": "t1"}))
            self.assertTrue(res["ok"])
            mock_start.assert_called_once()
            sent_payload = mock_dispatch.call_args.args[1]
            self.assertEqual(sent_payload.get("captainHost"), "gateway")

        # WebUI: register() MUST start poller eagerly.
        ctx_web, _ = _make_ctx(True)
        with (
            patch.object(self.sb, "_detect_host_runtime", return_value="webui"),
            patch.object(self.sb.SubagentBridge, "start_poller") as mock_start_web,
        ):
            self.pkg.register(ctx_web)
            mock_start_web.assert_called_once()

    def test_multiplex_fail_closed_and_bind_profile_scope(self) -> None:
        client = MagicMock()
        bridge = self.sb.SubagentBridge(MagicMock(), client, host_kind="webui")

        # Fail-closed when multiplex is active and no profile home can be resolved.
        with (
            patch.object(self.sb, "_multiplex_active", return_value=True),
            patch.object(self.sb, "_session_owner_home", return_value=None),
        ):
            sid, err = bridge._launch_member_turn(
                team_id="t1",
                captain_session_id="missing-sess",
                member_name="w1",
                role="dev",
                provider=None,
                model=None,
                execution_prompt=None,
                tool_filter=None,
                goal_prompt="do work",
                workspace="/tmp/ws",
            )
            self.assertEqual(sid, "")
            self.assertIn("refusing to spawn", err or "")

        # When profile home is remembered, _captain_profile_scope binds it via agent.runtime_scope
        # and checks agent.secret_scope.is_multiplex_active.
        bound_events: list[tuple[str, str]] = []

        @contextlib.contextmanager
        def _fake_bind(home: str):
            bound_events.append(("enter", home))
            try:
                yield
            finally:
                bound_events.append(("exit", home))

        fake_ss = types.ModuleType("agent.secret_scope")
        fake_ss.is_multiplex_active = lambda: True  # type: ignore[attr-defined]
        fake_rs = types.ModuleType("agent.runtime_scope")
        fake_rs.bind_profile_scope = _fake_bind  # type: ignore[attr-defined]
        fake_agent_pkg = types.ModuleType("agent")
        fake_agent_pkg.secret_scope = fake_ss  # type: ignore[attr-defined]
        fake_agent_pkg.runtime_scope = fake_rs  # type: ignore[attr-defined]

        with (
            patch.dict(
                sys.modules,
                {
                    "agent": fake_agent_pkg,
                    "agent.secret_scope": fake_ss,
                    "agent.runtime_scope": fake_rs,
                },
            ),
            patch.object(self.sb, "_active_profile_home", return_value="/tmp/profile-a"),
            patch.object(bridge, "_launch_member_turn_scoped", return_value=("sub-1", None)),
        ):
            parent = types.SimpleNamespace(session_id="cap-1")
            bridge.remember_captain_profile("cap-1", parent)
            sid, err = bridge._launch_member_turn(
                team_id="t1",
                captain_session_id="cap-1",
                member_name="w1",
                role="dev",
                provider=None,
                model=None,
                execution_prompt=None,
                tool_filter=None,
                goal_prompt="do work",
                workspace="/tmp/ws",
            )
            self.assertEqual((sid, err), ("sub-1", None))
            self.assertEqual(bound_events, [("enter", "/tmp/profile-a"), ("exit", "/tmp/profile-a")])

            # Exception inside _captain_profile_scope must propagate cleanly without double-yield.
            bound_events.clear()
            with self.assertRaisesRegex(RuntimeError, "boom-inside-scope"):
                with self.sb._captain_profile_scope("/tmp/profile-a"):
                    raise RuntimeError("boom-inside-scope")
            self.assertEqual(bound_events, [("enter", "/tmp/profile-a"), ("exit", "/tmp/profile-a")])


if __name__ == "__main__":
    unittest.main()
