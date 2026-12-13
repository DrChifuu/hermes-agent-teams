"""Unit tests for hermes-plugin HTTP keep-alive, token cache, SSE stream, and bridge thinning."""

from __future__ import annotations

import http.server
import importlib.util
import json
import os
import sys
import tempfile
import threading
import time
import types
import unittest
from pathlib import Path
from unittest import mock

PLUGIN_DIR = Path(__file__).resolve().parent.parent


def _load_plugin_modules():
    """Load `hermes-plugin` modules under a synthetic package so relative imports work."""
    pkg_name = "hermes_plugin_pkg"
    if pkg_name not in sys.modules:
        pkg = types.ModuleType(pkg_name)
        pkg.__path__ = [str(PLUGIN_DIR)]
        sys.modules[pkg_name] = pkg

    def _load(mod_name: str, filename: str):
        full_name = f"{pkg_name}.{mod_name}"
        if full_name in sys.modules:
            return sys.modules[full_name]
        spec = importlib.util.spec_from_file_location(full_name, PLUGIN_DIR / filename)
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        sys.modules[full_name] = module
        spec.loader.exec_module(module)
        return module

    client_mod = _load("client", "client.py")
    _load("prompts", "prompts.py")
    bridge_mod = _load("subagent_bridge", "subagent_bridge.py")
    return client_mod, bridge_mod


client_mod, bridge_mod = _load_plugin_modules()
TeamsDaemonClient = client_mod.TeamsDaemonClient
StreamUnsupportedError = client_mod.StreamUnsupportedError
SubagentBridge = bridge_mod.SubagentBridge


class _TrackingHTTPServer(http.server.ThreadingHTTPServer):
    allow_reuse_address = True

    def __init__(self, server_address, handler_cls):
        super().__init__(server_address, handler_cls)
        self.connection_count = 0
        self.request_count = 0
        self.drop_next = False
        self.sse_mode = "ok"  # "ok" | "404" | "405" | "chunked"
        self.sse_events: list[bytes] = []
        self.sse_delay: float = 0.0
        self.poll_directives: list[dict] = []

    def get_request(self):
        sock, addr = super().get_request()
        self.connection_count += 1
        return sock, addr


class _MockDaemonHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args) -> None:  # noqa: A002
        return

    def _send_json(self, status: int, payload: dict) -> None:
        raw = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "keep-alive")
        self.end_headers()
        self.wfile.write(raw)
        self.wfile.flush()

    def do_GET(self) -> None:  # noqa: N802
        srv: _TrackingHTTPServer = self.server  # type: ignore[assignment]
        srv.request_count += 1
        if srv.drop_next:
            srv.drop_next = False
            self.close_connection = True
            self.connection.close()
            return

        if self.path.startswith("/health"):
            self._send_json(200, {"ok": True, "requests": srv.request_count})
            return

        if self.path.startswith("/error-json"):
            self._send_json(400, {"error": "bad request"})
            return

        if self.path.startswith("/api/v1/directives/poll"):
            self._send_json(200, {"ok": True, "directives": srv.poll_directives})
            return

        if self.path.startswith("/api/v1/directives/stream"):
            if srv.sse_mode in ("404", "405"):
                self._send_json(int(srv.sse_mode), {"error": "not supported"})
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            if srv.sse_mode == "chunked":
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
                for chunk in srv.sse_events:
                    if srv.sse_delay > 0:
                        time.sleep(srv.sse_delay)
                    self.wfile.write(f"{len(chunk):x}\r\n".encode("ascii") + chunk + b"\r\n")
                    self.wfile.flush()
                self.wfile.write(b"0\r\n\r\n")
                self.wfile.flush()
                return
            self.send_header("Connection", "close")
            self.end_headers()
            self.close_connection = True
            for chunk in srv.sse_events:
                if srv.sse_delay > 0:
                    time.sleep(srv.sse_delay)
                self.wfile.write(chunk)
                self.wfile.flush()
            return

        self._send_json(404, {"error": "not found"})


class TestClientOptimization(unittest.TestCase):
    def setUp(self) -> None:
        self.server = _TrackingHTTPServer(("127.0.0.1", 0), _MockDaemonHandler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.client = TeamsDaemonClient(base_url=f"http://127.0.0.1:{self.port}", timeout=3.0)

    def tearDown(self) -> None:
        self.client.close()
        self.server.shutdown()
        self.server.server_close()

    def test_keep_alive_reuses_single_tcp_connection(self) -> None:
        for _ in range(5):
            res = self.client.health()
            self.assertTrue(res.get("ok"))
        self.assertEqual(self.server.request_count, 5)
        self.assertEqual(self.server.connection_count, 1)

    def test_auto_reconnect_on_remote_disconnect(self) -> None:
        self.assertTrue(self.client.health().get("ok"))
        self.assertEqual(self.server.connection_count, 1)

        # Force the server to drop the next request on the existing keep-alive socket.
        self.server.drop_next = True
        res = self.client.health()
        self.assertTrue(res.get("ok"))
        self.assertEqual(self.server.connection_count, 2)

    def test_http_error_status_preserved(self) -> None:
        res = self.client._request("GET", "/error-json")
        self.assertFalse(res.get("ok"))
        self.assertEqual(res.get("status"), 400)
        self.assertEqual(res.get("error"), "bad request")

    def test_token_cache_by_mtime_and_size(self) -> None:
        client_mod.clear_token_cache()
        with tempfile.TemporaryDirectory() as tmpdir:
            token_file = Path(tmpdir) / "hermes-agent-teams.token"
            token_file.write_text("secret-token-1\n", encoding="utf-8")

            with mock.patch.dict(os.environ, {"HERMES_EXT_SIDECAR_TOKEN_FILE": str(token_file)}):
                orig_read_text = Path.read_text
                read_calls = 0

                def _counting_read_text(path_self: Path, *args, **kwargs):
                    nonlocal read_calls
                    if path_self == token_file:
                        read_calls += 1
                    return orig_read_text(path_self, *args, **kwargs)

                with mock.patch.object(Path, "read_text", _counting_read_text):
                    self.assertEqual(client_mod.resolve_sidecar_token(), "secret-token-1")
                    self.assertEqual(client_mod.resolve_sidecar_token(), "secret-token-1")
                    self.assertEqual(client_mod.resolve_sidecar_token(), "secret-token-1")
                    self.assertEqual(read_calls, 1)

                    # Update file content (different size + mtime) -> cache invalidates.
                    token_file.write_text("secret-token-2-updated\n", encoding="utf-8")
                    self.assertEqual(client_mod.resolve_sidecar_token(), "secret-token-2-updated")
                    self.assertEqual(read_calls, 2)
        client_mod.clear_token_cache()

    def test_sse_stream_parses_events_and_ignores_comments(self) -> None:
        payload = {
            "id": 42,
            "workspace": "/tmp/ws",
            "directive": {"kind": "wake_captain", "message": "all done"},
        }
        self.server.sse_events = [
            b": keep-alive\n\n",
            f"event: directive\nid: 42\ndata: {json.dumps(payload)}\n\n".encode("utf-8"),
        ]
        stop_ev = threading.Event()
        items = list(self.client.iter_directive_stream(stop_event=stop_ev, read_timeout=2.0))
        self.assertEqual(len(items), 1)
        self.assertEqual(items[0]["id"], 42)
        self.assertEqual(items[0]["workspace"], "/tmp/ws")
        self.assertEqual(items[0]["directive"]["kind"], "wake_captain")

    def test_sse_stream_raises_unsupported_on_404_and_405(self) -> None:
        for code in ("404", "405"):
            self.server.sse_mode = code
            with self.assertRaises(StreamUnsupportedError) as ctx:
                list(self.client.iter_directive_stream(read_timeout=2.0))
            self.assertEqual(ctx.exception.status, int(code))

    def test_sse_stream_survives_idle_longer_than_read_timeout(self) -> None:
        payload = {
            "id": 99,
            "workspace": "/tmp/ws",
            "directive": {"kind": "wake_captain", "message": "after idle"},
        }
        self.server.sse_delay = 0.35
        self.server.sse_events = [
            f"event: directive\nid: 99\ndata: {json.dumps(payload)}\n\n".encode("utf-8"),
        ]
        stop_ev = threading.Event()
        items = list(self.client.iter_directive_stream(stop_event=stop_ev, read_timeout=0.1))
        self.assertEqual(len(items), 1)
        self.assertEqual(items[0]["id"], 99)
        self.assertEqual(items[0]["directive"]["message"], "after idle")

    def test_sse_stream_chunked_transfer_encoding(self) -> None:
        payload = {
            "id": 101,
            "workspace": "/tmp/ws",
            "directive": {"kind": "wake_member", "member_name": "dev", "message": "chunked"},
        }
        self.server.sse_mode = "chunked"
        self.server.sse_delay = 0.25
        self.server.sse_events = [
            b": keep-alive\n\n",
            f"event: directive\nid: 101\ndata: {json.dumps(payload)}\n\n".encode("utf-8"),
        ]
        stop_ev = threading.Event()
        items = list(self.client.iter_directive_stream(stop_event=stop_ev, read_timeout=0.1))
        self.assertEqual(len(items), 1)
        self.assertEqual(items[0]["id"], 101)
        self.assertEqual(items[0]["directive"]["message"], "chunked")


class TestSubagentBridgeOptimization(unittest.TestCase):
    def test_bridge_dispatches_directives_from_sse(self) -> None:
        ctx = types.SimpleNamespace(subagent_lifecycle=None)
        fake_client = mock.MagicMock(spec=TeamsDaemonClient)
        bridge = SubagentBridge(ctx, fake_client)

        dispatched: list[tuple[list[dict], str]] = []
        done_ev = threading.Event()

        def _fake_execute(directives, *, workspace):
            dispatched.append((directives, workspace))
            bridge.stop()
            done_ev.set()

        bridge.execute_directives = _fake_execute  # type: ignore[method-assign]

        def _fake_stream(workspace=None, *, host=None, stop_event=None, read_timeout=5.0):
            yield {
                "id": 7,
                "workspace": "/tmp/proj",
                "directive": {"kind": "wake_member", "member_name": "dev", "message": "go"},
            }

        fake_client.iter_directive_stream.side_effect = _fake_stream

        t = threading.Thread(target=bridge._poll_loop, daemon=True)
        t.start()
        self.assertTrue(done_ev.wait(timeout=2.0))
        t.join(timeout=2.0)

        self.assertEqual(len(dispatched), 1)
        self.assertEqual(dispatched[0][1], "/tmp/proj")
        self.assertEqual(dispatched[0][0][0]["kind"], "wake_member")

    def test_bridge_falls_back_to_poll_on_404(self) -> None:
        ctx = types.SimpleNamespace(subagent_lifecycle=None)
        fake_client = mock.MagicMock(spec=TeamsDaemonClient)
        fake_client.iter_directive_stream.side_effect = StreamUnsupportedError(404)
        fake_client.poll_directives.return_value = [
            {
                "workspace": "/tmp/legacy",
                "directive": {"kind": "wake_captain", "message": "legacy poll"},
            }
        ]

        bridge = SubagentBridge(ctx, fake_client)
        dispatched: list[tuple[list[dict], str]] = []
        done_ev = threading.Event()

        def _fake_execute(directives, *, workspace):
            dispatched.append((directives, workspace))
            bridge.stop()
            done_ev.set()

        bridge.execute_directives = _fake_execute  # type: ignore[method-assign]

        t = threading.Thread(target=bridge._poll_loop, daemon=True)
        t.start()
        self.assertTrue(done_ev.wait(timeout=2.0))
        t.join(timeout=2.0)

        self.assertTrue(bridge._stream_unsupported)
        self.assertEqual(len(dispatched), 1)
        self.assertEqual(dispatched[0][1], "/tmp/legacy")
        self.assertEqual(dispatched[0][0][0]["kind"], "wake_captain")

    def test_duplicate_recovery_removed_and_reconcile_reports_succeeded(self) -> None:
        self.assertFalse(hasattr(SubagentBridge, "_maybe_recover_stalled_member"))

        fake_handle = types.SimpleNamespace(subagent_id="sub-1")
        fake_status = types.SimpleNamespace(state=types.SimpleNamespace(value="SUCCEEDED"))
        fake_result = types.SimpleNamespace(
            summary="finished turn",
            error_message="",
            usage_metadata={"api_calls": 3},
            tool_execution_summary={"duration_seconds": 1.2},
        )
        fake_lifecycle = mock.MagicMock()
        fake_lifecycle.status.return_value = fake_status
        fake_lifecycle.result.return_value = fake_result

        ctx = types.SimpleNamespace(subagent_lifecycle=fake_lifecycle)
        fake_client = mock.MagicMock(spec=TeamsDaemonClient)
        bridge = SubagentBridge(ctx, fake_client)
        self.assertFalse(hasattr(bridge, "_auto_recovered_tasks"))

        bridge._handles["sub-1"] = fake_handle
        bridge._member_lookup["sub-1"] = ("team-1", "alice", "/tmp/ws", None, "cap-1")
        bridge._last_captain_agent = object()

        bridge._reconcile_handles()

        # Reports runtime_state="succeeded" to Rust, does NOT call GET /api/v1/state or launch recovery itself.
        fake_client.report_activity.assert_called_once()
        kwargs = fake_client.report_activity.call_args.kwargs
        self.assertEqual(kwargs["team_id"], "team-1")
        self.assertEqual(kwargs["member"], "alice")
        self.assertEqual(kwargs["subagent_id"], "sub-1")
        self.assertEqual(kwargs["runtime_state"], "succeeded")
        fake_client._request.assert_not_called()
        fake_lifecycle.launch.assert_not_called()

    def test_pending_steer_replayed_if_turn_exits_without_auto_recovery(self) -> None:
        fake_handle = types.SimpleNamespace(subagent_id="sub-1")
        new_handle = types.SimpleNamespace(subagent_id="sub-2")
        fake_status = types.SimpleNamespace(state=types.SimpleNamespace(value="SUCCEEDED"))
        fake_result = types.SimpleNamespace(
            summary="done",
            error_message="",
            usage_metadata={"api_calls": 1},
            tool_execution_summary={"duration_seconds": 0.5},
        )
        fake_lifecycle = mock.MagicMock()
        fake_lifecycle.steer.return_value = True
        fake_lifecycle.status.return_value = fake_status
        fake_lifecycle.result.return_value = fake_result
        fake_lifecycle.launch.return_value = new_handle

        ctx = types.SimpleNamespace(subagent_lifecycle=fake_lifecycle)
        fake_client = mock.MagicMock(spec=TeamsDaemonClient)
        fake_client.report_activity.return_value = {"ok": True, "autoRecovered": False}

        bridge = SubagentBridge(ctx, fake_client)
        bridge._handles["sub-1"] = fake_handle
        bridge._member_lookup["sub-1"] = ("team-1", "alice", "/tmp/ws", None, "cap-1")
        bridge._last_captain_agent = object()

        # 1. P2P steer succeeds on dying turn -> recorded in _pending_steers.
        bridge._handle_wake_member(
            {
                "team_id": "team-1",
                "captain_session_id": "cap-1",
                "member_name": "alice",
                "subagent_id": "sub-1",
                "role": "teammate",
                "message": "please check PR #5",
            },
            workspace="/tmp/ws",
        )
        self.assertIn("sub-1", bridge._pending_steers)

        # 2. Turn exits SUCCEEDED without Rust auto-recovery -> steer is replayed as a fresh turn.
        bridge._reconcile_handles()
        fake_lifecycle.launch.assert_called_once()
        launched_req = fake_lifecycle.launch.call_args.args[0]
        self.assertEqual(launched_req["goal"], "please check PR #5")
        fake_client.bind_member.assert_called_once_with(
            workspace="/tmp/ws",
            team_id="team-1",
            member_name="alice",
            subagent_id="sub-2",
            spawn_error=None,
        )
        self.assertNotIn("sub-1", bridge._pending_steers)

    def test_watchdog_clock_and_terminal_fence(self):
        for mode in ('busy', 'idle', 'cancel_error', 'hung_tool', 'unknown'):
            with self.subTest(mode=mode), mock.patch.object(time, 'monotonic', return_value=3601):
                life = mock.MagicMock()
                life.status.return_value = types.SimpleNamespace(state='RUNNING')
                bridge = SubagentBridge(types.SimpleNamespace(subagent_lifecycle=life), mock.MagicMock())
                bridge._last_captain_agent = object()
                bridge._handles['sid'] = object()
                bridge._member_lookup['sid'] = ('team', 'qa', '/ws', None, 'cap')
                bridge._member_runs['sid'] = {'attempt_id': 'a'}
                bridge._handle_times['sid'] = (0, 0)
                bridge._bind_member_with_retry = mock.Mock()
                if mode == 'busy':
                    bridge.touch_activity('sid')
                if mode == 'hung_tool':
                    bridge._active_tool_calls['sid'] = 1
                if mode == 'cancel_error':
                    life.cancel.side_effect = RuntimeError('transport')
                if mode == 'unknown':
                    life.status.side_effect = RuntimeError('unknown')
                for _ in range(4):
                    bridge._reconcile_handles()
                self.assertIn('sid', bridge._handles)
                bridge._bind_member_with_retry.assert_not_called()
                if mode in ('busy', 'unknown'):
                    life.cancel.assert_not_called()
                    continue
                life.cancel.assert_called_once()
                life.status.return_value.state = 'CANCELLED'
                life.result.return_value = types.SimpleNamespace()
                bridge._reconcile_handles()
                bridge._reconcile_handles()
                bridge._bind_member_with_retry.assert_called_once()
                self.assertIn('Watchdog', bridge._bind_member_with_retry.call_args.kwargs['spawn_error'])
                self.assertNotIn('sid', bridge._handles)

    def test_watchdog_respects_active_tool_and_touch_activity(self) -> None:
        fake_handle = types.SimpleNamespace(subagent_id="sub-busy")
        fake_lifecycle = mock.MagicMock()
        fake_lifecycle.status.return_value = types.SimpleNamespace(state="RUNNING")
        ctx = types.SimpleNamespace(subagent_lifecycle=fake_lifecycle)
        fake_client = mock.MagicMock(spec=TeamsDaemonClient)

        bridge = SubagentBridge(ctx, fake_client)
        bridge._handles["sub-busy"] = fake_handle
        bridge._member_lookup["sub-busy"] = ("team-1", "qa", "/tmp/ws", None, "cap-1")
        bridge._last_captain_agent = object()

        # Simulate started 1500s ago (> default 1200s inactivity) while a long tool is in flight
        now_m = time.monotonic()
        bridge._handle_times["sub-busy"] = (now_m - 1500.0, now_m - 1500.0)
        bridge._active_tool_calls["sub-busy"] = 1

        bridge._reconcile_handles()
        fake_lifecycle.cancel.assert_not_called()

        # Once tool finishes and touch_activity bumps last_act_mono, still must not cancel
        bridge.touch_activity("sub-busy", tool_delta=-1)
        bridge._reconcile_handles()
        fake_lifecycle.cancel.assert_not_called()

    def test_auto_wake_triggers_on_escalation_and_deadlock(self) -> None:
        self.assertTrue(SubagentBridge._should_auto_wake_webui("Team 'x' escalated to Captain"))
        self.assertTrue(SubagentBridge._should_auto_wake_webui("Team 'x' (DAG deadlock)"))
        self.assertTrue(SubagentBridge._should_auto_wake_webui("spawn error on dev"))
        self.assertTrue(SubagentBridge._should_auto_wake_webui("Se alcanzó el límite de rondas"))


if __name__ == "__main__":
    unittest.main()
