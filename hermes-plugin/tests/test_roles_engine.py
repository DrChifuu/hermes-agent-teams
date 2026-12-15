"""Unit tests for the role engine (PLAN.md r2 §5–§8).

Covers precedence prompt > role template > Captain session, catalog normalization,
Captain route resolution before a turn, dynamic skills, restrictive permissions,
profile isolation and fail-closed errors — positives and negatives.
"""

from __future__ import annotations

import http.server
import importlib.util
import json
import sqlite3
import sys
import tempfile
import threading
import types
import unittest
from pathlib import Path
from unittest import mock

PLUGIN_DIR = Path(__file__).resolve().parent.parent


def _load_plugin_modules():
    pkg_name = "hermes_plugin_roles_pkg"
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

    roles_mod = _load("roles", "roles.py")
    client_mod = _load("client", "client.py")
    _load("prompts", "prompts.py")
    bridge_mod = _load("subagent_bridge", "subagent_bridge.py")
    return roles_mod, client_mod, bridge_mod


roles_mod, client_mod, bridge_mod = _load_plugin_modules()
RoleResolutionError = roles_mod.RoleResolutionError
SubagentBridge = bridge_mod.SubagentBridge
TeamsDaemonClient = client_mod.TeamsDaemonClient

CATALOG = {
    "active_provider": "openai-codex",
    "default_model": "gpt-6.3-astra",
    "groups": [
        {
            "provider": "OpenAI Codex",
            "provider_id": "openai-codex",
            "models": [
                {"id": "gpt-6.3-astra", "label": "Astra"},
                {"id": "gpt-6.2-sol", "label": "Sol"},
                {"id": "hidden-model", "label": "Hidden", "hidden": True},
            ],
        },
        {
            "provider": "DeepSeek",
            "provider_id": "deepseek",
            "models": [{"id": "@deepseek:deepseek-flash", "label": "Flash"}],
        },
    ],
}

SKILLS = {
    "skills": [
        {"name": "bocetos", "description": "b", "disabled": False},
        {"name": "impeccable", "description": "i", "disabled": False},
        {"name": "agent-teams-local", "description": "a", "disabled": False},
        {"name": "retirada", "description": "r", "disabled": True},
    ]
}

POLICIES = {
    "strict-readonly": {
        "allow": None,
        "deny": [
            "write_file", "patch", "edit_file", "delete_file", "apply_patch",
            "skill_manage", "terminal", "process_manage", "execute_code",
        ],
    },
    "coding": {"allow": None, "deny": ["cronjob_manage"]},
    "full": {"allow": None, "deny": []},
}


def role(**overrides):
    base = {
        "id": "revisor-astra-low",
        "name": "Revisor Astra Low",
        "baseRole": "reviewer",
        "provider": "openai-codex",
        "model": "gpt-6.3-astra",
        "reasoningEffort": "low",
        "executionPrompt": "Rol: solo lectura y revisa evidencia.",
        "skills": ["bocetos", "impeccable"],
        "toolPolicy": "strict-readonly",
        "enabled": True,
        "revision": 3,
    }
    base.update(overrides)
    return base


def session(**overrides):
    base = {
        "provider": "openai-codex",
        "model": "gpt-6.2-sol",
        "reasoningEffort": "medium",
        "resolved": True,
        "source": "webui_session",
        "sessionId": "cap-1",
    }
    base.update(overrides)
    return base


def resolve(**kwargs):
    kwargs.setdefault("model_catalog", CATALOG)
    kwargs.setdefault("skills_catalog", SKILLS)
    kwargs.setdefault("policy_filters", POLICIES)
    return roles_mod.resolve_effective_member_route(**kwargs)


class TestPrecedence(unittest.TestCase):
    def test_prompt_fills_all_fields(self):
        out = resolve(
            prompt={
                "provider": "deepseek",
                "model": "@deepseek:deepseek-flash",
                "reasoningEffort": "medium",
                "executionPrompt": "Extra del turno.",
                "skills": ["agent-teams-local", "bocetos"],
                "toolPolicy": "full",
            },
            role_template=role(),
            role_template_id="revisor-astra-low",
            session_route=session(),
        )
        self.assertEqual((out["provider"], out["model"]), ("deepseek", "deepseek-flash"))
        self.assertEqual(out["reasoningEffort"], "medium")
        self.assertEqual(out["routeSource"], "prompt")
        self.assertEqual(out["fieldSources"]["provider"], "prompt")
        self.assertEqual(out["fieldSources"]["model"], "prompt")
        self.assertEqual(out["fieldSources"]["reasoningEffort"], "prompt")
        # Role mandate is preserved and the specific prompt is appended after it.
        self.assertEqual(
            out["executionPrompt"],
            "Rol: solo lectura y revisa evidencia.\n\nExtra del turno.",
        )
        # Skills are unioned and deduplicated.
        self.assertEqual(out["skills"], ["bocetos", "impeccable", "agent-teams-local"])
        self.assertEqual(out["templateRevision"], 3)
        self.assertEqual(out["roleTemplateId"], "revisor-astra-low")

    def test_prompt_partial_falls_to_role(self):
        out = resolve(
            prompt={"executionPrompt": "Solo esto.", "provider": "", "model": "  "},
            role_template=role(),
            role_template_id="revisor-astra-low",
            session_route=session(),
        )
        self.assertEqual((out["provider"], out["model"]), ("openai-codex", "gpt-6.3-astra"))
        self.assertEqual(out["reasoningEffort"], "low")
        self.assertEqual(out["fieldSources"]["provider"], "role:revisor-astra-low")
        self.assertEqual(out["fieldSources"]["model"], "role:revisor-astra-low")
        self.assertEqual(out["fieldSources"]["reasoningEffort"], "role:revisor-astra-low")

    def test_prompt_model_only_completes_provider_from_role_if_valid(self):
        out = resolve(
            prompt={"model": "gpt-6.3-astra"},
            role_template=role(),
            role_template_id="revisor-astra-low",
            session_route=session(provider="other", model="other-model"),
        )
        self.assertEqual(out["provider"], "openai-codex")
        self.assertEqual(out["fieldSources"]["provider"], "role:revisor-astra-low")
        self.assertEqual(out["fieldSources"]["model"], "prompt")
        self.assertEqual(out["routeSource"], "mixed")

    def test_role_partial_falls_to_session(self):
        out = resolve(
            role_template=role(provider=None, model=None, reasoningEffort=None),
            role_template_id="revisor-astra-low",
            session_route=session(),
        )
        self.assertEqual(out["provider"], "openai-codex")
        self.assertEqual(out["model"], "gpt-6.2-sol")
        self.assertEqual(out["reasoningEffort"], "medium")
        self.assertEqual(out["routeSource"], "session")
        self.assertEqual(out["fieldSources"]["model"], "session")

    def test_empty_fields_inherit_session(self):
        out = resolve(
            prompt={},
            role_template=role(
                provider=None, model=None, reasoningEffort=None, executionPrompt=None, skills=[]
            ),
            role_template_id="revisor-astra-low",
            session_route=session(model="gpt-6.3-astra", reasoningEffort=None),
        )
        self.assertEqual((out["provider"], out["model"]), ("openai-codex", "gpt-6.3-astra"))
        self.assertIsNone(out["reasoningEffort"])
        self.assertIsNone(out["executionPrompt"])
        self.assertEqual(out["skills"], [])
        self.assertEqual(out["routeSource"], "session")

    def test_provider_and_model_pair_must_be_coherent(self):
        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                prompt={"provider": "openai-codex"},
                role_template=role(provider=None, model=None),
                session_route=None,
            )
        self.assertEqual(ctx.exception.code, "route_incomplete")

        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                prompt={"provider": "openai-codex", "model": "does-not-exist"},
                role_template=role(),
                role_template_id="revisor-astra-low",
                session_route=session(),
            )
        self.assertEqual(ctx.exception.code, "model_unavailable")
        self.assertIn("model_unavailable: openai-codex/does-not-exist", ctx.exception.message)

    def test_no_silent_substitution_for_missing_or_hidden_model(self):
        for model in ("missing-model", "hidden-model"):
            with self.subTest(model=model), self.assertRaises(RoleResolutionError) as ctx:
                resolve(
                    prompt=dict(provider="openai-codex", model=model),
                    role_template=role(),
                    role_template_id="revisor-astra-low",
                    session_route=session(),
                )
            self.assertEqual(ctx.exception.code, "model_unavailable")
            # The active/default model from the catalog is never substituted.
            self.assertNotIn("gpt-6.3-astra", ctx.exception.message)

    def test_catalog_prefix_normalization(self):
        out = resolve(
            prompt={"model": "@deepseek:deepseek-flash"},
            role_template=role(provider=None, model=None, executionPrompt=None, skills=[]),
            role_template_id="revisor-astra-low",
            session_route=None,
        )
        self.assertEqual(out["provider"], "deepseek")
        self.assertEqual(out["model"], "deepseek-flash")

    def test_catalog_unavailable_fails_closed_for_role(self):
        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                role_template=role(),
                role_template_id="revisor-astra-low",
                session_route=session(),
                model_catalog=None,
            )
        self.assertEqual(ctx.exception.code, "catalog_unavailable")

    def test_reasoning_effort_catalog_support_validation(self):
        catalog = {
            "groups": [
                {
                    "provider_id": "openai-codex",
                    "models": [
                        {"id": "gpt-6.3-astra", "reasoning_efforts": ["low", "medium"]}
                    ],
                }
            ]
        }
        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                prompt={"provider": "openai-codex", "model": "gpt-6.3-astra", "reasoningEffort": "high"},
                role_template=role(),
                role_template_id="revisor-astra-low",
                session_route=session(),
                model_catalog=catalog,
            )
        self.assertEqual(ctx.exception.code, "reasoning_effort_unavailable")


class TestCaptainRoute(unittest.TestCase):
    def test_session_change_is_picked_up_without_cache(self):
        calls = {"n": 0}

        def fetcher(sid):
            calls["n"] += 1
            if calls["n"] == 1:
                return {"model": "gpt-6.2-sol", "model_provider": "openai-codex", "reasoning_effort": "medium"}
            return {"model": "gpt-6.3-astra", "model_provider": "openai-codex", "reasoning_effort": "low"}

        first = roles_mod.resolve_captain_route(session_id="cap-1", session_fetcher=fetcher)
        second = roles_mod.resolve_captain_route(session_id="cap-1", session_fetcher=fetcher)
        self.assertEqual(first["model"], "gpt-6.2-sol")
        self.assertEqual(first["reasoningEffort"], "medium")
        self.assertEqual(second["model"], "gpt-6.3-astra")
        self.assertEqual(second["reasoningEffort"], "low")
        self.assertEqual(second["source"], "webui_session")
        self.assertEqual(calls["n"], 2)

    def test_source_order_session_then_parent_then_state_db(self):
        parent = types.SimpleNamespace(provider="p-parent", model="m-parent", reasoning_effort="high")
        r = roles_mod.resolve_captain_route(
            session_id="s", session_fetcher=lambda sid: None, parent_agent=parent, db_lookup=lambda sid: ("p-db", "m-db")
        )
        self.assertEqual((r["provider"], r["model"], r["reasoningEffort"]), ("p-parent", "m-parent", "high"))
        self.assertEqual(r["source"], "parent_agent")

        r2 = roles_mod.resolve_captain_route(
            session_id="s", session_fetcher=lambda sid: None, parent_agent=None, db_lookup=lambda sid: ("p-db", "m-db")
        )
        self.assertEqual((r2["provider"], r2["model"]), ("p-db", "m-db"))
        self.assertIsNone(r2["reasoningEffort"])  # never invented for state.db
        self.assertEqual(r2["source"], "state_db")
        self.assertTrue(r2["resolved"])

        r3 = roles_mod.resolve_captain_route(
            session_id="s", session_fetcher=lambda sid: None, parent_agent=None, db_lookup=lambda sid: (None, None)
        )
        self.assertFalse(r3["resolved"])
        self.assertEqual(r3["source"], "unresolved")
        with self.assertRaises(RoleResolutionError) as ctx:
            roles_mod.require_captain_route(r3)
        self.assertEqual(ctx.exception.code, "captain_route_unresolved")

    def test_state_db_reads_provider_model_without_effort(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            con = sqlite3.connect(home / "state.db")
            con.execute("CREATE TABLE sessions (id TEXT PRIMARY KEY, billing_provider TEXT, model TEXT)")
            con.execute("INSERT INTO sessions VALUES ('cap-db', 'deepseek', 'deepseek-flash')")
            con.commit()
            con.close()
            r = roles_mod.resolve_captain_route(
                session_id="cap-db",
                session_fetcher=lambda sid: None,
                hermes_home=home,
            )
            self.assertEqual((r["provider"], r["model"]), ("deepseek", "deepseek-flash"))
            self.assertIsNone(r["reasoningEffort"])
            self.assertEqual(r["source"], "state_db")

    def test_webui_session_http_read(self):
        payload_box = {"session": {"model": "gpt-6.3-astra", "model_provider": "openai-codex", "reasoning_effort": "low"}}

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):  # noqa: A002
                return

            def do_GET(self):  # noqa: N802
                if self.path.startswith("/api/session?"):
                    raw = json.dumps(payload_box).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self.wfile.write(raw)
                else:
                    self.send_response(404)
                    self.end_headers()

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            base = f"http://127.0.0.1:{server.server_address[1]}"
            r = roles_mod.resolve_captain_route(session_id="cap-1", webui_base_url=base)
            self.assertEqual(r["source"], "webui_session")
            self.assertEqual(r["model"], "gpt-6.3-astra")
            payload_box["session"] = {"model": "gpt-6.2-sol", "model_provider": "openai-codex", "reasoning_effort": "high"}
            r2 = roles_mod.resolve_captain_route(session_id="cap-1", webui_base_url=base)
            self.assertEqual(r2["model"], "gpt-6.2-sol")
            self.assertEqual(r2["reasoningEffort"], "high")
        finally:
            server.shutdown()
            server.server_close()


class TestSkillsAndPermissions(unittest.TestCase):
    def test_skills_missing_and_disabled_fail_closed(self):
        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                role_template=role(skills=["bocetos", "no-existe"]),
                role_template_id="revisor-astra-low",
                session_route=session(),
            )
        self.assertEqual(ctx.exception.code, "skills_missing")
        self.assertIn("no-existe", ctx.exception.message)
        self.assertEqual(ctx.exception.details["missing"], ["no-existe"])

        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                prompt={"skills": ["retirada"]},
                role_template=role(skills=[]),
                role_template_id="revisor-astra-low",
                session_route=session(),
            )
        self.assertEqual(ctx.exception.code, "skills_missing")
        self.assertIn("retirada", ctx.exception.details.get("disabled", []))

    def test_skills_catalog_unavailable_and_limit(self):
        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                role_template=role(skills=["bocetos"]),
                role_template_id="revisor-astra-low",
                session_route=session(),
                skills_catalog=None,
            )
        self.assertEqual(ctx.exception.code, "skills_catalog_unavailable")

        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                prompt={"skills": ["bocetos", "impeccable", "agent-teams-local"]},
                role_template=role(skills=["bocetos", "impeccable"]),
                role_template_id="revisor-astra-low",
                session_route=session(),
                max_skills=2,
            )
        self.assertEqual(ctx.exception.code, "skills_limit_exceeded")

    def test_unknown_policy_blocks_and_no_fallback(self):
        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                role_template=role(toolPolicy="super-admin"),
                role_template_id="revisor-astra-low",
                session_route=session(),
            )
        self.assertEqual(ctx.exception.code, "tool_policy_invalid")

        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                role_template=role(),
                role_template_id="revisor-astra-low",
                session_route=session(),
                policy_filters=None,
            )
        self.assertEqual(ctx.exception.code, "tool_policy_unavailable")

        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                prompt={"toolPolicy": "invented"},
                role_template=role(),
                role_template_id="revisor-astra-low",
                session_route=session(),
            )
        self.assertEqual(ctx.exception.code, "tool_policy_invalid")

    def test_prompt_cannot_expand_role_permissions(self):
        out = resolve(
            prompt={"toolPolicy": "full"},
            role_template=role(),
            role_template_id="revisor-astra-low",
            session_route=session(),
        )
        self.assertEqual(out["routeSource"], "role:revisor-astra-low")
        self.assertIn("write_file", out["toolFilter"]["deny"])
        self.assertIn("terminal", out["toolFilter"]["deny"])
        self.assertFalse(roles_mod.policy_allows(out["toolFilter"], "write_file"))
        self.assertFalse(roles_mod.policy_allows(out["toolFilter"], "terminal"))
        self.assertTrue(roles_mod.policy_allows(out["toolFilter"], "agent_teams_status"))

        # An allow-list in the prompt is intersected, never unions around role denies.
        out2 = resolve(
            prompt={"toolFilter": {"allow": ["write_file", "agent_teams_status"], "deny": []}},
            role_template=role(),
            role_template_id="revisor-astra-low",
            session_route=session(),
        )
        self.assertFalse(roles_mod.policy_allows(out2["toolFilter"], "write_file"))
        self.assertTrue(roles_mod.policy_allows(out2["toolFilter"], "agent_teams_status"))

    def test_prompt_order_and_length_limit(self):
        out = resolve(
            prompt={"executionPrompt": "turn-specific"},
            role_template=role(executionPrompt="role-mandate"),
            role_template_id="revisor-astra-low",
            session_route=session(),
        )
        self.assertTrue(out["executionPrompt"].startswith("role-mandate"))
        self.assertTrue(out["executionPrompt"].endswith("turn-specific"))
        self.assertLess(out["executionPrompt"].index("role-mandate"), out["executionPrompt"].index("turn-specific"))

        with self.assertRaises(RoleResolutionError) as ctx:
            resolve(
                prompt={"executionPrompt": "x" * 500},
                role_template=role(executionPrompt="role-mandate"),
                role_template_id="revisor-astra-low",
                session_route=session(),
                max_prompt_chars=100,
            )
        self.assertEqual(ctx.exception.code, "prompt_too_long")

    def test_profile_id_mapping_is_strict(self):
        self.assertEqual(roles_mod.profile_id_for_home("/root/.hermes", "/root/.hermes"), "default")
        self.assertEqual(roles_mod.profile_id_for_home("/root/.hermes/profiles/alpha", "/root/.hermes"), "alpha")
        self.assertIsNone(roles_mod.profile_id_for_home("/root/.hermes/other", "/root/.hermes"))
        self.assertIsNone(roles_mod.profile_id_for_home("/root/.hermes/profiles/../etc", "/root/.hermes"))


class _FakeLifecycle:
    def __init__(self):
        self.requests = []
        self._n = 0

    def launch(self, req):
        self.requests.append(req)
        self._n += 1
        return types.SimpleNamespace(subagent_id=f"sub-{self._n}")

    def status(self, handle):
        return types.SimpleNamespace(state=types.SimpleNamespace(value="SUCCEEDED"))

    def cancel(self, handle, **kwargs):
        return None

    def steer(self, handle, message):
        return False


class _FakeDaemon:
    """Minimal client double with only the methods the bridge calls."""

    def __init__(self, roles=None, policies=None):
        self.roles = roles or {}
        self.policies = policies if policies is not None else POLICIES
        self.bind_calls = []
        self.captain_updates = []
        self.activity = []

    def get_role(self, role_id, profile=None):
        if role_id in self.roles:
            return {"ok": True, "role": self.roles[role_id], "profile": profile}
        return {
            "ok": False,
            "status": 404,
            "error": {"code": "role_not_found", "message": f"role_template_not_found: {role_id}"},
        }

    def policy_filters(self):
        return dict(self.policies)

    def update_captain_route(self, **kwargs):
        self.captain_updates.append(kwargs)
        return {"ok": True}

    def bind_member(self, **kwargs):
        self.bind_calls.append(kwargs)
        return {"ok": True}

    def report_activity(self, **kwargs):
        self.activity.append(kwargs)
        return {"ok": True}


def make_bridge(
    *,
    daemon=None,
    roles=None,
    catalog=CATALOG,
    skills=SKILLS,
    captain_route=None,
):
    daemon = daemon or _FakeDaemon(roles=roles)
    lifecycle = _FakeLifecycle()
    ctx = types.SimpleNamespace(subagent_lifecycle=lifecycle)
    bridge = SubagentBridge(
        ctx,
        daemon,
        model_catalog_provider=lambda: catalog,
        skills_catalog_provider=lambda: skills,
        policy_provider=lambda: dict(POLICIES),
        captain_route_provider=lambda sid: dict(captain_route or {"resolved": False, "source": "unresolved", "provider": None, "model": None, "reasoningEffort": None, "sessionId": sid}),
    )
    return bridge, daemon, lifecycle


def spawn_directive(**overrides):
    base = {
        "kind": "spawn_member",
        "team_id": "team-1",
        "captain_session_id": "cap-1",
        "member_name": "revisor",
        "role": "reviewer",
        "role_template_id": "revisor-astra-low",
        "provider": None,
        "model": None,
        "reasoning_effort": None,
        "execution_prompt": None,
        "skills": [],
        "route_explicit": {"provider": False, "model": False, "reasoningEffort": False, "executionPrompt": False},
        "tool_filter": None,
        "task_id": None,
        "attempt_id": None,
        "run_id": None,
        "directive_id": "dir-1",
        "initial_prompt": "go",
    }
    base.update(overrides)
    return base


class TestBridgeDispatch(unittest.TestCase):
    def test_captain_change_between_staging_and_dispatch_uses_new_route(self):
        current = {"route": session(model="gpt-6.2-sol", reasoningEffort="medium")}
        bridge, daemon, lifecycle = make_bridge(
            roles={"revisor-astra-low": role(provider=None, model=None, reasoningEffort=None, skills=["bocetos"], toolPolicy="strict-readonly")},
            captain_route=None,
        )
        bridge._captain_route_provider = lambda sid: dict(current["route"])
        bridge._handle_spawn(spawn_directive(), workspace="/tmp/ws")
        self.assertEqual(len(lifecycle.requests), 1)
        req1 = lifecycle.requests[0]
        self.assertEqual((req1.get("provider"), req1.get("model")), ("openai-codex", "gpt-6.2-sol"))
        self.assertEqual(req1["metadata"]["effective_route"] and json.loads(req1["metadata"]["effective_route"])["reasoningEffort"], "medium")
        self.assertIn("Carga `bocetos` con skill_view", req1["context"])
        self.assertIn("Required skills", req1["context"])

        # Captain session changed: next dispatch must use the new route (no stale cache).
        current["route"] = session(model="gpt-6.3-astra", reasoningEffort="low")
        bridge._handles.clear()
        bridge._terminal_reported.clear()
        bridge._handle_spawn(spawn_directive(), workspace="/tmp/ws")
        self.assertEqual(len(lifecycle.requests), 2)
        req2 = lifecycle.requests[1]
        self.assertEqual((req2.get("provider"), req2.get("model")), ("openai-codex", "gpt-6.3-astra"))
        meta2 = json.loads(req2["metadata"]["effective_route"])
        self.assertEqual(meta2["reasoningEffort"], "low")
        self.assertEqual(meta2["routeSource"], "session")
        self.assertEqual(meta2["templateRevision"], 3)
        self.assertEqual(len(daemon.captain_updates), 2)
        self.assertEqual(daemon.captain_updates[-1]["model"], "gpt-6.3-astra")

    def test_captain_unresolved_blocks_when_inheritance_needed(self):
        bridge, daemon, lifecycle = make_bridge(
            roles={"revisor-astra-low": role(provider=None, model=None, reasoningEffort=None, skills=[])},
            captain_route=None,
        )
        bridge._handle_spawn(spawn_directive(), workspace="/tmp/ws")
        self.assertEqual(lifecycle.requests, [])
        self.assertEqual(len(daemon.bind_calls), 1)
        err = daemon.bind_calls[0]["spawn_error"]
        self.assertIn("captain_route_unresolved", err)
        self.assertEqual(daemon.bind_calls[0]["subagent_id"], "")

    def test_role_covers_route_continues_when_captain_unresolved(self):
        bridge, daemon, lifecycle = make_bridge(
            roles={"revisor-astra-low": role()},
            captain_route=None,
        )
        bridge._handle_spawn(spawn_directive(), workspace="/tmp/ws")
        self.assertEqual(len(lifecycle.requests), 1)
        req = lifecycle.requests[0]
        self.assertEqual((req.get("provider"), req.get("model")), ("openai-codex", "gpt-6.3-astra"))
        meta = json.loads(req["metadata"]["effective_route"])
        self.assertEqual(meta["routeSource"], "role:revisor-astra-low")

    def test_prompt_override_wins_over_role_in_bridge(self):
        bridge, daemon, lifecycle = make_bridge(
            roles={"revisor-astra-low": role()},
            captain_route={"resolved": True, "source": "webui_session", "provider": "openai-codex", "model": "gpt-6.2-sol", "reasoningEffort": "medium", "sessionId": "cap-1"},
        )
        d = spawn_directive(
            provider="deepseek",
            model="@deepseek:deepseek-flash",
            reasoning_effort="high",
            execution_prompt="extra",
            skills=["agent-teams-local"],
            route_explicit={"provider": True, "model": True, "reasoningEffort": True, "executionPrompt": True},
        )
        bridge._handle_spawn(d, workspace="/tmp/ws")
        req = lifecycle.requests[0]
        self.assertEqual((req.get("provider"), req.get("model")), ("deepseek", "deepseek-flash"))
        self.assertEqual(req["metadata"]["reasoning_effort"], "high")
        self.assertIn("extra", req["context"])
        self.assertIn("Rol: solo lectura", req["context"])
        self.assertIn("agent-teams-local", req["context"])
        meta = json.loads(req["metadata"]["effective_route"])
        self.assertEqual(meta["skillsResolved"], ["bocetos", "impeccable", "agent-teams-local"])

    def test_missing_role_template_blocks_without_fallback(self):
        bridge, daemon, lifecycle = make_bridge(roles={})
        bridge._handle_spawn(spawn_directive(role_template_id="no-existe"), workspace="/tmp/ws")
        self.assertEqual(lifecycle.requests, [])
        self.assertIn("role_template_not_found", daemon.bind_calls[0]["spawn_error"])
        self.assertEqual(daemon.bind_calls[0]["subagent_id"], "")

    def test_disabled_role_template_blocks(self):
        bridge, daemon, lifecycle = make_bridge(roles={"revisor-astra-low": role(enabled=False)})
        bridge._handle_spawn(spawn_directive(), workspace="/tmp/ws")
        self.assertEqual(lifecycle.requests, [])
        self.assertIn("role_template_disabled", daemon.bind_calls[0]["spawn_error"])

    def test_skills_missing_blocks_spawn(self):
        bridge, daemon, lifecycle = make_bridge(
            roles={"revisor-astra-low": role(skills=["bocetos", "desaparecida"])},
            captain_route=session(),
        )
        bridge._handle_spawn(spawn_directive(), workspace="/tmp/ws")
        self.assertEqual(lifecycle.requests, [])
        self.assertIn("skills_missing", daemon.bind_calls[0]["spawn_error"])
        self.assertIn("desaparecida", daemon.bind_calls[0]["spawn_error"])

    def test_readonly_role_blocks_write_and_inner_tool_call(self):
        daemon = _FakeDaemon(roles={"revisor-astra-low": role(provider=None, model=None, reasoningEffort=None, skills=[])})
        bridge, daemon, lifecycle = make_bridge(daemon=daemon, captain_route=session())
        bridge._handle_spawn(spawn_directive(), workspace="/tmp/ws")
        self.assertEqual(len(lifecycle.requests), 1)
        meta = bridge._member_lookup["sub-1"]
        tool_filter = meta[3]
        self.assertIn("write_file", tool_filter["deny"])
        bridge._member_lookup["sa-x"] = ("team-1", "revisor", "/tmp/ws", tool_filter, "cap-1")
        block = bridge.handle_pre_tool_call(tool_name="write_file", args={"path": "x"}, task_id="sa-x")
        self.assertEqual(block["action"], "block")
        block2 = bridge.handle_pre_tool_call(
            tool_name="tool_call",
            args={"calls": [{"name": "write_file", "arguments": {"path": "x"}}]},
            task_id="sa-x",
        )
        self.assertEqual(block2["action"], "block")
        ok = bridge.handle_pre_tool_call(tool_name="agent_teams_status", args={}, task_id="sa-x")
        self.assertIsNone(ok)

    def test_assign_turn_resolution_blocks_on_error(self):
        bridge, daemon, lifecycle = make_bridge(
            roles={"revisor-astra-low": role(provider=None, model=None, reasoningEffort=None, skills=[])},
            captain_route=None,
        )
        d = spawn_directive(kind="wake_member", delivery="assign", subagent_id="", message="work")
        bridge._handle_wake_member(d, workspace="/tmp/ws")
        self.assertEqual(lifecycle.requests, [])
        self.assertIn("captain_route_unresolved", daemon.bind_calls[0]["spawn_error"])

    def test_legacy_member_without_role_still_dispatches(self):
        # Provider raising if called proves legacy path does not require live catalogs.
        daemon = _FakeDaemon()
        lifecycle = _FakeLifecycle()
        bridge = SubagentBridge(
            types.SimpleNamespace(subagent_lifecycle=lifecycle),
            daemon,
            model_catalog_provider=lambda: (_ for _ in ()).throw(RuntimeError("catalog must not be called")),
            skills_catalog_provider=lambda: (_ for _ in ()).throw(RuntimeError("skills must not be called")),
            captain_route_provider=lambda sid: {"resolved": False, "source": "unresolved", "provider": None, "model": None, "reasoningEffort": None},
        )
        d = {
            "kind": "spawn_member",
            "team_id": "team-1",
            "captain_session_id": "cap-1",
            "member_name": "dev",
            "role": "engineer",
            "provider": "deepseek",
            "model": "deepseek-flash",
            "reasoning_effort": "high",
            "execution_prompt": "build it",
            "tool_filter": {"deny": ["cronjob_manage"]},
            "directive_id": "dir-legacy",
            "initial_prompt": "go",
        }
        bridge._handle_spawn(d, workspace="/tmp/ws")
        self.assertEqual(len(lifecycle.requests), 1)
        req = lifecycle.requests[0]
        self.assertEqual((req.get("provider"), req.get("model")), ("deepseek", "deepseek-flash"))
        self.assertEqual(req["metadata"]["reasoning_effort"], "high")
        self.assertIn("build it", req["context"])

    def test_legacy_member_inherits_when_no_route_resolved(self):
        daemon = _FakeDaemon()
        lifecycle = _FakeLifecycle()
        bridge = SubagentBridge(
            types.SimpleNamespace(subagent_lifecycle=lifecycle),
            daemon,
            captain_route_provider=lambda sid: {"resolved": False, "source": "unresolved", "provider": None, "model": None, "reasoningEffort": None},
        )
        bridge._handle_spawn(
            {
                "kind": "spawn_member",
                "team_id": "team-2",
                "captain_session_id": "cap-2",
                "member_name": "dev2",
                "role": "engineer",
                "directive_id": "dir-legacy-2",
                "initial_prompt": "go",
            },
            workspace="/tmp/ws",
        )
        self.assertEqual(len(lifecycle.requests), 1)
        req = lifecycle.requests[0]
        self.assertIsNone(req.get("provider"))
        self.assertIsNone(req.get("model"))


if __name__ == "__main__":
    unittest.main()
