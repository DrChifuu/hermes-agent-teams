"""Profile-scope regression tests for the Agent Teams subagent bridge.

Reproduces the multiplexed-gateway failure where directive dispatch runs on the poller's
``ThreadPoolExecutor`` (no contextvars) and ``lifecycle.launch`` resolves credentials with no
profile scope installed, raising ``UnscopedSecretError``. The bridge must re-bind the Captain
session's whole profile scope (home + secrets + terminal policy) before spawning, including the
fallback-parent rebuild, and must fail closed when the owner cannot be proven.
"""

from __future__ import annotations

import importlib.util
import sqlite3
import sys
import tempfile
import threading
import types
import unittest
from pathlib import Path
from unittest import mock

PLUGIN_DIR = Path(__file__).resolve().parent.parent


def _core_path() -> Path | None:
    """Locate the Hermes core checkout this plugin is loaded from (no hardcoded home)."""
    for entry in sys.path:
        candidate = Path(entry) / "agent" / "secret_scope.py"
        if candidate.is_file():
            return Path(entry)
    return None


CORE = _core_path()
if CORE is not None and str(CORE) not in sys.path:  # pragma: no cover - environment dependent
    sys.path.insert(0, str(CORE))

try:  # The scope machinery is core-owned; skip cleanly outside a Hermes environment.
    from agent.runtime_scope import bind_profile_scope
    from agent.secret_scope import get_secret, is_multiplex_active, set_multiplex_active
    from hermes_constants import get_hermes_home

    SCOPE_AVAILABLE = True
except Exception:  # noqa: BLE001 - pragma: no cover
    SCOPE_AVAILABLE = False


def _load_plugin_modules():
    pkg_name = "hermes_plugin_scope_pkg"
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
    init_mod = _load("__init__", "__init__.py")
    return client_mod, bridge_mod, init_mod


client_mod, bridge_mod, init_mod = _load_plugin_modules()
SubagentBridge = bridge_mod.SubagentBridge
TeamsDaemonClient = client_mod.TeamsDaemonClient


def _make_home(root: Path, name: str, token: str) -> Path:
    home = root / name
    home.mkdir(parents=True, exist_ok=True)
    (home / ".env").write_text(f"HERMES_SCOPE_TEST_TOKEN={token}\n", encoding="utf-8")
    return home


def _stub_parent(session_id: str = "cap-A") -> types.SimpleNamespace:
    return types.SimpleNamespace(
        session_id=session_id,
        _delegate_depth=0,
        enabled_toolsets=[],
        valid_tool_names=[],
        reasoning_config=None,
    )


def _run_in_fresh_thread(fn):
    """Run *fn* on a thread that carries no contextvars from the caller (poller shape)."""
    box: dict = {}

    def _target() -> None:
        try:
            box["value"] = fn()
        except BaseException as exc:  # noqa: BLE001 - re-raised on the test thread
            box["error"] = exc

    thread = threading.Thread(target=_target)
    thread.start()
    thread.join(60)
    if "error" in box:
        raise box["error"]
    return box.get("value")


@unittest.skipUnless(SCOPE_AVAILABLE, "Hermes core scope modules unavailable")
class TestCaptainProfileScope(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="teams-scope-", ignore_cleanup_errors=True)
        self.root = Path(self._tmp.name)
        self.home_a = _make_home(self.root, "profile-a", "token-a")
        self.home_b = _make_home(self.root, "profile-b", "token-b")
        set_multiplex_active(True)
        self._patches = []

    def tearDown(self) -> None:
        for patcher in reversed(self._patches):
            patcher.stop()
        set_multiplex_active(False)
        self._tmp.cleanup()

    def _patch(self, target, attr, value):
        patcher = mock.patch.object(target, attr, value)
        patcher.start()
        self._patches.append(patcher)

    def _bridge(self, *, lifecycle, homes=(None,)):
        ctx = types.SimpleNamespace(subagent_lifecycle=lifecycle)
        client = mock.MagicMock(spec=TeamsDaemonClient)
        bridge = SubagentBridge(ctx, client)
        if homes != (None,):
            self._patch(bridge_mod, "_served_profile_homes", lambda: list(homes))
        return bridge

    def _lifecycle(self, launch):
        return types.SimpleNamespace(launch=launch, steer=mock.MagicMock(return_value=False))

    def _launch(self, bridge, session="cap-A", member="dev"):
        return bridge._launch_member_turn(
            team_id="team-1",
            captain_session_id=session,
            member_name=member,
            role="leaf",
            provider="openai-codex",
            model="gpt-6.1-sol",
            reasoning_effort="medium",
            execution_prompt="readonly",
            tool_filter=None,
            goal_prompt="go",
            workspace="/tmp/ws",
        )

    def test_unscoped_thread_reproduces_the_failure(self) -> None:
        def read() -> str:
            try:
                get_secret("HERMES_SCOPE_TEST_TOKEN")
            except Exception as exc:  # noqa: BLE001
                return type(exc).__name__
            return "no-error"

        self.assertEqual(_run_in_fresh_thread(read), "UnscopedSecretError")

    def _stamp(self, bridge, session: str, home: Path, parent=_stub_parent) -> None:
        """Stamp like a Captain turn does: inside that profile's bound scope."""
        with bind_profile_scope(home):
            bridge.remember_captain_profile(
                session, parent(session) if callable(parent) else parent
            )

    def test_spawn_binds_captains_profile_and_secret(self) -> None:
        seen: dict = {}

        def launch(req):
            seen["token"] = get_secret("HERMES_SCOPE_TEST_TOKEN")
            seen["home"] = str(get_hermes_home())
            return types.SimpleNamespace(subagent_id="sub-a")

        bridge = self._bridge(lifecycle=self._lifecycle(launch))
        self._stamp(bridge, "cap-A", self.home_a)

        sub_id, err = _run_in_fresh_thread(lambda: self._launch(bridge))

        self.assertEqual(err, None)
        self.assertEqual(sub_id, "sub-a")
        self.assertEqual(seen["token"], "token-a")
        self.assertEqual(Path(seen["home"]), Path(str(self.home_a)))

    def test_profiles_are_isolated_between_sessions(self) -> None:
        seen: dict = {}

        def launch(req):
            marker = req["metadata"]["member_name"]
            seen[marker] = get_secret("HERMES_SCOPE_TEST_TOKEN")
            return types.SimpleNamespace(subagent_id=f"sub-{marker}")

        lifecycle = self._lifecycle(launch)
        bridge_a = self._bridge(lifecycle=lifecycle)
        self._stamp(bridge_a, "cap-A", self.home_a)
        # Same bridge, second session: the stamp, not the first launch, decides the scope.
        self._stamp(bridge_a, "cap-B", self.home_b)
        self._patch(
            bridge_mod,
            "_served_profile_homes",
            lambda: [self.home_a, self.home_b],
        )

        _run_in_fresh_thread(lambda: self._launch(bridge_a, session="cap-A", member="a"))
        _run_in_fresh_thread(lambda: self._launch(bridge_a, session="cap-B", member="b"))

        self.assertEqual(seen["a"], "token-a")
        self.assertEqual(seen["b"], "token-b")

    def test_owner_resolved_from_session_store_on_cold_start(self) -> None:
        home = self.home_b
        db = home / "state.db"
        con = sqlite3.connect(db)
        try:
            con.execute("CREATE TABLE sessions (id TEXT PRIMARY KEY)")
            con.execute("INSERT INTO sessions (id) VALUES ('cap-db')")
            con.commit()
        finally:
            con.close()
        seen: dict = {}

        def launch(req):
            seen["token"] = get_secret("HERMES_SCOPE_TEST_TOKEN")
            return types.SimpleNamespace(subagent_id="sub-db")

        bridge = self._bridge(lifecycle=self._lifecycle(launch), homes=[self.home_a, home])
        self.assertEqual(
            bridge.resolve_captain_profile_home("cap-db"), str(home)
        )
        sub_id, err = _run_in_fresh_thread(lambda: self._launch(bridge, session="cap-db"))
        self.assertEqual((sub_id, err), ("sub-db", None))
        self.assertEqual(seen["token"], "token-b")

    def test_fallback_parent_is_built_inside_the_profile_scope(self) -> None:
        recorded: dict = {}
        launch_calls: list[str] = []

        def fake_fallback(captain_session_id, workspace):
            recorded["token"] = get_secret("HERMES_SCOPE_TEST_TOKEN")
            recorded["home"] = str(get_hermes_home())
            return _stub_parent(captain_session_id)

        def launch(req):
            launch_calls.append(str(get_secret("HERMES_SCOPE_TEST_TOKEN")))
            if len(launch_calls) == 1:
                raise RuntimeError("No active Hermes parent session is available")
            return types.SimpleNamespace(subagent_id="sub-fallback")

        bridge = self._bridge(lifecycle=self._lifecycle(launch))
        self._stamp(bridge, "cap-A", self.home_a, parent=None)
        self._patch(bridge_mod, "_build_fallback_parent_agent", fake_fallback)

        sub_id, err = _run_in_fresh_thread(lambda: self._launch(bridge))

        self.assertEqual((sub_id, err), ("sub-fallback", None))
        self.assertEqual(recorded["token"], "token-a")
        self.assertEqual(Path(recorded["home"]), Path(str(self.home_a)))
        self.assertEqual(launch_calls, ["token-a", "token-a"])

    def test_p2p_steer_path_resolves_parent_under_the_same_scope(self) -> None:
        recorded: dict = {}
        lifecycle = types.SimpleNamespace(
            steer=mock.MagicMock(return_value=True), launch=mock.MagicMock()
        )
        bridge = self._bridge(lifecycle=lifecycle)
        self._stamp(bridge, "cap-A", self.home_a)
        bridge._handles["sub-1"] = types.SimpleNamespace(subagent_id="sub-1")
        bridge._member_lookup["sub-1"] = ("team-1", "alice", "/tmp/ws", None, "cap-A")

        def fake_parent(captain_session_id, workspace):
            recorded["token"] = get_secret("HERMES_SCOPE_TEST_TOKEN")
            return _stub_parent(captain_session_id)

        self._patch(bridge, "_get_parent_agent", fake_parent)

        _run_in_fresh_thread(
            lambda: bridge._handle_wake_member(
                {
                    "team_id": "team-1",
                    "captain_session_id": "cap-A",
                    "member_name": "alice",
                    "subagent_id": "sub-1",
                    "role": "teammate",
                    "message": "please check",
                },
                workspace="/tmp/ws",
            )
        )

        lifecycle.steer.assert_called_once()
        lifecycle.launch.assert_not_called()
        self.assertEqual(recorded["token"], "token-a")

    def test_scope_is_restored_after_an_exception(self) -> None:
        def launch(req):
            raise ValueError("provider exploded")

        bridge = self._bridge(lifecycle=self._lifecycle(launch))
        self._stamp(bridge, "cap-A", self.home_a)

        def run() -> tuple:
            result = self._launch(bridge)
            try:
                get_secret("HERMES_SCOPE_TEST_TOKEN")
            except Exception as exc:  # noqa: BLE001
                return result, type(exc).__name__
            return result, "no-error"

        (sub_id, err), after = _run_in_fresh_thread(run)

        self.assertEqual(sub_id, "")
        self.assertIn("provider exploded", err or "")
        self.assertEqual(after, "UnscopedSecretError")

    def test_unresolvable_owner_fails_closed_without_launching(self) -> None:
        lifecycle = self._lifecycle(mock.MagicMock())
        bridge = self._bridge(lifecycle=lifecycle, homes=[self.home_a])

        sub_id, err = _run_in_fresh_thread(lambda: self._launch(bridge, session="missing-sid"))

        self.assertEqual(sub_id, "")
        self.assertIn("Cannot resolve the profile", err or "")
        lifecycle.launch.assert_not_called()

    def test_single_profile_process_is_untouched(self) -> None:
        set_multiplex_active(False)
        seen: dict = {}

        def launch(req):
            seen["multiplex"] = is_multiplex_active()
            return types.SimpleNamespace(subagent_id="sub-plain")

        bridge = self._bridge(lifecycle=self._lifecycle(launch))
        # No stamp, no DB lookup: single-profile processes keep ambient env semantics.
        sub_id, err = _run_in_fresh_thread(lambda: self._launch(bridge, session="unknown"))

        self.assertEqual((sub_id, err), ("sub-plain", None))
        self.assertFalse(seen["multiplex"])


@unittest.skipUnless(SCOPE_AVAILABLE, "Hermes core scope modules unavailable")
class TestSessionModelLookupScope(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="teams-model-")
        self.home = _make_home(Path(self._tmp.name), "profile-a", "token-a")
        db = self.home / "state.db"
        con = sqlite3.connect(db)
        try:
            con.execute("CREATE TABLE sessions (id TEXT PRIMARY KEY, billing_provider TEXT, model TEXT)")
            con.execute(
                "INSERT INTO sessions (id, billing_provider, model) VALUES ('cap-A', 'openai-codex', 'gpt-6.1-sol')"
            )
            con.commit()
        finally:
            con.close()

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_lookup_reads_the_bound_profiles_store(self) -> None:
        with bind_profile_scope(self.home):
            self.assertEqual(
                init_mod._lookup_session_model_from_db("cap-A"),
                ("openai-codex", "gpt-6.1-sol"),
            )


if __name__ == "__main__":
    unittest.main()
